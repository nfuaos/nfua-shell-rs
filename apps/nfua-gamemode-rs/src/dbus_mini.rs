//! Minimal zero-dependency D-Bus v1 (little-endian) client over Unix sockets.
//!
//! Supports `EXTERNAL` auth, `NEGOTIATE_UNIX_FD` (`SCM_RIGHTS` for logind delay
//! inhibitor FDs), `Hello`, `AddMatch`, method calls, and non-blocking signal
//! dispatch inside a single-threaded `poll(2)` loop (< 64 KB RSS overhead, zero GLib).

use std::env;
use std::ffi::{c_int, c_void};
use std::io::{self, Read, Write};
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use crate::sys;

const MSG_METHOD_CALL: u8 = 1;
const MSG_METHOD_RETURN: u8 = 2;
const MSG_ERROR: u8 = 3;
const MSG_SIGNAL: u8 = 4;

#[allow(dead_code)]
const FLAG_NO_AUTO_START: u8 = 0x2;

const HDR_PATH: u8 = 1;
const HDR_INTERFACE: u8 = 2;
const HDR_MEMBER: u8 = 3;
const HDR_REPLY_SERIAL: u8 = 5;
const HDR_DESTINATION: u8 = 6;
const HDR_SIGNATURE: u8 = 8;

const SOL_SOCKET: c_int = 1;
const SCM_RIGHTS: c_int = 1;

#[repr(C)]
struct IoVec {
    iov_base: *mut c_void,
    iov_len: usize,
}

#[repr(C)]
struct MsgHdr {
    msg_name: *mut c_void,
    msg_namelen: u32,
    msg_iov: *mut IoVec,
    msg_iovlen: usize,
    msg_control: *mut c_void,
    msg_controllen: usize,
    msg_flags: c_int,
}

#[repr(C)]
struct CMsgHdr {
    cmsg_len: usize,
    cmsg_level: c_int,
    cmsg_type: c_int,
}

extern "C" {
    fn recvmsg(sockfd: c_int, msg: *mut MsgHdr, flags: c_int) -> isize;
}

fn cmsg_align(len: usize) -> usize {
    let a = std::mem::size_of::<usize>();
    (len + a - 1) & !(a - 1)
}

#[derive(Debug)]
pub struct DbusMessage {
    pub msg_type: u8,
    pub _serial: u32,
    pub reply_serial: Option<u32>,
    pub path: String,
    pub interface: String,
    pub member: String,
    pub body: Vec<u8>,
    pub fds: Vec<OwnedFd>,
}

pub struct DbusConn {
    stream: UnixStream,
    next_serial: u32,
    rx_buf: Vec<u8>,
    rx_fds: Vec<OwnedFd>,
}

fn parse_unix_address(addr: &str) -> Option<String> {
    for part in addr.split(';') {
        if let Some(rest) = part.strip_prefix("unix:") {
            for kv in rest.split(',') {
                if let Some(p) = kv.strip_prefix("path=") {
                    return Some(p.to_string());
                }
                if let Some(a) = kv.strip_prefix("abstract=") {
                    return Some(format!("\0{a}"));
                }
            }
        }
    }
    None
}

fn connect_unix_addr(addr: &str) -> io::Result<UnixStream> {
    let target = parse_unix_address(addr)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "unsupported dbus address"))?;
    if let Some(abs_name) = target.strip_prefix('\0') {
        use std::os::linux::net::SocketAddrExt;
        use std::os::unix::net::SocketAddr;
        let sa = SocketAddr::from_abstract_name(abs_name.as_bytes())?;
        UnixStream::connect_addr(&sa)
    } else {
        UnixStream::connect(&target)
    }
}

fn hex_uid(uid: u32) -> String {
    let s = uid.to_string();
    let mut out = String::with_capacity(s.len() * 2);
    for b in s.bytes() {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn read_crlf_line(stream: &mut UnixStream) -> io::Result<String> {
    let mut buf = Vec::with_capacity(128);
    let mut b = [0u8; 1];
    loop {
        let n = stream.read(&mut b)?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof during auth"));
        }
        buf.push(b[0]);
        if buf.ends_with(b"\r\n") {
            buf.truncate(buf.len() - 2);
            return Ok(String::from_utf8_lossy(&buf).into_owned());
        }
        if buf.len() > 4096 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "auth line too long"));
        }
    }
}

impl DbusConn {
    pub fn connect_address(addr: &str) -> io::Result<Self> {
        let mut stream = connect_unix_addr(addr)?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));

        let auth = format!("\0AUTH EXTERNAL {}\r\n", hex_uid(sys::real_uid()));
        stream.write_all(auth.as_bytes())?;
        let line = read_crlf_line(&mut stream)?;
        if !line.starts_with("OK ") {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, line));
        }

        stream.write_all(b"NEGOTIATE_UNIX_FD\r\n")?;
        let _fd_line = read_crlf_line(&mut stream)?;

        stream.write_all(b"BEGIN\r\n")?;

        let mut conn = Self {
            stream,
            next_serial: 1,
            rx_buf: Vec::with_capacity(4096),
            rx_fds: Vec::new(),
        };
        let _ = conn.call(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "Hello",
            "",
            &[],
            0,
            Duration::from_secs(3),
        )?;
        Ok(conn)
    }

    pub fn connect_session() -> io::Result<Self> {
        let addr = env::var("DBUS_SESSION_BUS_ADDRESS")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                format!(
                    "unix:path={}/bus",
                    nfua_common_rs::paths::runtime_dir().display()
                )
            });
        Self::connect_address(&addr)
    }

    pub fn connect_system() -> io::Result<Self> {
        if let Ok(addr) = env::var("NFUA_GAMEMODE_SYSTEM_BUS") {
            if !addr.is_empty() {
                return Self::connect_address(&addr);
            }
        }
        Self::connect_address("unix:path=/run/dbus/system_bus_socket")
    }

    pub fn as_raw_fd(&self) -> RawFd {
        self.stream.as_raw_fd()
    }

    pub fn set_nonblocking(&self, nb: bool) -> io::Result<()> {
        self.stream.set_nonblocking(nb)
    }

    fn alloc_serial(&mut self) -> u32 {
        let s = self.next_serial;
        self.next_serial = self.next_serial.wrapping_add(1).max(1);
        s
    }

    fn recv_more(&mut self) -> io::Result<usize> {
        let mut data = [0u8; 4096];
        let mut iov = IoVec {
            iov_base: data.as_mut_ptr().cast(),
            iov_len: data.len(),
        };
        let mut ctrl = [0u8; 256];
        let mut hdr = MsgHdr {
            msg_name: std::ptr::null_mut(),
            msg_namelen: 0,
            msg_iov: &mut iov,
            msg_iovlen: 1,
            msg_control: ctrl.as_mut_ptr().cast(),
            msg_controllen: ctrl.len(),
            msg_flags: 0,
        };
        // SAFETY: `self.stream` fd is open and `hdr`, `iov`, `ctrl` are valid mutable buffers.
        let n = unsafe { recvmsg(self.stream.as_raw_fd(), &mut hdr, 0) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "dbus closed"));
        }
        self.rx_buf.extend_from_slice(&data[..n as usize]);

        // Extract any SCM_RIGHTS FDs
        let mut off = 0usize;
        let hdr_sz = cmsg_align(std::mem::size_of::<CMsgHdr>());
        while off + std::mem::size_of::<CMsgHdr>() <= hdr.msg_controllen {
            // SAFETY: `off` is bounds-checked within `ctrl[..msg_controllen]`.
            let cm = unsafe { &*(ctrl.as_ptr().add(off) as *const CMsgHdr) };
            if cm.cmsg_len < std::mem::size_of::<CMsgHdr>() || off + cm.cmsg_len > hdr.msg_controllen {
                break;
            }
            if cm.cmsg_level == SOL_SOCKET && cm.cmsg_type == SCM_RIGHTS {
                let data_start = off + hdr_sz;
                let data_end = off + cm.cmsg_len;
                let mut pos = data_start;
                while pos + 4 <= data_end {
                    let fd = i32::from_ne_bytes([
                        ctrl[pos],
                        ctrl[pos + 1],
                        ctrl[pos + 2],
                        ctrl[pos + 3],
                    ]);
                    if fd >= 0 {
                        // SAFETY: Kernel transferred ownership of `fd` via `SCM_RIGHTS`.
                        self.rx_fds.push(unsafe { OwnedFd::from_raw_fd(fd) });
                    }
                    pos += 4;
                }
            }
            let step = cmsg_align(cm.cmsg_len);
            if step == 0 {
                break;
            }
            off += step;
        }
        Ok(n as usize)
    }

    pub fn try_pop_message(&mut self) -> Option<DbusMessage> {
        if self.rx_buf.len() < 16 {
            return None;
        }
        if self.rx_buf[0] != b'l' {
            return None;
        }
        let msg_type = self.rx_buf[1];
        let body_len = u32::from_le_bytes(self.rx_buf[4..8].try_into().ok()?) as usize;
        let serial = u32::from_le_bytes(self.rx_buf[8..12].try_into().ok()?);
        let fields_len = u32::from_le_bytes(self.rx_buf[12..16].try_into().ok()?) as usize;
        let hdr_end = align8(16 + fields_len);
        let total = hdr_end + body_len;
        if self.rx_buf.len() < total {
            return None;
        }

        let mut path = String::new();
        let mut interface = String::new();
        let mut member = String::new();
        let mut reply_serial = None;
        let mut unix_fd_count = 0usize;

        let mut pos = 16usize;
        let f_end = 16 + fields_len;
        while pos < f_end {
            pos = align8(pos);
            if pos >= f_end {
                break;
            }
            let code = self.rx_buf[pos];
            pos += 1;
            if pos >= f_end {
                break;
            }
            let sig_len = self.rx_buf[pos] as usize;
            pos += 1;
            if pos + sig_len + 1 > f_end {
                break;
            }
            let vsig = String::from_utf8_lossy(&self.rx_buf[pos..pos + sig_len]).into_owned();
            pos += sig_len + 1;
            match vsig.as_str() {
                "o" | "s" => {
                    pos = align4(pos);
                    if let Some((s, next)) = read_dbus_str(&self.rx_buf, pos) {
                        pos = next;
                        match code {
                            HDR_PATH => path = s,
                            HDR_INTERFACE => interface = s,
                            HDR_MEMBER => member = s,
                            _ => {}
                        }
                    } else {
                        break;
                    }
                }
                "g" => {
                    if let Some((_s, next)) = read_dbus_sig(&self.rx_buf, pos) {
                        pos = next;
                    } else {
                        break;
                    }
                }
                "u" => {
                    pos = align4(pos);
                    if pos + 4 <= f_end {
                        let v = u32::from_le_bytes(self.rx_buf[pos..pos + 4].try_into().unwrap());
                        pos += 4;
                        if code == HDR_REPLY_SERIAL {
                            reply_serial = Some(v);
                        } else if code == 9 {
                            // HDR_UNIX_FDS
                            unix_fd_count = v as usize;
                        }
                    } else {
                        break;
                    }
                }
                _ => break,
            }
        }

        let body = self.rx_buf[hdr_end..total].to_vec();
        self.rx_buf.drain(..total);
        let take = unix_fd_count.min(self.rx_fds.len());
        let fds: Vec<OwnedFd> = self.rx_fds.drain(..take).collect();

        Some(DbusMessage {
            msg_type,
            _serial: serial,
            reply_serial,
            path,
            interface,
            member,
            body,
            fds,
        })
    }

    pub fn poll_incoming(&mut self) -> io::Result<Vec<DbusMessage>> {
        loop {
            match self.recv_more() {
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e),
            }
        }
        let mut out = Vec::new();
        while let Some(m) = self.try_pop_message() {
            out.push(m);
        }
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn call(
        &mut self,
        dest: &str,
        path: &str,
        iface: &str,
        member: &str,
        sig: &str,
        body: &[u8],
        flags: u8,
        timeout: Duration,
    ) -> io::Result<DbusMessage> {
        let serial = self.alloc_serial();
        let pkt = encode_method_call(serial, dest, path, iface, member, sig, body, flags);
        let _ = self.stream.set_nonblocking(false);
        let _ = self.stream.set_write_timeout(Some(timeout));
        let _ = self.stream.set_read_timeout(Some(timeout));
        self.stream.write_all(&pkt)?;

        let deadline = Instant::now() + timeout;
        let mut deferred_signals = Vec::new();
        loop {
            while let Some(msg) = self.try_pop_message() {
                if msg.reply_serial == Some(serial)
                    && (msg.msg_type == MSG_METHOD_RETURN || msg.msg_type == MSG_ERROR)
                {
                    // Return deferred signals? For initial setup calls none are lost;
                    // we only care about reply here.
                    let _ = deferred_signals;
                    if msg.msg_type == MSG_ERROR {
                        return Err(io::Error::other("dbus error reply"));
                    }
                    return Ok(msg);
                }
                if msg.msg_type == MSG_SIGNAL {
                    deferred_signals.push(msg);
                }
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "dbus call timeout"));
            }
            self.recv_more()?;
        }
    }

    pub fn add_match(&mut self, rule: &str) -> io::Result<()> {
        let mut body = Vec::new();
        write_dbus_str(&mut body, rule);
        let _ = self.call(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "AddMatch",
            "s",
            &body,
            0,
            Duration::from_secs(3),
        )?;
        Ok(())
    }

    #[allow(dead_code)]
    pub fn call_no_autostart(
        &mut self,
        dest: &str,
        path: &str,
        iface: &str,
        member: &str,
        sig: &str,
        body: &[u8],
    ) -> io::Result<DbusMessage> {
        self.call(
            dest,
            path,
            iface,
            member,
            sig,
            body,
            FLAG_NO_AUTO_START,
            Duration::from_secs(3),
        )
    }
}

// ------------------------------------------------------------------ wire helpers

fn align4(n: usize) -> usize {
    (n + 3) & !3
}

fn align8(n: usize) -> usize {
    (n + 7) & !7
}

fn pad_to(buf: &mut Vec<u8>, align: usize) {
    while !buf.len().is_multiple_of(align) {
        buf.push(0);
    }
}

pub fn write_dbus_str(buf: &mut Vec<u8>, s: &str) {
    pad_to(buf, 4);
    buf.extend_from_slice(&(s.len() as u32).to_le_bytes());
    buf.extend_from_slice(s.as_bytes());
    buf.push(0);
}

pub fn write_dbus_u32(buf: &mut Vec<u8>, v: u32) {
    pad_to(buf, 4);
    buf.extend_from_slice(&v.to_le_bytes());
}

pub fn read_dbus_str(buf: &[u8], pos: usize) -> Option<(String, usize)> {
    let pos = align4(pos);
    if pos + 4 > buf.len() {
        return None;
    }
    let len = u32::from_le_bytes(buf[pos..pos + 4].try_into().ok()?) as usize;
    let start = pos + 4;
    if start + len + 1 > buf.len() {
        return None;
    }
    let s = String::from_utf8_lossy(&buf[start..start + len]).into_owned();
    Some((s, start + len + 1))
}

fn read_dbus_sig(buf: &[u8], pos: usize) -> Option<(String, usize)> {
    if pos >= buf.len() {
        return None;
    }
    let len = buf[pos] as usize;
    let start = pos + 1;
    if start + len + 1 > buf.len() {
        return None;
    }
    let s = String::from_utf8_lossy(&buf[start..start + len]).into_owned();
    Some((s, start + len + 1))
}

pub fn read_dbus_u32(buf: &[u8], pos: usize) -> Option<(u32, usize)> {
    let pos = align4(pos);
    if pos + 4 > buf.len() {
        return None;
    }
    let v = u32::from_le_bytes(buf[pos..pos + 4].try_into().ok()?);
    Some((v, pos + 4))
}

pub fn read_dbus_bool(buf: &[u8], pos: usize) -> Option<(bool, usize)> {
    read_dbus_u32(buf, pos).map(|(v, n)| (v != 0, n))
}

/// Decode a `v` holding `b` (for `LockedHint` Properties.Get reply).
pub fn decode_variant_bool(body: &[u8]) -> Option<bool> {
    let (sig, pos) = read_dbus_sig(body, 0)?;
    if sig != "b" {
        return None;
    }
    read_dbus_bool(body, pos).map(|(b, _)| b)
}

/// Decode a `v` holding `(so)` (for `org.freedesktop.login1.User.Display` reply).
pub fn decode_variant_display_path(body: &[u8]) -> Option<String> {
    let (sig, pos) = read_dbus_sig(body, 0)?;
    if sig != "(so)" {
        return None;
    }
    let pos = align8(pos);
    let (_id, pos) = read_dbus_str(body, pos)?;
    let (path, _) = read_dbus_str(body, pos)?;
    Some(path)
}

/// Inspect `PropertiesChanged(sa{sv}as)` body to see if `LockedHint` changed to `true`,
/// or was invalidated (`(changed_true, invalidated)`).
pub fn decode_locked_hint_change(body: &[u8]) -> (bool, bool) {
    let Some((_iface, mut pos)) = read_dbus_str(body, 0) else {
        return (false, false);
    };
    let Some((dict_len, p2)) = read_dbus_u32(body, pos) else {
        return (false, false);
    };
    pos = align8(p2);
    let dict_end = (pos + dict_len as usize).min(body.len());
    let mut changed_true = false;

    while pos < dict_end {
        pos = align8(pos);
        if pos >= dict_end {
            break;
        }
        let Some((key, p_after_k)) = read_dbus_str(body, pos) else {
            break;
        };
        let Some((vsig, p_after_sig)) = read_dbus_sig(body, p_after_k) else {
            break;
        };
        pos = p_after_sig;
        match vsig.as_str() {
            "b" => {
                let Some((b, next)) = read_dbus_bool(body, pos) else {
                    break;
                };
                if key == "LockedHint" && b {
                    changed_true = true;
                }
                pos = next;
            }
            "u" | "i" => {
                pos = align4(pos) + 4;
            }
            "t" | "x" | "d" => {
                pos = align8(pos) + 8;
            }
            "y" => {
                pos += 1;
            }
            "s" | "o" => {
                let Some((_, next)) = read_dbus_str(body, pos) else {
                    break;
                };
                pos = next;
            }
            _ => {
                // Unknown variant type inside dict; exit dict loop to still parse invalidated list
                break;
            }
        }
    }

    let mut invalidated = false;
    pos = dict_end;
    if let Some((arr_len, p3)) = read_dbus_u32(body, pos) {
        let mut ap = p3;
        let a_end = (ap + arr_len as usize).min(body.len());
        while ap < a_end {
            let Some((name, next)) = read_dbus_str(body, ap) else {
                break;
            };
            if name == "LockedHint" {
                invalidated = true;
            }
            ap = next;
        }
    }
    (changed_true, invalidated)
}

fn push_hdr_str(fields: &mut Vec<u8>, code: u8, sig: u8, val: &str) {
    pad_to(fields, 8);
    fields.push(code);
    fields.push(1);
    fields.push(sig);
    fields.push(0);
    if sig == b'g' {
        fields.push(val.len() as u8);
        fields.extend_from_slice(val.as_bytes());
        fields.push(0);
    } else {
        write_dbus_str(fields, val);
    }
}

#[allow(clippy::too_many_arguments)]
fn encode_method_call(
    serial: u32,
    dest: &str,
    path: &str,
    iface: &str,
    member: &str,
    sig: &str,
    body: &[u8],
    flags: u8,
) -> Vec<u8> {
    let mut fields = Vec::with_capacity(128);
    push_hdr_str(&mut fields, HDR_PATH, b'o', path);
    push_hdr_str(&mut fields, HDR_INTERFACE, b's', iface);
    push_hdr_str(&mut fields, HDR_MEMBER, b's', member);
    push_hdr_str(&mut fields, HDR_DESTINATION, b's', dest);
    if !sig.is_empty() {
        push_hdr_str(&mut fields, HDR_SIGNATURE, b'g', sig);
    }

    let mut pkt = Vec::with_capacity(16 + fields.len() + 8 + body.len());
    pkt.push(b'l');
    pkt.push(MSG_METHOD_CALL);
    pkt.push(flags);
    pkt.push(1);
    pkt.extend_from_slice(&(body.len() as u32).to_le_bytes());
    pkt.extend_from_slice(&serial.to_le_bytes());
    pkt.extend_from_slice(&(fields.len() as u32).to_le_bytes());
    pkt.extend_from_slice(&fields);
    pad_to(&mut pkt, 8);
    pkt.extend_from_slice(body);
    pkt
}
