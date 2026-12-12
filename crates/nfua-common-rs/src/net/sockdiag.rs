//! TCP/UDP socket tables (`/proc/net/{tcp,udp}{,6}`), a CPU-gated inode→PID map, and the native
//! `NETLINK_SOCK_DIAG` client: exact per-socket `tcp_info`, full dumps with cgroup ids and BPF
//! socket storage (`INET_DIAG_REQ_SK_BPF_STORAGES`), and `SOCK_DESTROY`.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::os::unix::io::{FromRawFd, OwnedFd};
use std::path::PathBuf;

pub const ESTABLISHED: u8 = 1;
pub const LISTEN: u8 = 10;

pub const AF_INET: u8 = 2;
pub const AF_INET6: u8 = 10;

pub const NETLINK_SOCK_DIAG: libc::c_int = 4;
const SOCK_DIAG_BY_FAMILY: u16 = 20;
const NLM_F_REQUEST: u16 = 1;
const INET_DIAG_INFO: u16 = 2;
const NOCOOKIE: u32 = 0xFFFF_FFFF;

pub fn tcp_state_name(state: u8) -> &'static str {
    match state {
        1 => "Established",
        2 => "Syn sent",
        3 => "Syn received",
        4 => "Fin wait 1",
        5 => "Fin wait 2",
        6 => "Time wait",
        7 => "Closed",
        8 => "Close wait",
        9 => "Last ack",
        10 => "Listening",
        11 => "Closing",
        12 => "New syn received",
        _ => "Unknown",
    }
}

#[derive(Debug, Clone)]
pub struct SocketRow {
    pub proto: &'static str, // "TCP" or "UDP"
    pub family: u8,          // AF_INET or AF_INET6
    pub local: String,
    pub lport: u16,
    pub remote: String,
    pub rport: u16,
    pub state: u8,
    pub inode: u64,
    pub lraw: [u8; 16],
    pub rraw: [u8; 16],
}

fn parse_raw4(hex: &str) -> Option<[u8; 16]> {
    let v = u32::from_str_radix(hex, 16).ok()?;
    let b = v.to_le_bytes();
    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&b);
    Some(out)
}

fn format_addr4(raw: &[u8; 16]) -> String {
    Ipv4Addr::new(raw[0], raw[1], raw[2], raw[3]).to_string()
}

fn parse_raw6(hex: &str) -> Option<[u8; 16]> {
    if hex.len() != 32 {
        return None;
    }
    let mut out = [0u8; 16];
    for i in 0..4 {
        let chunk = &hex[i * 8..(i + 1) * 8];
        let v = u32::from_str_radix(chunk, 16).ok()?;
        out[i * 4..(i + 1) * 4].copy_from_slice(&v.to_le_bytes());
    }
    Some(out)
}

fn format_addr6(raw: &[u8; 16]) -> String {
    if raw[0..10] == [0u8; 10] && raw[10] == 0xff && raw[11] == 0xff {
        return Ipv4Addr::new(raw[12], raw[13], raw[14], raw[15]).to_string();
    }
    Ipv6Addr::from(*raw).to_string()
}

pub fn parse_table(b: &[u8], proto: &'static str, v6: bool) -> Vec<SocketRow> {
    let mut out = Vec::new();
    let s = String::from_utf8_lossy(b);
    for line in s.lines().skip(1) {
        let p: Vec<&str> = line.split_whitespace().collect();
        if p.len() < 10 {
            continue;
        }
        let Some((la, lp)) = p[1].split_once(':') else {
            continue;
        };
        let Some((ra, rp)) = p[2].split_once(':') else {
            continue;
        };
        let (lraw, rraw, local, remote) = if v6 {
            let Some(lr) = parse_raw6(la) else { continue };
            let Some(rr) = parse_raw6(ra) else { continue };
            let loc = format_addr6(&lr);
            let rem = format_addr6(&rr);
            (lr, rr, loc, rem)
        } else {
            let Some(lr) = parse_raw4(la) else { continue };
            let Some(rr) = parse_raw4(ra) else { continue };
            let loc = format_addr4(&lr);
            let rem = format_addr4(&rr);
            (lr, rr, loc, rem)
        };
        let Ok(lport) = u16::from_str_radix(lp, 16) else {
            continue;
        };
        let Ok(rport) = u16::from_str_radix(rp, 16) else {
            continue;
        };
        let Ok(state) = u8::from_str_radix(p[3], 16) else {
            continue;
        };
        let Ok(inode) = p[9].parse::<u64>() else {
            continue;
        };
        out.push(SocketRow {
            proto,
            family: if v6 { AF_INET6 } else { AF_INET },
            local,
            lport,
            remote,
            rport,
            state,
            inode,
            lraw,
            rraw,
        });
    }
    out
}

/// Maps socket inode -> PID, rescanning only processes whose CPU ticks moved.
pub struct InodeMap {
    root: PathBuf,
    // pid -> (start_time, ticks_at_scan, Option<Vec<inode>> [None = access denied])
    per_pid: HashMap<u32, (u64, u64, Option<Vec<u64>>)>,
    pub inode_pid: HashMap<u64, u32>,
}

impl InodeMap {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            per_pid: HashMap::new(),
            inode_pid: HashMap::new(),
        }
    }

    fn scan_pid(&self, pid: u32) -> Option<Vec<u64>> {
        let fdd = self.root.join(pid.to_string()).join("fd");
        let rd = fs::read_dir(&fdd).ok()?;
        let mut out = Vec::new();
        for entry in rd.flatten() {
            if let Ok(target) = fs::read_link(entry.path()) {
                if let Some(s) = target.to_str() {
                    if let Some(rest) = s.strip_prefix("socket:[").and_then(|x| x.strip_suffix(']')) {
                        if let Ok(ino) = rest.parse::<u64>() {
                            out.push(ino);
                        }
                    }
                }
            }
        }
        Some(out)
    }

    pub fn update(&mut self, procs: &HashMap<u32, (u64, u64)>, force: bool) -> usize {
        self.per_pid
            .retain(|pid, (st, _, _)| procs.get(pid).map(|(s, _)| *s == *st).unwrap_or(false));
        let mut scanned = 0usize;
        for (&pid, &(start, ticks)) in procs {
            if let Some(old) = self.per_pid.get(&pid) {
                if !force && old.1 == ticks {
                    continue;
                }
                if !force && old.2.is_none() {
                    continue;
                }
            }
            let inodes = self.scan_pid(pid);
            self.per_pid.insert(pid, (start, ticks, inodes));
            scanned += 1;
        }
        self.inode_pid.clear();
        for (&pid, (_, _, inodes)) in &self.per_pid {
            if let Some(list) = inodes {
                for &ino in list {
                    self.inode_pid.entry(ino).or_insert(pid);
                }
            }
        }
        scanned
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TcpDiagInfo {
    pub sent: u64,
    pub received: u64,
    pub rtt_us: u32,
    pub retrans: u32,
    pub segs_out: u32,
}

fn read_u32_le(b: &[u8], off: usize) -> Option<u32> {
    b.get(off..off + 4)
        .and_then(|s| s.try_into().ok())
        .map(u32::from_ne_bytes)
}

fn read_u64_le(b: &[u8], off: usize) -> Option<u64> {
    b.get(off..off + 8)
        .and_then(|s| s.try_into().ok())
        .map(u64::from_ne_bytes)
}

fn read_u16_le(b: &[u8], off: usize) -> Option<u16> {
    b.get(off..off + 2)
        .and_then(|s| s.try_into().ok())
        .map(u16::from_ne_bytes)
}

/// Extract fields from Linux `struct tcp_info` (stable kernel ABI offsets).
pub fn parse_tcp_info(b: &[u8]) -> Option<TcpDiagInfo> {
    if b.len() < 136 {
        return None;
    }
    let rtt_us = read_u32_le(b, 68)?;
    let retrans = read_u32_le(b, 100)?;
    let sent = read_u64_le(b, 120)?;
    let received = read_u64_le(b, 128)?;
    let segs_out = if b.len() >= 140 {
        read_u32_le(b, 136).unwrap_or(0)
    } else {
        0
    };
    Some(TcpDiagInfo {
        sent,
        received,
        rtt_us,
        retrans,
        segs_out,
    })
}

fn build_diag_req(seq: u32, row: &SocketRow) -> [u8; 72] {
    // 16-byte nlmsghdr + 56-byte inet_diag_req_v2 = 72 bytes
    let mut msg = [0u8; 72];
    msg[0..4].copy_from_slice(&72u32.to_ne_bytes());
    msg[4..6].copy_from_slice(&SOCK_DIAG_BY_FAMILY.to_ne_bytes());
    msg[6..8].copy_from_slice(&NLM_F_REQUEST.to_ne_bytes());
    msg[8..12].copy_from_slice(&seq.to_ne_bytes());
    msg[12..16].copy_from_slice(&0u32.to_ne_bytes());

    // inet_diag_req_v2
    let ext: u8 = 1u8 << (INET_DIAG_INFO - 1);
    msg[16] = row.family;
    msg[17] = libc::IPPROTO_TCP as u8;
    msg[18] = ext;
    msg[19] = 0; // pad
    msg[20..24].copy_from_slice(&0xFFFF_FFFFu32.to_ne_bytes()); // states
    // inet_diag_sockid (48 bytes starting at offset 24)
    msg[24..26].copy_from_slice(&row.lport.to_be_bytes());
    msg[26..28].copy_from_slice(&row.rport.to_be_bytes());
    msg[28..44].copy_from_slice(&row.lraw);
    msg[44..60].copy_from_slice(&row.rraw);
    msg[60..64].copy_from_slice(&0u32.to_ne_bytes()); // idiag_if
    msg[64..68].copy_from_slice(&NOCOOKIE.to_ne_bytes());
    msg[68..72].copy_from_slice(&NOCOOKIE.to_ne_bytes());
    msg
}

/// Batched exact `NETLINK_SOCK_DIAG` client for per-socket TCP counters & RTT.
pub struct SockDiag {
    fd: Option<OwnedFd>,
    seq: u32,
    failed: bool,
}

impl SockDiag {
    pub fn new() -> Self {
        Self {
            fd: None,
            seq: 1,
            failed: false,
        }
    }

    fn ensure_open(&mut self) -> Option<libc::c_int> {
        if self.fd.is_none() && !self.failed {
            let raw = unsafe {
                libc::socket(
                    libc::AF_NETLINK,
                    libc::SOCK_RAW | libc::SOCK_CLOEXEC,
                    NETLINK_SOCK_DIAG,
                )
            };
            if raw < 0 {
                self.failed = true;
                return None;
            }
            let rcvbuf: libc::c_int = 1 << 20;
            unsafe {
                libc::setsockopt(
                    raw,
                    libc::SOL_SOCKET,
                    libc::SO_RCVBUF,
                    (&rcvbuf as *const libc::c_int).cast(),
                    std::mem::size_of::<libc::c_int>() as libc::socklen_t,
                );
                let tv = libc::timeval {
                    tv_sec: 0,
                    tv_usec: 50_000,
                };
                libc::setsockopt(
                    raw,
                    libc::SOL_SOCKET,
                    libc::SO_RCVTIMEO,
                    (&tv as *const libc::timeval).cast(),
                    std::mem::size_of::<libc::timeval>() as libc::socklen_t,
                );
            }
            self.fd = Some(unsafe { OwnedFd::from_raw_fd(raw) });
        }
        use std::os::unix::io::AsRawFd;
        self.fd.as_ref().map(|f| f.as_raw_fd())
    }

    pub fn query(&mut self, rows: &[&SocketRow]) -> HashMap<u64, TcpDiagInfo> {
        let mut out = HashMap::new();
        if rows.is_empty() {
            return out;
        }
        let Some(fd) = self.ensure_open() else {
            return out;
        };

        let mut recv_buf = vec![0u8; 1 << 17];
        for chunk in rows.chunks(64) {
            let mut batch_buf = Vec::with_capacity(chunk.len() * 72);
            let mut want = HashSet::with_capacity(chunk.len());
            for row in chunk {
                self.seq = (self.seq.wrapping_add(1)) & 0x7FFF_FFFF;
                if self.seq == 0 {
                    self.seq = 1;
                }
                want.insert(self.seq);
                batch_buf.extend_from_slice(&build_diag_req(self.seq, row));
            }
            let sent = unsafe {
                libc::send(fd, batch_buf.as_ptr().cast(), batch_buf.len(), 0)
            };
            if sent < 0 {
                return out;
            }
            while !want.is_empty() {
                let n = unsafe {
                    libc::recv(fd, recv_buf.as_mut_ptr().cast(), recv_buf.len(), 0)
                };
                if n <= 0 {
                    break;
                }
                let data = &recv_buf[..n as usize];
                let mut off = 0usize;
                while off + 16 <= data.len() {
                    let Some(ln) = read_u32_le(data, off) else {
                        break;
                    };
                    let ln = ln as usize;
                    if ln < 16 || off + ln > data.len() {
                        break;
                    }
                    let typ = read_u16_le(data, off + 4).unwrap_or(0);
                    let seq = read_u32_le(data, off + 8).unwrap_or(0);
                    if want.remove(&seq) && typ == SOCK_DIAG_BY_FAMILY {
                        let body = off + 16;
                        if body + 72 <= off + ln {
                            if let Some(inode) = read_u32_le(data, body + 68) {
                                let mut a = body + 72;
                                while a + 4 <= off + ln {
                                    let alen = read_u16_le(data, a).unwrap_or(0) as usize;
                                    let atyp = read_u16_le(data, a + 2).unwrap_or(0);
                                    if alen < 4 || a + alen > off + ln {
                                        break;
                                    }
                                    if atyp == INET_DIAG_INFO {
                                        if let Some(info) = parse_tcp_info(&data[a + 4..a + alen]) {
                                            out.insert(inode as u64, info);
                                        }
                                    }
                                    a += (alen + 3) & !3;
                                }
                            }
                        }
                    }
                    off += (ln + 3) & !3;
                }
            }
        }
        out
    }
}

impl Default for SockDiag {
    fn default() -> Self {
        Self::new()
    }
}


// ---------------------------------------------------------------------------------------------
// Full dumps (with cgroup ids and BPF socket storage) and SOCK_DESTROY
// ---------------------------------------------------------------------------------------------

pub const INET_DIAG_SK_BPF_STORAGES: u16 = 20;
pub const INET_DIAG_CGROUP_ID: u16 = 21;
const INET_DIAG_REQ_SK_BPF_STORAGES: u16 = 2;
const SK_DIAG_BPF_STORAGE_REQ_MAP_FD: u16 = 1;
const SK_DIAG_BPF_STORAGE: u16 = 1;
const SK_DIAG_BPF_STORAGE_MAP_ID: u16 = 2;
const SK_DIAG_BPF_STORAGE_MAP_VALUE: u16 = 3;
const NLA_F_NESTED: u16 = 0x8000;
const NLA_TYPE_MASK: u16 = 0x3fff;
const NLM_F_ACK: u16 = 4;
const NLM_F_DUMP: u16 = 0x300;
const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;
pub const SOCK_DESTROY: u16 = 21;

/// One socket of a dump.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiagRow {
    pub family: u8,
    pub protocol: u8,
    pub state: u8,
    /// Network-order address bytes (IPv4 in the first 4).
    pub src: [u8; 16],
    pub sport: u16,
    pub dst: [u8; 16],
    pub dport: u16,
    pub ifindex: u32,
    pub cookie: u64,
    pub uid: u32,
    pub inode: u64,
    pub rqueue: u32,
    pub wqueue: u32,
    pub tcp: Option<TcpDiagInfo>,
    pub cgroup_id: Option<u64>,
    /// `(map id, value)` of each requested BPF socket storage this socket has.
    pub storages: Vec<(u32, Vec<u8>)>,
}

fn ip_of(family: u8, raw: &[u8; 16]) -> std::net::IpAddr {
    if family == AF_INET {
        std::net::IpAddr::V4(Ipv4Addr::new(raw[0], raw[1], raw[2], raw[3]))
    } else {
        let v6 = Ipv6Addr::from(*raw);
        match v6.to_ipv4_mapped() {
            Some(v4) => std::net::IpAddr::V4(v4),
            None => std::net::IpAddr::V6(v6),
        }
    }
}

impl DiagRow {
    pub fn local_ip(&self) -> std::net::IpAddr {
        ip_of(self.family, &self.src)
    }
    pub fn remote_ip(&self) -> std::net::IpAddr {
        ip_of(self.family, &self.dst)
    }
    pub fn storage(&self, map_id: u32) -> Option<&[u8]> {
        self.storages.iter().find(|(id, _)| *id == map_id).map(|(_, v)| v.as_slice())
    }
}

fn put_attr(out: &mut Vec<u8>, ty: u16, payload: &[u8]) {
    let len = 4 + payload.len();
    out.extend_from_slice(&(len as u16).to_ne_bytes());
    out.extend_from_slice(&ty.to_ne_bytes());
    out.extend_from_slice(payload);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}

fn header(out: &mut [u8], ty: u16, flags: u16, seq: u32) {
    let len = out.len() as u32;
    out[0..4].copy_from_slice(&len.to_ne_bytes());
    out[4..6].copy_from_slice(&ty.to_ne_bytes());
    out[6..8].copy_from_slice(&flags.to_ne_bytes());
    out[8..12].copy_from_slice(&seq.to_ne_bytes());
}

/// A dump request for one family + protocol, asking for `tcp_info` and the given BPF socket
/// storage maps (by fd).
pub fn build_dump_req(seq: u32, family: u8, protocol: u8, storage_map_fds: &[i32]) -> Vec<u8> {
    let mut m = vec![0u8; 16 + 56];
    m[16] = family;
    m[17] = protocol;
    m[18] = 1u8 << (INET_DIAG_INFO - 1);
    m[20..24].copy_from_slice(&0xFFFF_FFFFu32.to_ne_bytes());
    m[64..68].copy_from_slice(&NOCOOKIE.to_ne_bytes());
    m[68..72].copy_from_slice(&NOCOOKIE.to_ne_bytes());
    if !storage_map_fds.is_empty() {
        let mut nested = Vec::new();
        for fd in storage_map_fds {
            put_attr(&mut nested, SK_DIAG_BPF_STORAGE_REQ_MAP_FD, &(*fd as u32).to_ne_bytes());
        }
        put_attr(&mut m, INET_DIAG_REQ_SK_BPF_STORAGES | NLA_F_NESTED, &nested);
    }
    header(&mut m, SOCK_DIAG_BY_FAMILY, NLM_F_REQUEST | NLM_F_DUMP, seq);
    m
}

/// The exact socket (cookie included) for `SOCK_DESTROY`.
pub fn build_destroy_req(seq: u32, row: &DiagRow) -> Vec<u8> {
    let mut m = vec![0u8; 16 + 56];
    m[16] = row.family;
    m[17] = row.protocol;
    m[20..24].copy_from_slice(&0xFFFF_FFFFu32.to_ne_bytes());
    m[24..26].copy_from_slice(&row.sport.to_be_bytes());
    m[26..28].copy_from_slice(&row.dport.to_be_bytes());
    m[28..44].copy_from_slice(&row.src);
    m[44..60].copy_from_slice(&row.dst);
    m[60..64].copy_from_slice(&row.ifindex.to_ne_bytes());
    m[64..72].copy_from_slice(&row.cookie.to_ne_bytes());
    header(&mut m, SOCK_DESTROY, NLM_F_REQUEST | NLM_F_ACK, seq);
    m
}

fn attrs(b: &[u8]) -> impl Iterator<Item = (u16, &[u8])> {
    let mut off = 0usize;
    std::iter::from_fn(move || {
        if off + 4 > b.len() {
            return None;
        }
        let len = read_u16_le(b, off)? as usize;
        let ty = read_u16_le(b, off + 2)? & NLA_TYPE_MASK;
        if len < 4 || off + len > b.len() {
            return None;
        }
        let payload = &b[off + 4..off + len];
        off += (len + 3) & !3;
        Some((ty, payload))
    })
}

/// One `inet_diag_msg` with its attributes.
pub fn parse_diag_msg(body: &[u8], protocol: u8) -> Option<DiagRow> {
    if body.len() < 72 {
        return None;
    }
    let mut src = [0u8; 16];
    let mut dst = [0u8; 16];
    src.copy_from_slice(&body[8..24]);
    dst.copy_from_slice(&body[24..40]);
    let mut row = DiagRow {
        family: body[0],
        protocol,
        state: body[1],
        sport: u16::from_be_bytes([body[4], body[5]]),
        dport: u16::from_be_bytes([body[6], body[7]]),
        src,
        dst,
        ifindex: read_u32_le(body, 40)?,
        cookie: read_u64_le(body, 44)?,
        rqueue: read_u32_le(body, 56)?,
        wqueue: read_u32_le(body, 60)?,
        uid: read_u32_le(body, 64)?,
        inode: u64::from(read_u32_le(body, 68)?),
        ..DiagRow::default()
    };
    for (ty, p) in attrs(&body[72..]) {
        match ty {
            INET_DIAG_INFO => row.tcp = parse_tcp_info(p),
            INET_DIAG_CGROUP_ID => row.cgroup_id = read_u64_le(p, 0),
            INET_DIAG_SK_BPF_STORAGES => {
                for (t, one) in attrs(p) {
                    if t != SK_DIAG_BPF_STORAGE {
                        continue;
                    }
                    let mut id = None;
                    let mut value = None;
                    for (k, v) in attrs(one) {
                        match k {
                            SK_DIAG_BPF_STORAGE_MAP_ID => id = read_u32_le(v, 0),
                            SK_DIAG_BPF_STORAGE_MAP_VALUE => value = Some(v.to_vec()),
                            _ => {}
                        }
                    }
                    if let (Some(id), Some(v)) = (id, value) {
                        row.storages.push((id, v));
                    }
                }
            }
            _ => {}
        }
    }
    Some(row)
}

/// What one buffer of a netlink reply held.
#[derive(Debug, PartialEq, Eq)]
pub enum Part {
    More,
    Done,
    /// `NLMSG_ERROR` with this (negative) errno; 0 is a plain ack.
    Error(i32),
}

/// Parse the messages of one `recv` that answer `seq`.
pub fn parse_reply(data: &[u8], seq: u32, protocol: u8, out: &mut Vec<DiagRow>) -> Part {
    let mut off = 0usize;
    while off + 16 <= data.len() {
        let Some(len) = read_u32_le(data, off) else { break };
        let len = len as usize;
        if len < 16 || off + len > data.len() {
            break;
        }
        let ty = read_u16_le(data, off + 4).unwrap_or(0);
        let mseq = read_u32_le(data, off + 8).unwrap_or(0);
        if mseq == seq {
            match ty {
                NLMSG_DONE => return Part::Done,
                NLMSG_ERROR => {
                    let code = read_u32_le(data, off + 16).map(|c| c as i32).unwrap_or(-libc::EIO);
                    return Part::Error(code);
                }
                SOCK_DIAG_BY_FAMILY => {
                    if let Some(r) = parse_diag_msg(&data[off + 16..off + len], protocol) {
                        out.push(r);
                    }
                }
                _ => {}
            }
        }
        off += (len + 3) & !3;
    }
    Part::More
}

impl SockDiag {
    fn next_seq(&mut self) -> u32 {
        self.seq = self.seq.wrapping_add(1) & 0x7FFF_FFFF;
        if self.seq == 0 {
            self.seq = 1;
        }
        self.seq
    }

    fn exchange(&mut self, req: &[u8], protocol: u8, out: &mut Vec<DiagRow>) -> std::io::Result<()> {
        let seq = read_u32_le(req, 8).unwrap_or(0);
        let fd = self.ensure_open().ok_or_else(|| std::io::Error::other("no sock_diag socket"))?;
        // SAFETY: valid socket and buffer.
        let sent = unsafe { libc::send(fd, req.as_ptr().cast(), req.len(), 0) };
        if sent < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut buf = vec![0u8; 1 << 17];
        for _ in 0..100_000 {
            // SAFETY: valid socket and buffer.
            let n = unsafe { libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), 0) };
            if n < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if n == 0 {
                break;
            }
            match parse_reply(&buf[..n as usize], seq, protocol, out) {
                Part::More => {}
                Part::Done | Part::Error(0) => return Ok(()),
                Part::Error(e) => return Err(std::io::Error::from_raw_os_error(-e)),
            }
        }
        Err(std::io::Error::other("sock_diag reply did not end"))
    }

    /// Every socket of one family (`AF_INET`/`AF_INET6`) and protocol (`IPPROTO_TCP`/`IPPROTO_UDP`).
    pub fn dump(&mut self, family: u8, protocol: u8, storage_map_fds: &[i32]) -> std::io::Result<Vec<DiagRow>> {
        let seq = self.next_seq();
        let req = build_dump_req(seq, family, protocol, storage_map_fds);
        let mut out = Vec::new();
        self.exchange(&req, protocol, &mut out)?;
        Ok(out)
    }

    /// Close one socket from outside (`SOCK_DESTROY`, needs `CAP_NET_ADMIN`). The cookie makes it
    /// exact: a reused port or address never hits another socket.
    pub fn destroy(&mut self, row: &DiagRow) -> std::io::Result<()> {
        let seq = self.next_seq();
        let req = build_destroy_req(seq, row);
        let mut out = Vec::new();
        self.exchange(&req, row.protocol, &mut out)
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_tcp_table_v4_and_v6() {
        let v4 = b"  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n   0: 0100007F:1F90 0100007F:C350 01 00000000:00000000 00:00000000 00000000  1000        0 54321 1 0 0\n";
        let rows = parse_table(v4, "TCP", false);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].local, "127.0.0.1");
        assert_eq!(rows[0].lport, 8080);
        assert_eq!(rows[0].remote, "127.0.0.1");
        assert_eq!(rows[0].rport, 50000);
        assert_eq!(rows[0].state, ESTABLISHED);
        assert_eq!(rows[0].inode, 54321);

        let v6 = b"  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n   0: 0000000000000000FFFF00000100007F:01BB 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 99999 1 0 0\n";
        let rows6 = parse_table(v6, "TCP", true);
        assert_eq!(rows6.len(), 1);
        assert_eq!(rows6[0].local, "127.0.0.1");
        assert_eq!(rows6[0].lport, 443);
        assert_eq!(rows6[0].state, LISTEN);
    }

    fn diag_msg(cookie: u64, storage: Option<(u32, &[u8])>, cgroup: u64) -> Vec<u8> {
        let mut b = vec![0u8; 72];
        b[0] = AF_INET;
        b[1] = ESTABLISHED;
        b[4..6].copy_from_slice(&40000u16.to_be_bytes());
        b[6..8].copy_from_slice(&443u16.to_be_bytes());
        b[8..12].copy_from_slice(&[10, 0, 0, 2]);
        b[24..28].copy_from_slice(&[93, 184, 216, 34]);
        b[44..52].copy_from_slice(&cookie.to_ne_bytes());
        b[64..68].copy_from_slice(&1000u32.to_ne_bytes());
        b[68..72].copy_from_slice(&777u32.to_ne_bytes());
        put_attr(&mut b, INET_DIAG_CGROUP_ID, &cgroup.to_ne_bytes());
        if let Some((id, v)) = storage {
            let mut inner = Vec::new();
            put_attr(&mut inner, SK_DIAG_BPF_STORAGE_MAP_ID, &id.to_ne_bytes());
            put_attr(&mut inner, SK_DIAG_BPF_STORAGE_MAP_VALUE, v);
            let mut one = Vec::new();
            put_attr(&mut one, SK_DIAG_BPF_STORAGE | NLA_F_NESTED, &inner);
            put_attr(&mut b, INET_DIAG_SK_BPF_STORAGES | NLA_F_NESTED, &one);
        }
        b
    }

    fn frame(ty: u16, seq: u32, body: &[u8]) -> Vec<u8> {
        let mut m = vec![0u8; 16];
        m.extend_from_slice(body);
        while !m.len().is_multiple_of(4) {
            m.push(0);
        }
        header(&mut m, ty, 0, seq);
        m
    }

    #[test]
    fn dump_request_carries_the_storage_map() {
        let r = build_dump_req(7, AF_INET6, libc::IPPROTO_UDP as u8, &[42]);
        assert_eq!(read_u32_le(&r, 0), Some(r.len() as u32));
        assert_eq!(read_u16_le(&r, 6), Some(NLM_F_REQUEST | NLM_F_DUMP));
        assert_eq!((r[16], r[17]), (AF_INET6, libc::IPPROTO_UDP as u8));
        let a: Vec<_> = attrs(&r[72..]).collect();
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].0, INET_DIAG_REQ_SK_BPF_STORAGES);
        let inner: Vec<_> = attrs(a[0].1).collect();
        assert_eq!(inner, vec![(SK_DIAG_BPF_STORAGE_REQ_MAP_FD, &42u32.to_ne_bytes()[..])]);
        assert_eq!(build_dump_req(1, AF_INET, 6, &[]).len(), 72);
    }

    #[test]
    fn dump_reply_with_owner_storage_and_cgroup() {
        let owner = [9u8; 48];
        let mut data = frame(SOCK_DIAG_BY_FAMILY, 5, &diag_msg(0xabcdef, Some((31, &owner)), 4242));
        data.extend(frame(SOCK_DIAG_BY_FAMILY, 5, &diag_msg(2, None, 1)));
        data.extend(frame(SOCK_DIAG_BY_FAMILY, 6, &diag_msg(3, None, 1)));
        let mut out = Vec::new();
        assert_eq!(parse_reply(&data, 5, 6, &mut out), Part::More);
        assert_eq!(out.len(), 2);
        let r = &out[0];
        assert_eq!((r.sport, r.dport, r.cookie, r.uid, r.inode), (40000, 443, 0xabcdef, 1000, 777));
        assert_eq!(r.remote_ip().to_string(), "93.184.216.34");
        assert_eq!(r.local_ip().to_string(), "10.0.0.2");
        assert_eq!(r.cgroup_id, Some(4242));
        assert_eq!(r.storage(31), Some(&owner[..]));
        assert_eq!(out[1].storage(31), None);
        let done = frame(NLMSG_DONE, 5, &[0; 4]);
        assert_eq!(parse_reply(&done, 5, 6, &mut out), Part::Done);
        let err = frame(NLMSG_ERROR, 5, &(-(libc::EPERM)).to_ne_bytes());
        assert_eq!(parse_reply(&err, 5, 6, &mut out), Part::Error(-libc::EPERM));
    }

    #[test]
    fn destroy_request_is_exact() {
        let row = DiagRow {
            family: AF_INET,
            protocol: 6,
            sport: 40000,
            dport: 443,
            cookie: 0x1122_3344_5566_7788,
            src: [10, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            ..DiagRow::default()
        };
        let m = build_destroy_req(9, &row);
        assert_eq!(read_u16_le(&m, 4), Some(SOCK_DESTROY));
        assert_eq!(read_u16_le(&m, 6), Some(NLM_F_REQUEST | NLM_F_ACK));
        assert_eq!(&m[24..26], &40000u16.to_be_bytes());
        assert_eq!(read_u64_le(&m, 64), Some(0x1122_3344_5566_7788));
        assert_eq!(&m[28..32], &[10, 0, 0, 2]);
    }

    #[test]
    fn mapped_v6_addresses_show_as_v4() {
        let mut r = DiagRow { family: AF_INET6, ..DiagRow::default() };
        r.dst[10] = 0xff;
        r.dst[11] = 0xff;
        r.dst[12..16].copy_from_slice(&[1, 2, 3, 4]);
        assert_eq!(r.remote_ip().to_string(), "1.2.3.4");
    }
}
