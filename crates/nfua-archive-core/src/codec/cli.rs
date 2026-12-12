//! Fallback through the command-line tools (`zstd`, `xz`, `bzip2`) when a library is missing.
//! Both pipes are driven from the caller's thread with `poll`, so the source and destination
//! do not need to outlive the call or move to another thread.

use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::path::Path;
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Stdio};

use super::stream::{damaged, BUF};
use super::FinishWrite;

/// Bytes of the tool's error output kept for the error message.
const ERR_KEEP: usize = 2048;

/// The program is on `PATH` and executable.
pub(super) fn have(prog: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let Some(path) = std::env::var_os("PATH") else { return false };
    std::env::split_paths(&path).any(|dir| {
        let p = dir.join(prog);
        Path::new(&p).metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    })
}

fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    // SAFETY: `fd` is an open pipe end owned by this process; F_GETFL / F_SETFL only change
    // its status flags.
    unsafe {
        let fl = libc::fcntl(fd, libc::F_GETFL);
        if fl < 0 || libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn would_block(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted)
}

struct Proc {
    prog: &'static str,
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: Option<ChildStdout>,
    stderr: Option<ChildStderr>,
    errtext: Vec<u8>,
    reaped: bool,
}

impl Proc {
    fn spawn(prog: &'static str, args: &[String]) -> io::Result<Self> {
        let mut child = Command::new(prog)
            .args(args)
            .env("LC_ALL", "C")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| {
                if e.kind() == io::ErrorKind::NotFound {
                    io::Error::new(io::ErrorKind::Unsupported, format!("{prog} is not installed"))
                } else {
                    e
                }
            })?;
        let (stdin, stdout, stderr) = (child.stdin.take(), child.stdout.take(), child.stderr.take());
        let mut p = Self { prog, child, stdin, stdout, stderr, errtext: Vec::new(), reaped: false };
        for fd in [
            p.stdin.as_ref().map(|s| s.as_raw_fd()),
            p.stdout.as_ref().map(|s| s.as_raw_fd()),
            p.stderr.as_ref().map(|s| s.as_raw_fd()),
        ]
        .into_iter()
        .flatten()
        {
            set_nonblocking(fd)?;
        }
        if p.stdin.is_none() || p.stdout.is_none() {
            p.stop();
            return Err(io::Error::other(format!("{prog}: no pipes")));
        }
        Ok(p)
    }

    /// Wait until the tool's stdin takes data (when `write` is set) or its stdout has data.
    /// Error output is collected on the way. Returns (stdin ready, stdout ready).
    fn wait(&mut self, write: bool) -> io::Result<(bool, bool)> {
        let mut fds: Vec<libc::pollfd> = Vec::with_capacity(3);
        let mut slot = [usize::MAX; 3];
        if let Some(s) = &self.stdout {
            slot[0] = fds.len();
            fds.push(libc::pollfd { fd: s.as_raw_fd(), events: libc::POLLIN, revents: 0 });
        }
        if let (true, Some(s)) = (write, &self.stdin) {
            slot[1] = fds.len();
            fds.push(libc::pollfd { fd: s.as_raw_fd(), events: libc::POLLOUT, revents: 0 });
        }
        if let Some(s) = &self.stderr {
            slot[2] = fds.len();
            fds.push(libc::pollfd { fd: s.as_raw_fd(), events: libc::POLLIN, revents: 0 });
        }
        if fds.is_empty() {
            return Ok((false, false));
        }
        loop {
            // SAFETY: `fds` is a valid array of `fds.len()` pollfd entries for open descriptors.
            let r = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
            if r >= 0 {
                break;
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
        let hit = |i: usize, ev: libc::c_short| i != usize::MAX && fds[i].revents & ev != 0;
        let any = libc::POLLHUP | libc::POLLERR | libc::POLLNVAL;
        if hit(slot[2], libc::POLLIN | any) {
            self.read_stderr();
        }
        Ok((hit(slot[1], libc::POLLOUT | any), hit(slot[0], libc::POLLIN | any)))
    }

    fn read_stderr(&mut self) {
        let Some(s) = &mut self.stderr else { return };
        let mut tmp = [0u8; 4096];
        match s.read(&mut tmp) {
            Ok(0) => self.stderr = None,
            Ok(n) => {
                let keep = ERR_KEEP.saturating_sub(self.errtext.len()).min(n);
                self.errtext.extend_from_slice(&tmp[..keep]);
            }
            Err(e) if would_block(&e) => {}
            Err(_) => self.stderr = None,
        }
    }

    /// Close stdin, collect the rest of the error output and the exit status.
    fn reap(&mut self) -> io::Result<()> {
        self.stdin = None;
        self.stdout = None;
        while self.stderr.is_some() {
            self.wait(false)?;
        }
        let status = self.child.wait()?;
        self.reaped = true;
        if status.success() {
            return Ok(());
        }
        let text = String::from_utf8_lossy(&self.errtext);
        let first = text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
        Err(damaged(format!("{} failed ({status}) {first}", self.prog).trim_end().to_string()))
    }

    /// Stop a tool that is still running and reap it.
    fn stop(&mut self) {
        if !self.reaped {
            self.stdin = None;
            self.stdout = None;
            self.stderr = None;
            let _ = self.child.kill();
            let _ = self.child.wait();
            self.reaped = true;
        }
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Decompress by piping through `prog args`.
pub(super) struct CliReader<'a> {
    inner: Box<dyn Read + Send + 'a>,
    p: Proc,
    buf: Box<[u8]>,
    pos: usize,
    len: usize,
    done: bool,
    failed: Option<String>,
}

pub(super) fn decoder<'a>(
    prog: &'static str,
    args: &[String],
    inner: Box<dyn Read + Send + 'a>,
) -> io::Result<CliReader<'a>> {
    Ok(CliReader {
        inner,
        p: Proc::spawn(prog, args)?,
        buf: vec![0; BUF].into_boxed_slice(),
        pos: 0,
        len: 0,
        done: false,
        failed: None,
    })
}

impl CliReader<'_> {
    fn pump(&mut self, out: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.p.stdin.is_some() && self.pos == self.len {
                let n = self.inner.read(&mut self.buf)?;
                self.pos = 0;
                self.len = n;
                if n == 0 {
                    self.p.stdin = None;
                }
            }
            if self.p.stdout.is_none() {
                self.done = true;
                self.p.reap()?;
                return Ok(0);
            }
            let feeding = self.p.stdin.is_some() && self.pos < self.len;
            let (can_write, can_read) = self.p.wait(feeding)?;
            if can_read {
                if let Some(o) = &mut self.p.stdout {
                    match o.read(out) {
                        Ok(0) => self.p.stdout = None,
                        Ok(n) => return Ok(n),
                        Err(e) if would_block(&e) => {}
                        Err(e) => return Err(e),
                    }
                }
            }
            if can_write && feeding {
                if let Some(i) = &mut self.p.stdin {
                    match i.write(&self.buf[self.pos..self.len]) {
                        Ok(n) => self.pos += n,
                        Err(e) if would_block(&e) => {}
                        // The tool stopped reading; its exit status tells why.
                        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => self.p.stdin = None,
                        Err(e) => return Err(e),
                    }
                }
            }
        }
    }
}

impl Read for CliReader<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if let Some(m) = &self.failed {
            return Err(damaged(m.clone()));
        }
        if out.is_empty() || self.done {
            return Ok(0);
        }
        self.pump(out).inspect_err(|e| {
            if e.kind() == io::ErrorKind::InvalidData {
                self.failed = Some(e.to_string());
            }
        })
    }
}

/// Compress by piping through `prog args`.
pub(super) struct CliWriter<'a> {
    inner: Box<dyn Write + Send + 'a>,
    p: Proc,
    buf: Box<[u8]>,
}

pub(super) fn encoder<'a>(
    prog: &'static str,
    args: &[String],
    inner: Box<dyn Write + Send + 'a>,
) -> io::Result<CliWriter<'a>> {
    Ok(CliWriter { inner, p: Proc::spawn(prog, args)?, buf: vec![0; BUF].into_boxed_slice() })
}

impl CliWriter<'_> {
    /// Move what the tool has written to the destination.
    fn drain(&mut self) -> io::Result<()> {
        let Some(o) = &mut self.p.stdout else { return Ok(()) };
        match o.read(&mut self.buf) {
            Ok(0) => self.p.stdout = None,
            Ok(n) => self.inner.write_all(&self.buf[..n])?,
            Err(e) if would_block(&e) => {}
            Err(e) => return Err(e),
        }
        Ok(())
    }
}

impl Write for CliWriter<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.is_empty() {
            return Ok(0);
        }
        loop {
            if self.p.stdin.is_none() {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, format!("{} stopped", self.p.prog)));
            }
            let (can_write, can_read) = self.p.wait(true)?;
            if can_read {
                self.drain()?;
            }
            if can_write {
                if let Some(i) = &mut self.p.stdin {
                    match i.write(data) {
                        Ok(n) if n > 0 => return Ok(n),
                        Ok(_) => {}
                        Err(e) if would_block(&e) => {}
                        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => self.p.stdin = None,
                        Err(e) => return Err(e),
                    }
                }
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl FinishWrite for CliWriter<'_> {
    fn finish(mut self: Box<Self>) -> io::Result<()> {
        self.p.stdin = None;
        while self.p.stdout.is_some() {
            let (_, can_read) = self.p.wait(false)?;
            if can_read {
                self.drain()?;
            }
        }
        self.p.reap()?;
        self.inner.flush()
    }
}
