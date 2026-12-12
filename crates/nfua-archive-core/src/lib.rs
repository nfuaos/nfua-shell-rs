//! Archive formats, codecs and a race-free extraction sink, shared by Explorer, the NFUA Archive
//! viewer and the sandboxed `nfua-arcworker`.
//!
//! - [`detect`]: the real format from magic bytes (the extension is only a hint).
//! - [`path_guard`]: member names that may be written (no `..`, no absolute paths, no NULs).
//! - [`sink`]: every file is created through one handle on the destination, symlinks refused,
//!   written to a temporary name and moved in place without replacing anything silently.
//! - [`budget`]: zip-bomb preflight with a confirmable warning instead of a hard refusal.
//! - [`codec`]: gzip in-process, zstd / xz / bzip2 through the system libraries (loaded at run
//!   time) with their multithreaded modes.
//! - [`zip`], [`tar`], [`single`], [`sevenz`]: readers and writers.
//! - [`job`]: compress / extract / test jobs with progress, pause and cancel.
//! - [`place`]: CPU placement that keeps archive work off the cores of a running game.
//! - [`sandbox`]: Landlock confinement for the worker process.
//! - [`client`]: starting, following, pausing and cancelling the worker from a UI process.

pub mod budget;
pub mod client;
pub mod codec;
pub mod detect;
pub mod job;
pub mod path_guard;
pub mod place;
pub mod sandbox;
pub mod sevenz;
pub mod single;
pub mod sink;
pub mod tar;
pub mod zip;

use std::fmt;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

/// Everything that can go wrong in an archive job.
#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    /// The archive is damaged (bad CRC, truncated stream, broken structure).
    Damaged(String),
    /// A format, method or option this build cannot handle.
    Unsupported(String),
    /// Missing or wrong password (nothing was written).
    WrongPassword,
    /// The user cancelled.
    Cancelled,
    /// Refused for safety or by a limit; the text says why.
    Refused(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "{e}"),
            Self::Damaged(m) => write!(f, "the archive is damaged: {m}"),
            Self::Unsupported(m) => write!(f, "not supported: {m}"),
            Self::WrongPassword => write!(f, "the password is wrong"),
            Self::Cancelled => write!(f, "cancelled"),
            Self::Refused(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        if is_cancel(&e) {
            Self::Cancelled
        } else {
            Self::Io(e)
        }
    }
}

/// The I/O error a cancelled job's readers return. Never `ErrorKind::Interrupted`: `io::copy`
/// and friends retry those forever.
#[derive(Debug)]
pub struct CancelledIo;

impl fmt::Display for CancelledIo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("cancelled")
    }
}

impl std::error::Error for CancelledIo {}

/// A [`CancelledIo`] error.
pub fn cancelled_io() -> io::Error {
    io::Error::other(CancelledIo)
}

/// The error came from a cancelled job.
pub fn is_cancel(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|i| i.is::<CancelledIo>())
}

pub type Result<T> = std::result::Result<T, Error>;

/// Archive formats this crate reads or writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ArchiveFormat {
    Zip,
    Tar,
    TarGz,
    TarZst,
    TarXz,
    TarBz2,
    SevenZ,
    Rar,
    /// A single compressed file (`notes.txt.gz` holds `notes.txt`).
    Gz,
    Zst,
    Xz,
    Bz2,
}

impl ArchiveFormat {
    /// File name extension (without the dot) for new archives.
    pub fn extension(self) -> &'static str {
        match self {
            Self::Zip => "zip",
            Self::Tar => "tar",
            Self::TarGz => "tar.gz",
            Self::TarZst => "tar.zst",
            Self::TarXz => "tar.xz",
            Self::TarBz2 => "tar.bz2",
            Self::SevenZ => "7z",
            Self::Rar => "rar",
            Self::Gz => "gz",
            Self::Zst => "zst",
            Self::Xz => "xz",
            Self::Bz2 => "bz2",
        }
    }

    /// Format for a job description key (`"tar.zst"`, `"zip"`, ...).
    pub fn from_key(k: &str) -> Option<Self> {
        Some(match k.trim_start_matches('.').to_ascii_lowercase().as_str() {
            "zip" => Self::Zip,
            "tar" => Self::Tar,
            "tar.gz" | "tgz" => Self::TarGz,
            "tar.zst" | "tzst" => Self::TarZst,
            "tar.xz" | "txz" => Self::TarXz,
            "tar.bz2" | "tbz2" | "tbz" => Self::TarBz2,
            "7z" => Self::SevenZ,
            "rar" => Self::Rar,
            "gz" => Self::Gz,
            "zst" => Self::Zst,
            "xz" => Self::Xz,
            "bz2" => Self::Bz2,
            _ => return None,
        })
    }

    /// The compression around a tar or single file.
    pub fn codec(self) -> Option<codec::Codec> {
        match self {
            Self::TarGz | Self::Gz => Some(codec::Codec::Gzip),
            Self::TarZst | Self::Zst => Some(codec::Codec::Zstd),
            Self::TarXz | Self::Xz => Some(codec::Codec::Xz),
            Self::TarBz2 | Self::Bz2 => Some(codec::Codec::Bz2),
            _ => None,
        }
    }

    pub fn is_tar(self) -> bool {
        matches!(self, Self::Tar | Self::TarGz | Self::TarZst | Self::TarXz | Self::TarBz2)
    }

    pub fn is_single(self) -> bool {
        matches!(self, Self::Gz | Self::Zst | Self::Xz | Self::Bz2)
    }

    /// This crate (or 7-Zip for 7z) can create it.
    pub fn can_write(self) -> bool {
        !matches!(self, Self::Rar)
    }

    /// Takes a password: AES-256 for ZIP, 7-Zip's AES for 7z.
    pub fn can_encrypt(self) -> bool {
        matches!(self, Self::Zip | Self::SevenZ)
    }
}

/// Compression level as the Compress dialog offers it, mapped per codec.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Level {
    Store,
    Fastest,
    Fast,
    #[default]
    Normal,
    Maximum,
    Ultra,
}

impl Level {
    pub fn from_key(k: &str) -> Option<Self> {
        Some(match k {
            "store" => Self::Store,
            "fastest" => Self::Fastest,
            "fast" => Self::Fast,
            "normal" => Self::Normal,
            "maximum" => Self::Maximum,
            "ultra" => Self::Ultra,
            _ => return None,
        })
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::Store => "store",
            Self::Fastest => "fastest",
            Self::Fast => "fast",
            Self::Normal => "normal",
            Self::Maximum => "maximum",
            Self::Ultra => "ultra",
        }
    }

    fn index(self) -> usize {
        self as usize
    }

    /// Deflate (zip, gzip) level 0–9.
    pub fn deflate(self) -> u32 {
        [0, 1, 3, 6, 9, 9][self.index()]
    }

    /// zstd level (the Ultra step uses 22 with long-distance matching).
    pub fn zstd(self) -> i32 {
        [1, 1, 3, 6, 19, 22][self.index()]
    }

    /// xz preset 0–9; Ultra adds the extreme flag.
    pub fn xz(self) -> (u32, bool) {
        [(0, false), (1, false), (3, false), (6, false), (9, false), (9, true)][self.index()]
    }

    /// bzip2 block size 1–9 (x 100 kB).
    pub fn bz2(self) -> u32 {
        [1, 1, 3, 6, 9, 9][self.index()]
    }

    /// 7-Zip `-mx` 0–9.
    pub fn sevenz(self) -> u32 {
        [0, 1, 3, 5, 7, 9][self.index()]
    }
}

/// Shared state of a running job: cancel / pause from the UI, progress to the UI.
#[derive(Debug, Default)]
pub struct JobControl {
    cancel: AtomicBool,
    pause: AtomicBool,
    /// Bytes processed so far (uncompressed side).
    pub done_bytes: AtomicU64,
    /// Bytes expected in total (0 = not known).
    pub total_bytes: AtomicU64,
    /// The member being processed.
    pub current: Mutex<String>,
}

impl JobControl {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
        self.pause.store(false, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    pub fn set_paused(&self, paused: bool) {
        self.pause.store(paused, Ordering::SeqCst);
    }

    pub fn is_paused(&self) -> bool {
        self.pause.load(Ordering::SeqCst)
    }

    /// Between two blocks of work: wait while paused, fail when cancelled.
    pub fn checkpoint(&self) -> Result<()> {
        while self.pause.load(Ordering::SeqCst) && !self.is_cancelled() {
            std::thread::sleep(Duration::from_millis(50));
        }
        if self.is_cancelled() {
            return Err(Error::Cancelled);
        }
        Ok(())
    }

    pub fn add_done(&self, n: u64) {
        self.done_bytes.fetch_add(n, Ordering::Relaxed);
    }

    pub fn set_total(&self, n: u64) {
        self.total_bytes.store(n, Ordering::Relaxed);
    }

    pub fn set_current(&self, name: &str) {
        if let Ok(mut c) = self.current.lock() {
            c.clear();
            c.push_str(name);
        }
    }

    pub fn current(&self) -> String {
        self.current.lock().map(|c| c.clone()).unwrap_or_default()
    }
}

/// A `Read` that counts bytes into a [`JobControl`] and honours pause and cancel.
pub struct Progress<'a, R> {
    pub inner: R,
    pub ctl: &'a JobControl,
}

impl<R: io::Read> io::Read for Progress<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.ctl
            .checkpoint()
            .map_err(|_| cancelled_io())?;
        let n = self.inner.read(buf)?;
        self.ctl.add_done(n as u64);
        Ok(n)
    }
}

/// A `Read` that honours pause and cancel without counting progress (listing, skipping, the
/// drain to a compressed stream's end).
pub struct Checked<'a, R> {
    pub inner: R,
    pub ctl: &'a JobControl,
}

impl<R: io::Read> io::Read for Checked<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.ctl.checkpoint().map_err(|_| cancelled_io())?;
        self.inner.read(buf)
    }
}

/// Worker threads for a job: the caller's choice, else every online CPU.
pub fn default_threads() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get())
}

/// What a path that is not a regular file is, as the error for it says.
fn not_regular_text(ft: std::fs::FileType) -> &'static str {
    use std::os::unix::fs::FileTypeExt;
    if ft.is_fifo() {
        "it is a named pipe, not a file"
    } else if ft.is_socket() {
        "it is a socket, not a file"
    } else if ft.is_char_device() || ft.is_block_device() {
        "it is a device, not a file"
    } else if ft.is_dir() {
        "it is a folder, not a file"
    } else {
        "it is not a regular file"
    }
}

/// Open an archive or a source file for reading, and only if it is a regular file.
///
/// A named pipe, socket, device or folder is refused before a single byte is read. The open
/// itself never waits: it is non-blocking (a FIFO with no writer would otherwise hang in
/// `open()` for ever), never takes a controlling terminal, and the type is checked again on
/// the opened descriptor, so a path swapped after the first check cannot slip through. The
/// descriptor is switched back to blocking reads before it is returned.
pub fn open_regular(path: &std::path::Path) -> io::Result<std::fs::File> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    // Refuse what is plainly not a file without opening it at all (opening some devices has
    // side effects of its own).
    let ft = std::fs::metadata(path)?.file_type();
    if !ft.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, not_regular_text(ft)));
    }
    // `std` adds O_CLOEXEC.
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)?;
    let ft = file.metadata()?.file_type();
    if !ft.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, not_regular_text(ft)));
    }
    let fd = file.as_raw_fd();
    // SAFETY: plain fcntl on a descriptor we own.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    // SAFETY: as above.
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(file)
}

#[cfg(test)]
mod open_regular_tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    struct Tmp(PathBuf);

    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn tmp(tag: &str) -> Tmp {
        let d = std::env::temp_dir().join(format!("nfua-arc-regular-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Tmp(d)
    }

    pub(crate) fn mkfifo(p: &Path) {
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap();
        // SAFETY: valid C string.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0, "mkfifo");
    }

    /// Runs `f` on a thread and fails the test if it takes longer than `limit` (a hang would
    /// otherwise block the whole test run).
    pub(crate) fn within<T: Send + 'static>(limit: Duration, f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx.recv_timeout(limit).expect("hung instead of failing fast")
    }

    #[test]
    fn regular_files_open_in_blocking_mode() {
        let t = tmp("file");
        let p = t.0.join("a.zip");
        std::fs::write(&p, b"PK\x05\x06").unwrap();
        let f = open_regular(&p).unwrap();
        use std::os::fd::AsRawFd;
        // SAFETY: plain fcntl.
        let fl = unsafe { libc::fcntl(f.as_raw_fd(), libc::F_GETFL) };
        assert_eq!(fl & libc::O_NONBLOCK, 0, "reads block normally again");
        // SAFETY: plain fcntl.
        assert_ne!(unsafe { libc::fcntl(f.as_raw_fd(), libc::F_GETFD) } & libc::FD_CLOEXEC, 0);
    }

    #[test]
    fn fifo_device_socket_and_folder_are_refused_at_once() {
        let t = tmp("special");
        let fifo = t.0.join("fifo.zip");
        mkfifo(&fifo);
        let sock = t.0.join("sock.zip");
        let _l = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let link = t.0.join("link-to-fifo.zip");
        std::os::unix::fs::symlink(&fifo, &link).unwrap();
        for (p, want) in [
            (fifo.clone(), "named pipe"),
            (link, "named pipe"),
            (sock, "socket"),
            (PathBuf::from("/dev/null"), "device"),
            (PathBuf::from("/dev/zero"), "device"),
            (t.0.clone(), "folder"),
        ] {
            let started = Instant::now();
            let e = within(Duration::from_secs(5), move || open_regular(&p).map(|_| ()).unwrap_err());
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{e}");
            assert!(e.to_string().contains(want), "{e}");
            assert!(started.elapsed() < Duration::from_secs(1));
        }
        assert_eq!(open_regular(&t.0.join("missing.zip")).unwrap_err().kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn list_test_and_extract_of_a_fifo_fail_fast() {
        let t = tmp("jobs");
        let fifo = t.0.join("fifo.txt");
        mkfifo(&fifo);
        let f = fifo.clone();
        let e = within(Duration::from_secs(5), move || job::list(&f, None).unwrap_err());
        assert!(e.to_string().contains("named pipe"), "{e}");
        let f = fifo.clone();
        let e = within(Duration::from_secs(5), move || job::test(&f, None, &JobControl::new()).unwrap_err());
        assert!(e.to_string().contains("named pipe"), "{e}");
        let f = fifo.clone();
        let e = within(Duration::from_secs(5), move || detect::detect(&f).unwrap_err());
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
        let f = fifo.clone();
        let e = within(Duration::from_secs(5), move || zip::ZipArchive::open(&f).err().unwrap());
        assert!(e.to_string().contains("named pipe"), "{e}");
        let (f, dest) = (fifo.clone(), t.0.join("stage"));
        std::fs::create_dir(&dest).unwrap();
        let e = within(Duration::from_secs(5), move || {
            let stage: std::os::fd::OwnedFd = std::fs::File::open(&dest).unwrap().into();
            let j = job::ExtractJob {
                archive: f.clone(),
                dest: dest.clone(),
                password: None,
                symlinks: sink::SymlinkPolicy::Skip,
                threads: 1,
                limits: budget::Limits::default(),
            };
            job::extract_into(&f, stage, &j, &JobControl::new(), &mut |_| job::Answer::Abort).unwrap_err()
        });
        assert!(e.to_string().contains("named pipe"), "{e}");
        let e = within(Duration::from_secs(5), || job::list(Path::new("/dev/zero"), None).unwrap_err());
        assert!(e.to_string().contains("device"), "{e}");
    }
}
