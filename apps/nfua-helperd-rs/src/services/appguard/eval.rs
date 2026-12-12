//! A pure copy of the decisions in `bpf/nfua_fw.bpf.c`, line for line, so every rule path can be
//! tested without a kernel and the same vectors can be replayed against the real hooks.

use super::abi::{self, FwApp, FwIdent, FwRule};
use super::Compiled;

/// What a socket call looks like to the hooks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Call {
    /// The own identity (`None` = a kernel thread).
    pub ident: Option<FwIdent>,
    /// The launcher carried by the exec stamp ("exe+children").
    pub inherited: Option<FwIdent>,
    /// The other file of the exec (interpreter of a `#!` script, or the script itself).
    pub alt: Option<FwIdent>,
    /// The deepest cgroups first are not needed: ancestors from the root down, like the kernel.
    pub cgroups: [u64; 8],
    pub uid: u32,
    /// 4 or 6.
    pub family: u8,
    /// `SOCK_STREAM` = 1, `SOCK_DGRAM` = 2, `SOCK_RAW` = 3.
    pub sock_type: u32,
    /// `IPPROTO_*` as passed to `socket()`.
    pub protocol: u32,
}

impl Call {
    pub fn exe(ident: FwIdent) -> Self {
        Call {
            ident: Some(ident),
            inherited: None,
            alt: None,
            cgroups: [0; 8],
            uid: 1000,
            family: 4,
            sock_type: 1,
            protocol: 6,
        }
    }
    pub fn udp(mut self) -> Self {
        self.sock_type = 2;
        self.protocol = 17;
        self
    }
    pub fn v6(mut self) -> Self {
        self.family = 6;
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Allow,
    /// Denied by this hook for this reason (`FWE_*`).
    Deny(u32),
}

fn lookup_app(c: &Compiled, call: &Call) -> Option<FwApp> {
    let id = call.ident?;
    if let Some(a) = c.apps.get(&id) {
        return Some(*a);
    }
    if c.flags & abi::FWC_HAS_CG != 0 {
        let mut found = None;
        for g in call.cgroups.iter().take(abi::FW_CG_DEPTH as usize) {
            if *g == 0 {
                break;
            }
            if let Some(a) = c.cgroups.get(g) {
                found = Some(*a);
            }
        }
        if found.is_some() {
            return found;
        }
    }
    if c.flags & abi::FWC_HAS_UID != 0 {
        return c.uids.get(&call.uid).copied();
    }
    None
}

/// The apps of one call: own (exe, then service, then user), inherited launcher (only with
/// `FWA_INHERIT`), and the other file of the exec (never `FWA_ALLOW_ALL`). `(app_id, flags)`,
/// `(0, 0)` for an empty slot.
fn subject(c: &Compiled, call: &Call) -> [(u32, u32); 3] {
    let mut out = [(0, 0); 3];
    if let Some(a) = lookup_app(c, call) {
        out[abi::FW_SUBJ_OWN as usize] = (a.app_id, a.flags);
    }
    if let Some(a) = call.inherited.and_then(|k| c.apps.get(&k)).filter(|a| a.flags & abi::FWA_INHERIT != 0) {
        out[abi::FW_SUBJ_INHERIT as usize] = (a.app_id, a.flags);
    }
    if let Some(a) = call.alt.filter(|k| Some(*k) != call.ident).and_then(|k| c.apps.get(&k)) {
        out[abi::FW_SUBJ_ALT as usize] = (a.app_id, a.flags & !abi::FWA_ALLOW_ALL);
    }
    out
}

/// `cgroup/sock_create`. A hook that is not attached allows.
pub fn sock_create(c: &Compiled, call: &Call) -> Outcome {
    if !c.hooks.contains(&super::Hook::SockCreate) || call.ident.is_none() {
        return Outcome::Allow;
    }
    let sj = subject(c, call);
    let ordinary = (call.sock_type == 1 && matches!(call.protocol, 0 | 6 | 262))
        || (call.sock_type == 2 && matches!(call.protocol, 0 | 17));
    for (app_id, f) in sj {
        if app_id == 0 {
            continue;
        }
        if f & abi::FWA_BLOCK_ALL != 0 && f & abi::FWA_LOOPBACK != 0 && f & abi::FWA_NET_RULES == 0 {
            return Outcome::Deny(abi::FWE_APP_BLOCK);
        }
        if !ordinary && f & (abi::FWA_BLOCK_ALL | abi::FWA_NET_RULES) != 0 {
            return Outcome::Deny(abi::FWE_RAW);
        }
        if call.protocol == 262 && f & abi::FWA_NO_MPTCP != 0 {
            return Outcome::Deny(abi::FWE_MPTCP);
        }
    }
    let grants = sj[abi::FW_SUBJ_OWN as usize].1 | sj[abi::FW_SUBJ_INHERIT as usize].1;
    if c.mode == abi::FWM_DENY && !ordinary && grants & abi::FWA_ALLOW_ALL == 0 {
        return Outcome::Deny(abi::FWE_DEFAULT);
    }
    Outcome::Allow
}

fn prefix_match(r: &FwRule, addr: &[u8; 16], len: usize) -> bool {
    let mut bits = i32::from(r.prefix).min(len as i32 * 8);
    for i in 0..len {
        if bits <= 0 {
            break;
        }
        let mask: u8 = if bits >= 8 { 0xff } else { 0xffu8 << (8 - bits) };
        if addr[i] & mask != r.addr[i] & mask {
            return false;
        }
        bits -= 8;
    }
    true
}

fn is_loopback(fam: u8, a: &[u8; 16]) -> bool {
    if fam == abi::FWF_V4 as u8 {
        return a[0] == 127 || a[..4] == [0, 0, 0, 0];
    }
    a[..15].iter().all(|b| *b == 0) && (a[15] == 1 || a[15] == 0)
}

fn match_rules(rs: &[FwRule], fam: u8, proto: u8, addr: &[u8; 16], port: u16) -> u32 {
    let len = if fam == abi::FWF_V4 as u8 { 4 } else { 16 };
    for r in rs.iter().take(abi::FW_MAX_RULES) {
        if r.family != 0 && r.family != fam {
            continue;
        }
        if r.proto != 0 && r.proto != proto {
            continue;
        }
        if r.port_hi != 0 && (port < r.port_lo || port > r.port_hi) {
            continue;
        }
        if r.prefix != 0 && !prefix_match(r, addr, len) {
            continue;
        }
        return u32::from(r.action);
    }
    0
}

/// Destination of a `connect()`/`sendto()`: IPv4-mapped IPv6 is turned into IPv4 like the kernel does.
pub fn dest(ip: std::net::IpAddr) -> (u8, [u8; 16]) {
    let mut a = [0u8; 16];
    match ip {
        std::net::IpAddr::V4(v) => {
            a[..4].copy_from_slice(&v.octets());
            (abi::FWF_V4 as u8, a)
        }
        std::net::IpAddr::V6(v) => match v.to_ipv4_mapped() {
            Some(v4) => {
                a[..4].copy_from_slice(&v4.octets());
                (abi::FWF_V4 as u8, a)
            }
            None => {
                a.copy_from_slice(&v.octets());
                (abi::FWF_V6 as u8, a)
            }
        },
    }
}

/// `cgroup/connect4|6` (`sendmsg = false`) and `cgroup/sendmsg4|6` (`sendmsg = true`).
pub fn connect(c: &Compiled, call: &Call, to: std::net::IpAddr, port: u16, sendmsg: bool) -> Outcome {
    use super::Hook;
    let (fam, addr) = dest(to);
    let v6_socket = call.family == 6;
    let hook = match (sendmsg, v6_socket) {
        (false, false) => Hook::Connect4,
        (false, true) => Hook::Connect6,
        (true, false) => Hook::Sendmsg4,
        (true, true) => Hook::Sendmsg6,
    };
    if !c.hooks.contains(&hook) || call.ident.is_none() {
        return Outcome::Allow;
    }
    let proto = if call.sock_type == 1 { abi::FWP_TCP } else { abi::FWP_UDP } as u8;
    let sj = subject(c, call);
    let any = sj.iter().fold(0, |acc, (_, f)| acc | f);
    if any & (abi::FWA_NET_RULES | abi::FWA_BLOCK_ALL) == 0 && c.mode == abi::FWM_ALLOW {
        return Outcome::Allow;
    }
    let loopback = is_loopback(fam, &addr);
    let mut granted = false;
    for (slot, (app_id, f)) in sj.iter().enumerate() {
        if *app_id == 0 || (loopback && f & abi::FWA_LOOPBACK == 0) {
            continue;
        }
        let r = if f & abi::FWA_NET_RULES != 0 {
            c.rules.get(app_id).map_or(0, |rs| match_rules(rs, fam, proto, &addr, port))
        } else {
            0
        };
        let (v, why) = match r {
            0 if f & abi::FWA_ALLOW_ALL != 0 => (abi::FWR_ALLOW, 0),
            0 if f & abi::FWA_BLOCK_ALL != 0 => (abi::FWR_DENY, abi::FWE_APP_BLOCK),
            0 => (0, 0),
            r => (r, abi::FWE_RULE),
        };
        if v == abi::FWR_DENY {
            return Outcome::Deny(why);
        }
        if v == abi::FWR_ALLOW && slot as u32 != abi::FW_SUBJ_ALT {
            granted = true;
        }
    }
    if granted {
        return Outcome::Allow;
    }
    if loopback && any & abi::FWA_LOOPBACK == 0 {
        return Outcome::Allow;
    }
    if c.mode == abi::FWM_DENY {
        return Outcome::Deny(abi::FWE_DEFAULT);
    }
    Outcome::Allow
}

/// The whole life of one outgoing attempt: `socket()`, then `connect()` (TCP or connected UDP)
/// or `sendto()` (unconnected UDP).
pub fn attempt(c: &Compiled, call: &Call, to: std::net::IpAddr, port: u16, unconnected_udp: bool) -> Outcome {
    match sock_create(c, call) {
        Outcome::Allow => connect(c, call, to, port, unconnected_udp && call.sock_type == 2),
        d => d,
    }
}
