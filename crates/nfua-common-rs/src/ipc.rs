//! Single-instance `flock` + Unix domain socket line server & client
//! mirroring `nfua_common.instance`.
//!
//! Wire protocol: UTF-8 one line in (`\n`-terminated), one line out.
//! Every `LineServer` automatically answers `PING` with `PONG` unless the custom
//! handler overrides it. Socket paths longer than Linux's 107-byte `sun_path`
//! limit are reached transparently via `/proc/self/fd/<dirfd>/<name>`.

use crate::paths;
use std::env;
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Maximum accepted command line size in bytes.
pub const MAX_LINE: usize = 65_536;
/// Default ping verb answered by every server.
pub const PING: &str = "PING";
/// Default pong reply.
pub const PONG: &str = "PONG";
/// Linux `sockaddr_un.sun_path` usable byte limit (excluding NUL).
const SUN_PATH_MAX: usize = 107;
/// Default retry duration when another process briefly holds `flock` without OFD mark.
const LOCK_WAIT: Duration = Duration::from_millis(60);

const F_OFD_GETLK: libc::c_int = 36;
const F_OFD_SETLK: libc::c_int = 37;

/// Extract numeric display ID from `DISPLAY` (e.g., `":120.0"` -> `"120"`).
pub fn display_id(display: Option<&str>) -> String {
    let raw = match display {
        Some(s) => s.to_string(),
        None => env::var("DISPLAY").unwrap_or_default(),
    };
    let after_colon = raw.rsplit_once(':').map(|(_, r)| r).unwrap_or("");
    let num = after_colon.split('.').next().unwrap_or("");
    if !num.is_empty() && num.chars().all(|c| c.is_ascii_digit()) {
        num.to_string()
    } else {
        "none".to_string()
    }
}

/// Socket path for `app`: `$<APP>_SERVER` when set, else `$XDG_RUNTIME_DIR/<app>-<uid>[.<disp>].sock`.
pub fn socket_path(app: &str, per_display: bool) -> PathBuf {
    if let Ok(over) = env::var(paths::env_name(app, "SERVER")) {
        if !over.is_empty() {
            let p = PathBuf::from(&over);
            if p.is_absolute() {
                return p;
            }
            return paths::runtime_dir().join(format!("{over}.sock"));
        }
    }
    let uid = paths::real_uid();
    let name = if per_display {
        format!("{app}-{uid}-{}.sock", display_id(None))
    } else {
        format!("{app}-{uid}.sock")
    };
    paths::runtime_dir().join(name)
}

/// Lifetime lock file path for `app`. Follows `$<APP>_SERVER` when overridden.
pub fn lock_path(app: &str) -> PathBuf {
    if let Ok(over) = env::var(paths::env_name(app, "SERVER")) {
        if !over.is_empty() {
            let sp = socket_path(app, false);
            let s = sp.to_string_lossy();
            let stem = s.strip_suffix(".sock").unwrap_or(&s);
            return PathBuf::from(format!("{stem}.lock"));
        }
    }
    paths::runtime_dir().join(format!("{app}-{}.lock", paths::real_uid()))
}

fn ofd_flock_struct(l_type: libc::c_short) -> libc::flock {
    libc::flock {
        l_type,
        l_whence: libc::SEEK_SET as libc::c_short,
        l_start: 0,
        l_len: 1,
        l_pid: 0,
    }
}

fn set_ofd_mark(fd: RawFd) -> bool {
    let fl = ofd_flock_struct(libc::F_WRLCK as libc::c_short);
    // SAFETY: `fd` is open and `fl` is initialized for `F_OFD_SETLK`.
    unsafe { libc::fcntl(fd, F_OFD_SETLK, &fl) == 0 }
}

fn has_ofd_mark(fd: RawFd) -> bool {
    let mut fl = ofd_flock_struct(libc::F_WRLCK as libc::c_short);
    // SAFETY: `fd` is open and `fl` is valid mutable storage for `F_OFD_GETLK`.
    if unsafe { libc::fcntl(fd, F_OFD_GETLK, &mut fl) } != 0 {
        return false;
    }
    fl.l_type != libc::F_UNLCK as libc::c_short
}

fn read_held_pid(fd: RawFd) -> u32 {
    let mut buf = [0u8; 32];
    // SAFETY: `fd` is open and `buf` is valid writable memory.
    let n = unsafe { libc::pread(fd, buf.as_mut_ptr().cast(), buf.len(), 0) };
    if n <= 0 {
        return 0;
    }
    let text = String::from_utf8_lossy(&buf[..n as usize]);
    text.split_whitespace()
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0)
}

/// Lifetime single-instance lock held until dropped.
#[derive(Debug)]
pub struct InstanceLock {
    _file: File,
    pub path: PathBuf,
}

impl InstanceLock {
    /// Acquire the lifetime lock for `app`. Returns `Ok(None)` if another instance holds it.
    pub fn acquire_app(app: &str) -> io::Result<Option<Self>> {
        Self::acquire_at(&lock_path(app), LOCK_WAIT)
    }

    /// Acquire the lifetime lock at `path`. Returns `Ok(None)` if already held.
    pub fn acquire_at(path: &Path, wait: Duration) -> io::Result<Option<Self>> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path)?;
        let fd = file.as_raw_fd();

        let mut deadline: Option<Instant> = None;
        let mut pause = Duration::from_millis(1);
        loop {
            // SAFETY: `fd` is a valid open file descriptor.
            let rc = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) };
            if rc == 0 {
                break;
            }
            let now = Instant::now();
            let end = *deadline.get_or_insert_with(|| now + wait);
            if has_ofd_mark(fd) || now >= end {
                return Ok(None);
            }
            std::thread::sleep(pause.min(end.saturating_duration_since(now)));
            pause = (pause * 2).min(Duration::from_millis(16));
        }

        let _ = set_ofd_mark(fd);
        let pid_str = format!("{}\n", std::process::id());
        // SAFETY: `fd` is exclusively locked and open read/write.
        unsafe {
            libc::ftruncate(fd, 0);
            libc::pwrite(fd, pid_str.as_ptr().cast(), pid_str.len(), 0);
        }

        Ok(Some(Self {
            _file: file,
            path: path.to_path_buf(),
        }))
    }
}

/// Non-intrusive probe returning the PID holding `app`'s lock, or `None` if unlocked.
pub fn lock_pid(app: &str) -> Option<u32> {
    lock_pid_at(&lock_path(app))
}

/// Non-intrusive probe returning the PID holding the lock file at `path`, or `None`.
pub fn lock_pid_at(path: &Path) -> Option<u32> {
    let file = OpenOptions::new().read(true).write(true).open(path).ok()?;
    let fd = file.as_raw_fd();
    if has_ofd_mark(fd) {
        return Some(read_held_pid(fd));
    }
    // SAFETY: `fd` is open. Shared non-blocking lock never blocks another probe.
    let rc = unsafe { libc::flock(fd, libc::LOCK_SH | libc::LOCK_NB) };
    if rc != 0 {
        return Some(read_held_pid(fd));
    }
    // SAFETY: We just acquired LOCK_SH.
    unsafe {
        libc::flock(fd, libc::LOCK_UN);
    }
    None
}

/// Helper for reaching Unix socket paths longer than 107 bytes via `/proc/self/fd/<dirfd>/<name>`.
struct ReachPath {
    path: PathBuf,
    _dir_fd: Option<OwnedFd>,
}

impl ReachPath {
    fn open(path: &Path) -> io::Result<Self> {
        if path.as_os_str().as_bytes().len() <= SUN_PATH_MAX {
            return Ok(Self {
                path: path.to_path_buf(),
                _dir_fd: None,
            });
        }
        let folder = path.parent().unwrap_or_else(|| Path::new("."));
        let name = path
            .file_name()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "socket path has no file name"))?;
        let c_folder = CString::new(folder.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in folder path"))?;
        // SAFETY: `c_folder` is a valid NUL-terminated path.
        let raw_fd = unsafe {
            libc::open(
                c_folder.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if raw_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw_fd` is a newly opened valid fd.
        let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        let short = PathBuf::from(format!("/proc/self/fd/{raw_fd}")).join(name);
        if short.as_os_str().as_bytes().len() > SUN_PATH_MAX {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "socket file name exceeds sun_path limit",
            ));
        }
        Ok(Self {
            path: short,
            _dir_fd: Some(owned),
        })
    }

    fn as_path(&self) -> &Path {
        &self.path
    }
}

/// Outcome of a single request to a running Unix socket server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AskResult {
    /// Server replied with a line (trailing `\n` stripped).
    Reply(String),
    /// No server is listening on the socket.
    NoServer,
    /// Server accepted the connection but closed or timed out before replying.
    NoReply,
}

/// Send one line to `path` and read one reply line back.
pub fn ask(path: &Path, message: &str, timeout: Duration) -> AskResult {
    let Ok(reach) = ReachPath::open(path) else {
        return AskResult::NoServer;
    };
    let Ok(mut stream) = UnixStream::connect(reach.as_path()) else {
        return AskResult::NoServer;
    };
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));

    let line = format!("{}\n", message.trim_end_matches('\n'));
    if stream.write_all(line.as_bytes()).is_err() {
        return AskResult::NoReply;
    }

    let mut buf = Vec::with_capacity(256);
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                    buf.truncate(pos);
                    return AskResult::Reply(String::from_utf8_lossy(&buf).into_owned());
                }
                if buf.len() > MAX_LINE * 4 {
                    break;
                }
            }
            Err(_) => return AskResult::NoReply,
        }
    }

    if buf.is_empty() {
        AskResult::NoReply
    } else {
        AskResult::Reply(String::from_utf8_lossy(&buf).into_owned())
    }
}

/// Retry sending `message` to an instance that holds the lock while starting up.
/// Never sends `message` twice once accepted (switches to `PING`).
pub fn hand_over(path: &Path, message: &str, wait: Duration, timeout: Duration) -> Option<String> {
    let end = Instant::now() + wait;
    let mut sent = false;
    loop {
        let query = if sent { PING } else { message };
        match ask(path, query, timeout) {
            AskResult::Reply(r) if !r.is_empty() => return Some(r),
            AskResult::NoReply => sent = true,
            AskResult::NoServer if sent => return None,
            _ => {}
        }
        if Instant::now() >= end {
            return None;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Query peer PID via `SO_PEERCRED` on a connected Unix stream.
pub fn peer_pid(stream: &UnixStream) -> u32 {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `stream` is a valid AF_UNIX socket fd, `cred` and `len` match `SO_PEERCRED`.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    if rc == 0 && cred.pid > 0 {
        cred.pid as u32
    } else {
        0
    }
}

struct ClientConn {
    stream: UnixStream,
    buf: Vec<u8>,
    started: Instant,
    pid: u32,
}

/// Non-blocking Unix domain socket line server designed to integrate cleanly into
/// a single-threaded `poll(2)` event loop (zero background threads, zero idle wakeups).
pub struct LineServer {
    listener: UnixListener,
    path: PathBuf,
    clients: Vec<ClientConn>,
}

impl LineServer {
    /// Bind and listen on `path` with `0600` permissions.
    ///
    /// Probes an existing socket file first: if another server accepts connections,
    /// returns `Ok(None)`; if stale, removes it and binds cleanly.
    pub fn bind(path: &Path) -> io::Result<Option<Self>> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        if fs::symlink_metadata(path).is_ok() {
            if let Ok(reach) = ReachPath::open(path) {
                if UnixStream::connect(reach.as_path()).is_ok() {
                    return Ok(None);
                }
            }
            let _ = fs::remove_file(path);
        }

        let reach = ReachPath::open(path)?;
        let listener = UnixListener::bind(reach.as_path())?;
        let _ = fs::set_permissions(reach.as_path(), fs::Permissions::from_mode(0o600));
        listener.set_nonblocking(true)?;
        Ok(Some(Self {
            listener,
            path: path.to_path_buf(),
            clients: Vec::new(),
        }))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn listener_fd(&self) -> RawFd {
        self.listener.as_raw_fd()
    }

    /// Return all active client fds so the caller can include them in `poll(2)`.
    pub fn client_fds(&self) -> Vec<RawFd> {
        self.clients.iter().map(|c| c.stream.as_raw_fd()).collect()
    }

    /// Accept any queued connections and process ready client lines.
    ///
    /// `handler(line, peer_pid)` returns `Option<String>`:
    /// - `Some(reply)` -> send `<reply>\n`
    /// - `None` -> if `line == "PING"`, replies `"PONG\n"`; otherwise `"ERR unknown\n"`.
    /// Returns `true` if any command was handled.
    pub fn poll_once<F>(&mut self, mut handler: F) -> bool
    where
        F: FnMut(&str, u32) -> Option<String>,
    {
        let mut handled_any = false;

        // 1. Accept all pending incoming connections.
        loop {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    let _ = stream.set_nonblocking(true);
                    let pid = peer_pid(&stream);
                    self.clients.push(ClientConn {
                        stream,
                        buf: Vec::with_capacity(256),
                        started: Instant::now(),
                        pid,
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }

        // 2. Service readable clients; drop finished, oversized, or idle clients.
        let now = Instant::now();
        let mut i = 0;
        while i < self.clients.len() {
            let mut drop_client = false;
            let mut line_ready: Option<String> = None;

            {
                let c = &mut self.clients[i];
                let mut tmp = [0u8; 4096];
                loop {
                    match c.stream.read(&mut tmp) {
                        Ok(0) => {
                            if !c.buf.is_empty() {
                                line_ready =
                                    Some(String::from_utf8_lossy(&c.buf).trim_end_matches('\r').to_string());
                            }
                            drop_client = true;
                            break;
                        }
                        Ok(n) => {
                            c.buf.extend_from_slice(&tmp[..n]);
                            if let Some(pos) = c.buf.iter().position(|&b| b == b'\n') {
                                let raw = &c.buf[..pos];
                                line_ready = Some(
                                    String::from_utf8_lossy(raw)
                                        .trim_end_matches('\r')
                                        .to_string(),
                                );
                                drop_client = true;
                                break;
                            }
                            if c.buf.len() > MAX_LINE {
                                let _ = c.stream.write_all(b"ERR line too long\n");
                                drop_client = true;
                                break;
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(_) => {
                            drop_client = true;
                            break;
                        }
                    }
                }
                if !drop_client && now.duration_since(c.started) > Duration::from_secs(5) {
                    drop_client = true;
                }
            }

            if let Some(line) = line_ready {
                handled_any = true;
                let pid = self.clients[i].pid;
                let reply = match handler(&line, pid) {
                    Some(r) => r,
                    None if line == PING => PONG.to_string(),
                    None => "ERR unknown command".to_string(),
                };
                let wire = format!("{}\n", reply.trim_end_matches('\n'));
                let _ = self.clients[i].stream.write_all(wire.as_bytes());
                let _ = self.clients[i].stream.flush();
            }

            if drop_client {
                self.clients.swap_remove(i);
            } else {
                i += 1;
            }
        }

        handled_any
    }
}

impl Drop for LineServer {
    fn drop(&mut self) {
        self.clients.clear();
        let _ = fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(name: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!(
            "nfua-rust-lab-ipc-{}-{}-{}",
            name,
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_instance_lock_and_lock_pid() {
        let dir = temp_dir("lock");
        let lp = dir.join("app.lock");

        assert_eq!(lock_pid_at(&lp), None);
        let guard = InstanceLock::acquire_at(&lp, Duration::from_millis(20))
            .unwrap()
            .expect("first lock succeeds");
        assert_eq!(lock_pid_at(&lp), Some(std::process::id()));

        // Second acquisition while held returns None immediately (OFD mark set).
        let second = InstanceLock::acquire_at(&lp, Duration::from_millis(20)).unwrap();
        assert!(second.is_none());

        drop(guard);
        assert_eq!(lock_pid_at(&lp), None);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_line_server_ping_custom_and_long_path() {
        // Create a deep directory path > 115 bytes to verify ReachPath works.
        let base = temp_dir("sock");
        let deep = base
            .join("aaaaaaaaaaaaaaaaaaaaaaaaaaaa")
            .join("bbbbbbbbbbbbbbbbbbbbbbbbbbbb")
            .join("cccccccccccccccccccccccccccc");
        fs::create_dir_all(&deep).unwrap();
        let sock = deep.join("srv.sock");
        assert!(sock.as_os_str().as_bytes().len() > SUN_PATH_MAX);

        let mut server = LineServer::bind(&sock).unwrap().expect("bound");

        let sock_clone = sock.clone();
        let client = std::thread::spawn(move || {
            let r1 = ask(&sock_clone, PING, Duration::from_secs(2));
            let r2 = ask(&sock_clone, "ECHO hello", Duration::from_secs(2));
            (r1, r2)
        });

        let start = Instant::now();
        let mut count = 0;
        while count < 2 && start.elapsed() < Duration::from_secs(2) {
            if server.poll_once(|line, pid| {
                assert_eq!(pid, std::process::id());
                line.strip_prefix("ECHO ").map(|rest| format!("OK {rest}"))
            }) {
                count += 1;
            }
            std::thread::sleep(Duration::from_millis(2));
        }

        let (r1, r2) = client.join().unwrap();
        assert_eq!(r1, AskResult::Reply(PONG.to_string()));
        assert_eq!(r2, AskResult::Reply("OK hello".to_string()));

        drop(server);
        assert!(!sock.exists());
        let _ = fs::remove_dir_all(&base);
    }
}
