//! Fail-closed xsecurelock auth module (`--auth`), 1:1 port of `auth/auth_nfua.c`.
//!
//! Security & fail-closed invariants:
//! - Disables core dumps & same-uid ptrace (`PR_SET_DUMPABLE = 0`).
//! - Stores password bytes in an `mmap` + `mlock` + `MADV_DONTDUMP` page, wiped via
//!   volatile writes + compiler fence on submit, cancel, error, and `Drop`.
//! - Connects to `NFUA_LOCK_UI_SOCK` (verifying `SO_PEERCRED` UID), waiting boundedly
//!   (`NFUA_LOCK_UI_GRACE`) if `<sock>.pid` names a live starting lock UI, otherwise
//!   draining stdin and exec'ing stock `auth_x11` so the user can always unlock.
//! - Speaks the exact `xsecurelock` `authproto_pam` packet protocol (`P`, `U`, `i`, `e` in;
//!   `p`, `x` out) and exits `0` ONLY when `authproto_pam` exits `0` without cancellation.

use std::env;
use std::ffi::CString;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{compiler_fence, Ordering};
use std::time::{Duration, Instant};

pub const PWMAX: usize = 256;
pub const DEF_AUTHPROTO: &str = "/usr/libexec/xsecurelock/authproto_pam";
pub const DEF_FALLBACK: &str = "/usr/libexec/xsecurelock/auth_x11";

/// Page-aligned mlocked password buffer with guaranteed volatile zeroization on `Drop`.
pub struct LockedPasswordBuf {
    ptr: *mut u8,
    cap: usize,
    len: usize,
    /// A multi-byte UTF-8 character did not fit: drop its continuation bytes too,
    /// so the buffer never holds half a character (e.g. a Cyrillic letter at the limit).
    skip_cont: bool,
}

impl LockedPasswordBuf {
    pub fn new() -> io::Result<Self> {
        let cap = 4096usize;
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                cap,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if ptr == libc::MAP_FAILED || ptr.is_null() {
            return Err(io::Error::last_os_error());
        }
        unsafe {
            let _ = libc::mlock(ptr, cap);
            let _ = libc::madvise(ptr, cap, libc::MADV_DONTDUMP);
        }
        Ok(Self {
            ptr: ptr.cast::<u8>(),
            cap,
            len: 0,
            skip_cont: false,
        })
    }

    pub fn as_bytes(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn push_byte(&mut self, b: u8) -> bool {
        if (b & 0xc0) == 0x80 {
            if self.skip_cont {
                return false;
            }
        } else {
            let need = match b {
                0xf0..=0xff => 4,
                0xe0..=0xef => 3,
                0xc0..=0xdf => 2,
                _ => 1,
            };
            self.skip_cont = self.len + need > PWMAX;
            if self.skip_cont {
                return false;
            }
        }
        if self.len >= PWMAX {
            return false;
        }
        unsafe {
            std::ptr::write_volatile(self.ptr.add(self.len), b);
        }
        self.len += 1;
        true
    }

    /// Count UTF-8 characters (leading bytes) for UI dot count.
    pub fn char_count(&self) -> usize {
        self.as_bytes()
            .iter()
            .filter(|&&b| (b & 0xc0) != 0x80)
            .count()
    }

    /// Remove one UTF-8 character and zero its bytes immediately.
    pub fn backspace(&mut self) {
        while self.len > 0 {
            self.len -= 1;
            let b = unsafe { std::ptr::read_volatile(self.ptr.add(self.len)) };
            unsafe {
                std::ptr::write_volatile(self.ptr.add(self.len), 0);
            }
            if (b & 0xc0) != 0x80 {
                break;
            }
        }
        compiler_fence(Ordering::SeqCst);
    }

    pub fn wipe(&mut self) {
        for i in 0..PWMAX + 1 {
            unsafe {
                std::ptr::write_volatile(self.ptr.add(i), 0);
            }
        }
        compiler_fence(Ordering::SeqCst);
        self.len = 0;
        self.skip_cont = false;
    }
}

impl Drop for LockedPasswordBuf {
    fn drop(&mut self) {
        self.wipe();
        unsafe {
            let _ = libc::munlock(self.ptr.cast(), self.cap);
            let _ = libc::munmap(self.ptr.cast(), self.cap);
        }
    }
}

/// Write a single `authproto` packet: `<type> <len>\n<payload>\n`.
pub fn write_authproto_packet<W: Write>(w: &mut W, kind: u8, payload: &[u8]) -> io::Result<()> {
    let header = format!("{} {}\n", kind as char, payload.len());
    w.write_all(header.as_bytes())?;
    w.write_all(payload)?;
    w.write_all(b"\n")?;
    w.flush()
}

/// Read a single `authproto` packet, sanitizing control chars in `msg` (max `cap` bytes).
/// Returns `Ok(Some((kind, msg)))`, or `Ok(None)` at clean EOF / malformed framing.
pub fn read_authproto_packet<R: Read>(r: &mut R, cap: usize) -> io::Result<Option<(u8, String)>> {
    let mut b = [0u8; 1];
    let read_one = |r: &mut R, b: &mut [u8; 1]| -> io::Result<Option<u8>> {
        loop {
            match r.read(b) {
                Ok(0) => return Ok(None),
                Ok(_) => return Ok(Some(b[0])),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
    };
    let Some(kind) = read_one(r, &mut b)? else {
        return Ok(None);
    };
    if read_one(r, &mut b)? != Some(b' ') {
        return Ok(None);
    }
    let mut len = 0usize;
    let mut c;
    loop {
        let Some(ch) = read_one(r, &mut b)? else {
            return Ok(None);
        };
        c = ch;
        if c.is_ascii_digit() {
            len = len * 10 + (c - b'0') as usize;
            if len > 0xffff {
                return Ok(None);
            }
        } else {
            break;
        }
    }
    if c != b'\n' {
        return Ok(None);
    }
    let mut msg = Vec::with_capacity(len.min(cap));
    for _ in 0..len {
        let Some(ch) = read_one(r, &mut b)? else {
            return Ok(None);
        };
        if msg.len() < cap {
            msg.push(if ch == b'\n' || ch < 0x20 { b' ' } else { ch });
        }
    }
    if read_one(r, &mut b)? != Some(b'\n') {
        return Ok(None);
    }
    Ok(Some((kind, String::from_utf8_lossy(&msg).into_owned())))
}

/// True when `<sock>.pid` names a live lock UI process of the current user (still starting).
pub fn ui_starting(sock_path: &Path) -> bool {
    let pid_file = Path::new(&format!("{}.pid", sock_path.to_string_lossy())).to_path_buf();
    let Ok(c_path) = CString::new(pid_file.as_os_str().as_bytes()) else {
        return false;
    };
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if fd < 0 {
        return false;
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(owned.as_raw_fd(), &mut st) } != 0 {
        return false;
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG || st.st_uid != unsafe { libc::getuid() } {
        return false;
    }
    let mut buf = [0u8; 32];
    let n = unsafe { libc::read(owned.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len() - 1) };
    if n <= 0 {
        return false;
    }
    let text = String::from_utf8_lossy(&buf[..n as usize]);
    let Ok(pid) = text.trim().parse::<u32>() else {
        return false;
    };
    if pid <= 1 || pid > 0x3fff_ffff {
        return false;
    }
    if !crate::x11_util::proc_alive(pid) {
        return false;
    }
    let Ok(status) = fs::read_to_string(format!("/proc/{pid}/status")) else {
        return false;
    };
    let uid_ok = status
        .lines()
        .find_map(|l| l.strip_prefix("Uid:"))
        .and_then(|r| r.split_whitespace().next())
        .and_then(|v| v.parse::<u32>().ok())
        .map(|u| u == unsafe { libc::getuid() })
        .unwrap_or(false);
    if !uid_ok {
        return false;
    }
    let Some(cmd) = crate::x11_util::proc_cmdline_bytes(pid) else {
        return false;
    };
    let cmd_str = String::from_utf8_lossy(&cmd);
    cmd_str.contains("lockui.py")
        || cmd_str.contains("saver_nfua")
        || cmd_str.contains("nfua-lockscreen")
}

fn verify_peer_uid(stream: &UnixStream) -> bool {
    let mut cred = libc::ucred {
        pid: 0,
        uid: u32::MAX,
        gid: u32::MAX,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    rc == 0 && cred.uid == unsafe { libc::getuid() }
}

fn exec_fallback(pw: &mut LockedPasswordBuf) -> ! {
    let fb = env::var("NFUA_LOCK_FALLBACK")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEF_FALLBACK.to_string());
    eprintln!("auth_nfua: no lock-screen UI, using {fb}");
    pw.wipe();
    // Drain any buffered stdin bytes so the fallback prompt starts empty
    unsafe {
        let fl = libc::fcntl(0, libc::F_GETFL);
        if fl >= 0 && libc::fcntl(0, libc::F_SETFL, fl | libc::O_NONBLOCK) == 0 {
            let mut junk = [0u8; 256];
            while libc::read(0, junk.as_mut_ptr().cast(), junk.len()) > 0 {}
            for b in &mut junk {
                std::ptr::write_volatile(b, 0);
            }
            compiler_fence(Ordering::SeqCst);
            libc::fcntl(0, libc::F_SETFL, fl);
        }
    }
    if let Ok(c_fb) = CString::new(fb.as_bytes()) {
        let c_arg0 = CString::new("auth_x11").unwrap();
        let argv = [c_arg0.as_ptr(), std::ptr::null()];
        unsafe {
            libc::execv(c_fb.as_ptr(), argv.as_ptr());
        }
    }
    eprintln!("auth_nfua: cannot start {fb}: {}", io::Error::last_os_error());
    unsafe { libc::_exit(1) }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InputAction {
    Submit,
    Cancel,
    OkPressed,
}

struct AuthSession {
    ui: UnixStream,
    ui_buf: Vec<u8>,
    pw: LockedPasswordBuf,
    shown_dots: usize,
    idle_ms: i32,
    fresh: bool,
}

impl AuthSession {
    fn say(&mut self, msg: &str) -> Result<(), ()> {
        let mut line = msg.as_bytes().to_vec();
        if line.len() > 598 {
            line.truncate(598);
        }
        line.push(b'\n');
        let n = unsafe {
            libc::send(
                self.ui.as_raw_fd(),
                line.as_ptr().cast(),
                line.len(),
                libc::MSG_NOSIGNAL,
            )
        };
        if n == line.len() as isize {
            Ok(())
        } else {
            Err(())
        }
    }

    fn show_dots(&mut self) -> Result<(), ()> {
        let n = self.pw.char_count();
        if n != self.shown_dots {
            self.shown_dots = n;
            self.say(&format!("dots {n}"))?;
        }
        Ok(())
    }

    fn read_ui_action(&mut self) -> Result<Option<InputAction>, ()> {
        let mut tmp = [0u8; 256];
        let r = unsafe {
            libc::recv(
                self.ui.as_raw_fd(),
                tmp.as_mut_ptr().cast(),
                tmp.len(),
                0,
            )
        };
        if r <= 0 {
            return Err(());
        }
        self.ui_buf.extend_from_slice(&tmp[..r as usize]);
        let mut act = None;
        while let Some(pos) = self.ui_buf.iter().position(|&b| b == b'\n') {
            let line = String::from_utf8_lossy(&self.ui_buf[..pos]).into_owned();
            self.ui_buf.drain(..=pos);
            match line.trim() {
                "submit" => act = Some(InputAction::Submit),
                "cancel" => act = Some(InputAction::Cancel),
                "ok" => act = Some(InputAction::OkPressed),
                _ => {}
            }
        }
        if self.ui_buf.len() >= 255 {
            self.ui_buf.clear();
        }
        Ok(act)
    }

    fn wait_input(&mut self, wrong_mode: bool, stdin_fd: RawFd) -> Result<InputAction, ()> {
        let mut last = Instant::now();
        loop {
            let elapsed = last.elapsed().as_millis() as i32;
            let left = self.idle_ms - elapsed;
            if left <= 0 {
                return Ok(InputAction::Cancel);
            }
            let mut pfds = [
                libc::pollfd {
                    fd: stdin_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: self.ui.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let r = unsafe { libc::poll(pfds.as_mut_ptr(), 2, left) };
            if r < 0 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(());
            }
            if pfds[1].revents != 0 {
                if let Some(a) = self.read_ui_action()? {
                    if a == InputAction::Cancel {
                        return Ok(InputAction::Cancel);
                    }
                    if !wrong_mode && a == InputAction::Submit && !self.pw.is_empty() {
                        return Ok(InputAction::Submit);
                    }
                    if wrong_mode && matches!(a, InputAction::OkPressed | InputAction::Submit) {
                        return Ok(InputAction::OkPressed);
                    }
                }
            }
            if pfds[0].revents == 0 {
                continue;
            }
            let mut ch = 0u8;
            let n = unsafe { libc::read(stdin_fd, (&mut ch as *mut u8).cast(), 1) };
            if n < 0 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(());
            }
            if n == 0 {
                return Ok(InputAction::Cancel);
            }
            last = Instant::now();
            let was_fresh = self.fresh;
            self.fresh = false;
            if wrong_mode {
                if matches!(ch, b'\r' | b'\n' | b' ' | 0x1b) {
                    return Ok(InputAction::OkPressed);
                }
                continue;
            }
            match ch {
                b'\r' | b'\n' => {
                    if !was_fresh && !self.pw.is_empty() {
                        return Ok(InputAction::Submit);
                    }
                }
                0x1b => {
                    if !was_fresh {
                        return Ok(InputAction::Cancel);
                    }
                }
                0x08 | 0x7f => {
                    self.pw.backspace();
                    self.show_dots()?;
                }
                0x01 | 0x15 => {
                    self.pw.wipe();
                    self.show_dots()?;
                }
                0x13 => {
                    self.say("layoutnext")?;
                }
                b' ' if was_fresh => {}
                c if c >= 0x20 => {
                    self.pw.push_byte(c);
                    self.show_dots()?;
                }
                _ => {}
            }
        }
    }

    /// Run one PAM attempt against `authproto_pam`.
    /// Returns: `Ok(0)` ONLY when PAM accepted, `Ok(1)` on wrong password, `Ok(-1)` on cancel, `Err(())` on UI drop.
    fn attempt(&mut self, proto_path: &str, stdin_fd: RawFd) -> Result<i32, ()> {
        let mut to_child = [-1i32; 2];
        let mut from_child = [-1i32; 2];
        if unsafe { libc::pipe2(to_child.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return Err(());
        }
        if unsafe { libc::pipe2(from_child.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            unsafe {
                libc::close(to_child[0]);
                libc::close(to_child[1]);
            }
            return Err(());
        }
        let c_proto = CString::new(proto_path.as_bytes()).map_err(|_| ())?;
        let c_arg0 = CString::new("authproto_pam").unwrap();
        let pid = unsafe { libc::fork() };
        if pid < 0 {
            unsafe {
                libc::close(to_child[0]);
                libc::close(to_child[1]);
                libc::close(from_child[0]);
                libc::close(from_child[1]);
            }
            return Err(());
        }
        if pid == 0 {
            unsafe {
                libc::dup2(to_child[0], 0);
                libc::dup2(from_child[1], 1);
                let argv = [c_arg0.as_ptr(), std::ptr::null()];
                libc::execv(c_proto.as_ptr(), argv.as_ptr());
                libc::_exit(1);
            }
        }
        unsafe {
            libc::close(to_child[0]);
            libc::close(from_child[1]);
        }
        let mut out_f = unsafe { fs::File::from_raw_fd(to_child[1]) };
        let mut in_f = unsafe { fs::File::from_raw_fd(from_child[0]) };

        let mut cancelled = false;
        let mut submitted = false;

        loop {
            let Ok(Some((kind, msg))) = read_authproto_packet(&mut in_f, 511) else {
                break;
            };
            match kind {
                b'i' => self.say(&format!("info {msg}"))?,
                b'e' => self.say(&format!("error {msg}"))?,
                b'U' => {
                    let _ = write_authproto_packet(&mut out_f, b'x', b"");
                }
                b'P' => {
                    if submitted {
                        self.say("wrong")?;
                        if self.wait_input(true, stdin_fd)? == InputAction::Cancel {
                            cancelled = true;
                            let _ = write_authproto_packet(&mut out_f, b'x', b"");
                            continue;
                        }
                        self.say("again")?;
                    }
                    self.say("prompt")?;
                    self.shown_dots = self.pw.char_count();
                    let a = self.wait_input(false, stdin_fd)?;
                    if a == InputAction::Submit {
                        self.say("busy")?;
                        submitted = true;
                        let bad = write_authproto_packet(&mut out_f, b'p', self.pw.as_bytes()).is_err();
                        self.pw.wipe();
                        if bad {
                            break;
                        }
                    } else {
                        cancelled = true;
                        self.pw.wipe();
                        let _ = write_authproto_packet(&mut out_f, b'x', b"");
                    }
                }
                _ => break,
            }
        }
        drop(out_f);
        drop(in_f);

        let mut st: libc::c_int = -1;
        let mut wr;
        loop {
            wr = unsafe { libc::waitpid(pid, &mut st, 0) };
            if wr < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if cancelled {
            return Ok(-1);
        }
        if wr == pid && libc::WIFEXITED(st) && libc::WEXITSTATUS(st) == 0 {
            Ok(0)
        } else {
            Ok(1)
        }
    }
}

/// Entry point for `nfua-lockscreen-rs --auth`.
pub fn run_auth_module() -> i32 {
    unsafe {
        libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
    let mut pw = match LockedPasswordBuf::new() {
        Ok(b) => b,
        Err(_) => return 1,
    };
    let idle_ms = env::var("NFUA_LOCK_IDLE")
        .ok()
        .and_then(|v| v.parse::<i32>().ok())
        .filter(|&v| v > 0)
        .map(|v| v.saturating_mul(1000))
        .unwrap_or(60_000);
    let grace_ms = env::var("NFUA_LOCK_UI_GRACE")
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
        .map(|v| v.clamp(0, 60_000) as u64)
        .unwrap_or(10_000);

    let sock_str = match env::var("NFUA_LOCK_UI_SOCK") {
        Ok(s) if !s.is_empty() && s.len() < 108 => s,
        _ => exec_fallback(&mut pw),
    };
    let sock_path = Path::new(&sock_str);
    let start = Instant::now();
    let short_wait = Duration::from_millis(300);
    let grace_wait = Duration::from_millis(grace_ms);
    let ui = loop {
        if let Ok(stream) = UnixStream::connect(sock_path) {
            if verify_peer_uid(&stream) {
                break stream;
            }
        }
        let elapsed = start.elapsed();
        if elapsed > short_wait && (elapsed > grace_wait || !ui_starting(sock_path)) {
            exec_fallback(&mut pw);
        }
        std::thread::sleep(Duration::from_millis(20));
    };

    let proto = env::var("XSECURELOCK_AUTHPROTO")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEF_AUTHPROTO.to_string());

    let mut sess = AuthSession {
        ui,
        ui_buf: Vec::with_capacity(256),
        pw,
        shown_dots: 0,
        idle_ms,
        fresh: true,
    };

    if sess.say(&format!("hello {}", std::process::id())).is_err() {
        return 1;
    }

    loop {
        match sess.attempt(&proto, 0) {
            Ok(0) => {
                let _ = sess.say("unlocked");
                return 0; // The ONLY path exiting 0: authproto_pam said yes!
            }
            Ok(r) if r < 0 => {
                let _ = sess.say("cancel");
                return 1;
            }
            Ok(_) => {
                if sess.say("wrong").is_err() {
                    return 1;
                }
                match sess.wait_input(true, 0) {
                    Ok(InputAction::Cancel) | Err(()) => {
                        let _ = sess.say("cancel");
                        return 1;
                    }
                    Ok(_) => {
                        if sess.say("again").is_err() {
                            return 1;
                        }
                    }
                }
            }
            Err(()) => return 1,
        }
    }
}
