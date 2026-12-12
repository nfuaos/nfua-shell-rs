//! Abstract `AF_UNIX` `SOCK_SEQPACKET` transport.
//!
//! Abstract names live in the network namespace, not the file system, so a game inside a Steam
//! runtime container (own mount namespace, host network) still reaches the daemon. Every peer is
//! checked with `SO_PEERCRED`: only the same uid is accepted.

use std::io;
use std::mem;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

use crate::msg::{Msg, MAX_MSG};

/// Max fds in one message (ring of 8 slots + timeline semaphore, with headroom).
pub const MAX_FDS: usize = 16;

/// `\0nfua-capture-<uid>` (the leading NUL makes it abstract). `NFUA_CAPTURE_INSTANCE=<tag>`
/// appends `-<tag>` (isolated test instances never meet the user's daemon).
pub fn abstract_name(uid: u32) -> Vec<u8> {
    let mut v = vec![0u8];
    v.extend_from_slice(format!("nfua-capture-{uid}").as_bytes());
    if let Ok(tag) = std::env::var("NFUA_CAPTURE_INSTANCE") {
        let tag: String = tag.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').take(32).collect();
        if !tag.is_empty() {
            v.push(b'-');
            v.extend_from_slice(tag.as_bytes());
        }
    }
    v
}

fn sockaddr(name: &[u8]) -> io::Result<(libc::sockaddr_un, libc::socklen_t)> {
    let mut addr: libc::sockaddr_un = unsafe { mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    if name.len() > addr.sun_path.len() {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    for (d, s) in addr.sun_path.iter_mut().zip(name) {
        *d = *s as libc::c_char;
    }
    let len = (mem::size_of::<libc::sa_family_t>() + name.len()) as libc::socklen_t;
    Ok((addr, len))
}

fn socket(nonblock: bool) -> io::Result<OwnedFd> {
    let flags = libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC | if nonblock { libc::SOCK_NONBLOCK } else { 0 };
    let fd = unsafe { libc::socket(libc::AF_UNIX, flags, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Daemon: listen on `name` (non-blocking listener).
pub fn listen(name: &[u8]) -> io::Result<OwnedFd> {
    let fd = socket(true)?;
    let (addr, len) = sockaddr(name)?;
    if unsafe { libc::bind(fd.as_raw_fd(), &addr as *const _ as *const libc::sockaddr, len) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::listen(fd.as_raw_fd(), 16) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fd)
}

/// Connect to `name`. The connect itself never blocks: with the listener's backlog full it
/// fails at once (`EAGAIN`) instead of parking the caller. `nonblock` keeps O_NONBLOCK on the
/// connected socket; otherwise it is cleared for blocking request/reply use.
pub fn connect(name: &[u8], nonblock: bool) -> io::Result<OwnedFd> {
    let fd = socket(true)?;
    let (addr, len) = sockaddr(name)?;
    if unsafe { libc::connect(fd.as_raw_fd(), &addr as *const _ as *const libc::sockaddr, len) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if !nonblock {
        let raw = fd.as_raw_fd();
        let fl = unsafe { libc::fcntl(raw, libc::F_GETFL) };
        if fl < 0 || unsafe { libc::fcntl(raw, libc::F_SETFL, fl & !libc::O_NONBLOCK) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(fd)
}

pub fn set_nonblock(fd: RawFd) -> io::Result<()> {
    let fl = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if fl < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Accept one pending connection (`Ok(None)` when none is pending). The new socket is
/// non-blocking and close-on-exec.
pub fn accept(listener: &OwnedFd) -> io::Result<Option<OwnedFd>> {
    let fd = unsafe {
        libc::accept4(
            listener.as_raw_fd(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
        )
    };
    if fd < 0 {
        let e = io::Error::last_os_error();
        return match e.raw_os_error() {
            Some(libc::EAGAIN) | Some(libc::ECONNABORTED) | Some(libc::EINTR) => Ok(None),
            _ => Err(e),
        };
    }
    Ok(Some(unsafe { OwnedFd::from_raw_fd(fd) }))
}

/// `(pid, uid, gid)` of the connected peer.
pub fn peer_cred(fd: &OwnedFd) -> io::Result<(i32, u32, u32)> {
    let mut cred: libc::ucred = unsafe { mem::zeroed() };
    let mut len = mem::size_of::<libc::ucred>() as libc::socklen_t;
    let r = unsafe {
        libc::getsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut _ as *mut libc::c_void,
            &mut len,
        )
    };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((cred.pid, cred.uid, cred.gid))
}

/// The peer runs as our own uid.
pub fn peer_is_self_uid(fd: &OwnedFd) -> bool {
    peer_cred(fd).is_ok_and(|(_, uid, _)| uid == unsafe { libc::geteuid() })
}

/// Send `bytes` with `fds` attached (`MSG_NOSIGNAL`: a dead peer is an error, never SIGPIPE).
pub fn send(fd: &OwnedFd, bytes: &[u8], fds: &[RawFd]) -> io::Result<()> {
    if fds.len() > MAX_FDS {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    let mut iov = libc::iovec { iov_base: bytes.as_ptr() as *mut libc::c_void, iov_len: bytes.len() };
    let space = unsafe { libc::CMSG_SPACE((mem::size_of::<RawFd>() * MAX_FDS) as u32) } as usize;
    let mut cbuf = vec![0u8; space];
    let mut msg: libc::msghdr = unsafe { mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    if !fds.is_empty() {
        let len = unsafe { libc::CMSG_SPACE(mem::size_of_val(fds) as u32) } as usize;
        msg.msg_control = cbuf.as_mut_ptr() as *mut libc::c_void;
        msg.msg_controllen = len as _;
        unsafe {
            let c = libc::CMSG_FIRSTHDR(&msg);
            (*c).cmsg_level = libc::SOL_SOCKET;
            (*c).cmsg_type = libc::SCM_RIGHTS;
            (*c).cmsg_len = libc::CMSG_LEN(mem::size_of_val(fds) as u32) as _;
            std::ptr::copy_nonoverlapping(fds.as_ptr(), libc::CMSG_DATA(c) as *mut RawFd, fds.len());
        }
    }
    loop {
        let n = unsafe { libc::sendmsg(fd.as_raw_fd(), &msg, libc::MSG_NOSIGNAL) };
        if n >= 0 {
            return if n as usize == bytes.len() { Ok(()) } else { Err(io::Error::from(io::ErrorKind::WriteZero)) };
        }
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::EINTR) {
            return Err(e);
        }
    }
}

/// Outcome of a receive.
pub enum Recv {
    Data(Vec<u8>, Vec<OwnedFd>),
    /// Non-blocking socket with nothing pending.
    WouldBlock,
    /// Orderly shutdown by the peer.
    Closed,
}

/// Receive one datagram and its fds (close-on-exec). A datagram or fd list that was truncated
/// is an error, and any fds that did arrive are closed.
pub fn recv(fd: &OwnedFd) -> io::Result<Recv> {
    let mut buf = vec![0u8; MAX_MSG];
    let mut iov = libc::iovec { iov_base: buf.as_mut_ptr() as *mut libc::c_void, iov_len: buf.len() };
    let space = unsafe { libc::CMSG_SPACE((mem::size_of::<RawFd>() * MAX_FDS) as u32) } as usize;
    let mut cbuf = vec![0u8; space];
    let mut msg: libc::msghdr = unsafe { mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cbuf.as_mut_ptr() as *mut libc::c_void;
    msg.msg_controllen = space as _;
    let n = loop {
        let n = unsafe { libc::recvmsg(fd.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC) };
        if n >= 0 {
            break n as usize;
        }
        let e = io::Error::last_os_error();
        match e.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::EAGAIN) => return Ok(Recv::WouldBlock),
            _ => return Err(e),
        }
    };
    let mut fds = Vec::new();
    unsafe {
        let mut c = libc::CMSG_FIRSTHDR(&msg);
        while !c.is_null() {
            if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                let data = libc::CMSG_DATA(c) as *const RawFd;
                let count = ((*c).cmsg_len as usize - libc::CMSG_LEN(0) as usize) / mem::size_of::<RawFd>();
                for i in 0..count {
                    fds.push(OwnedFd::from_raw_fd(*data.add(i)));
                }
            }
            c = libc::CMSG_NXTHDR(&msg, c);
        }
    }
    if msg.msg_flags & (libc::MSG_TRUNC | libc::MSG_CTRUNC) != 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated message"));
    }
    if n == 0 && fds.is_empty() {
        return Ok(Recv::Closed);
    }
    buf.truncate(n);
    Ok(Recv::Data(buf, fds))
}

/// Send a typed message with its fds.
pub fn send_msg(fd: &OwnedFd, m: &Msg, fds: &[RawFd]) -> io::Result<()> {
    if fds.len() != m.fd_count() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "fd count does not match the message"));
    }
    send(fd, &m.encode(), fds)
}

/// Receive a typed message; the fd count must match what the message says it carries.
pub fn recv_msg(fd: &OwnedFd) -> io::Result<Option<(Msg, Vec<OwnedFd>)>> {
    match recv(fd)? {
        Recv::Data(b, fds) => {
            let m = Msg::decode(&b).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad message"))?;
            if fds.len() != m.fd_count() {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected fds"));
            }
            Ok(Some((m, fds)))
        }
        Recv::WouldBlock => Ok(None),
        Recv::Closed => Err(io::Error::from(io::ErrorKind::UnexpectedEof)),
    }
}

/// A connected pair (tests and in-process plumbing).
pub fn pair() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut sv = [0; 2];
    if unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0, sv.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { (OwnedFd::from_raw_fd(sv[0]), OwnedFd::from_raw_fd(sv[1])) })
}

/// Non-blocking, close-on-exec eventfd.
pub fn eventfd() -> io::Result<OwnedFd> {
    let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Ring an eventfd (one `write(2)`, never blocks: a saturated counter just stays saturated).
pub fn ring(fd: RawFd) {
    let one: u64 = 1;
    unsafe {
        libc::write(fd, &one as *const u64 as *const libc::c_void, 8);
    }
}

/// Drain an eventfd; returns the count.
pub fn drain(fd: RawFd) -> u64 {
    let mut v: u64 = 0;
    let n = unsafe { libc::read(fd, &mut v as *mut u64 as *mut libc::c_void, 8) };
    if n == 8 {
        v
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ctl::CtlMap;
    use crate::msg::RingInfo;
    use std::sync::atomic::Ordering;

    #[test]
    fn fds_cross_the_socket_and_stay_usable() {
        let (a, b) = pair().unwrap();
        let (ctl_fd, ctl) = CtlMap::create().unwrap();
        let door = eventfd().unwrap();
        let ui = eventfd().unwrap();
        send_msg(&a, &Msg::Welcome, &[ctl_fd.as_raw_fd(), door.as_raw_fd(), ui.as_raw_fd()]).unwrap();
        let (m, fds) = recv_msg(&b).unwrap().unwrap();
        assert_eq!(m, Msg::Welcome);
        assert_eq!(fds.len(), 3);
        // Received fds are close-on-exec.
        for f in &fds {
            let fl = unsafe { libc::fcntl(f.as_raw_fd(), libc::F_GETFD) };
            assert!(fl & libc::FD_CLOEXEC != 0);
        }
        // The received control page is the same memory.
        let mine = CtlMap::open(&fds[0]).unwrap();
        ctl.present_work.store(5, Ordering::Release);
        assert_eq!(mine.present_work.load(Ordering::Acquire), 5);
        // The received doorbell is the same eventfd.
        ring(fds[1].as_raw_fd());
        assert_eq!(drain(door.as_raw_fd()), 1);
    }

    #[test]
    fn fd_count_mismatch_is_refused_both_ways() {
        let (a, b) = pair().unwrap();
        let e = eventfd().unwrap();
        assert!(send_msg(&a, &Msg::Welcome, &[e.as_raw_fd()]).is_err(), "sender checks");
        // A raw sender that lies: the receiver refuses and closes what came.
        send(&a, &Msg::RingAck { gen: 1 }.encode(), &[e.as_raw_fd()]).unwrap();
        assert!(recv_msg(&b).is_err());
        let ring = RingInfo { gen: 1, sync: crate::msg::SYNC_TIMELINE, n_slots: 1, w: 1, h: 1, vk_format: 44, usage: 0, mem_size: vec![4], mem_type: vec![0] };
        send(&a, &Msg::RingCreated(ring).encode(), &[]).unwrap();
        assert!(recv_msg(&b).is_err());
    }

    #[test]
    fn abstract_listener_checks_peer_uid_and_sees_eof() {
        let name = {
            let mut v = vec![0u8];
            v.extend_from_slice(format!("nfua-capture-test-{}-{:?}", std::process::id(), std::thread::current().id()).as_bytes());
            v
        };
        let l = listen(&name).unwrap();
        assert!(accept(&l).unwrap().is_none(), "nothing pending, never blocks");
        let c = connect(&name, false).unwrap();
        let s = accept(&l).unwrap().expect("pending connection");
        assert!(peer_is_self_uid(&s));
        let (pid, _, _) = peer_cred(&s).unwrap();
        assert_eq!(pid as u32, std::process::id());
        assert!(matches!(recv(&s).unwrap(), Recv::WouldBlock));
        send_msg(&c, &Msg::Command("status".into()), &[]).unwrap();
        assert_eq!(recv_msg(&s).unwrap().unwrap().0, Msg::Command("status".into()));
        drop(c);
        assert!(matches!(recv(&s).unwrap(), Recv::Closed));
        // A second daemon cannot take the same name.
        assert!(listen(&name).is_err());
    }

    #[test]
    fn name_is_abstract_and_per_uid() {
        let n = abstract_name(1000);
        assert_eq!(n[0], 0);
        assert_eq!(&n[1..], b"nfua-capture-1000");
    }
}
