//! TCP/UDP socket table reader, CPU-gated inode->PID mapper, and native Linux
//! `NETLINK_SOCK_DIAG` exact batch `tcp_info` queries.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::os::unix::io::{FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};

use crate::procfs;

pub const ESTABLISHED: u8 = 1;
pub const LISTEN: u8 = 10;

pub const AF_INET: u8 = 2;
pub const AF_INET6: u8 = 10;

const NETLINK_SOCK_DIAG: libc::c_int = 4;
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

pub fn tables(root: &Path, include_udp: bool) -> Vec<SocketRow> {
    let mut rows = Vec::new();
    let names: &[(&str, &'static str, bool)] = if include_udp {
        &[
            ("tcp", "TCP", false),
            ("tcp6", "TCP", true),
            ("udp", "UDP", false),
            ("udp6", "UDP", true),
        ]
    } else {
        &[("tcp", "TCP", false), ("tcp6", "TCP", true)]
    };
    for &(file, proto, v6) in names {
        if let Some(b) = procfs::read_all(&root.join("net").join(file)) {
            rows.extend(parse_table(&b, proto, v6));
        }
    }
    rows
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

#[derive(Debug, Clone, Copy)]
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
}
