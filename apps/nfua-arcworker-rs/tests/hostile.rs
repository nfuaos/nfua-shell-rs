//! The worker against inputs and callers that used to hang it: a named pipe or a device as
//! the archive, and a caller that dies.

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use nfua_archive_core::client::{self, Extract, ListError};
use nfua_archive_core::sink::Conflict;
use nfua_archive_core::JobControl;

const WORKER: &str = env!("CARGO_BIN_EXE_nfua-arcworker-rs");

fn exe() -> &'static client::Worker {
    static W: std::sync::OnceLock<client::Worker> = std::sync::OnceLock::new();
    W.get_or_init(|| client::Worker::program(WORKER))
}

struct Tmp(PathBuf);

impl Tmp {
    fn new(tag: &str) -> Self {
        let d = std::env::temp_dir().join(format!("nfua-arcworker-hostile-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        Self(d)
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn mkfifo(p: &Path) {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap();
    // SAFETY: valid C string.
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
}

/// `f` on its own thread; a hang fails the test instead of blocking the run.
fn within<T: Send + 'static>(limit: Duration, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(limit).expect("the worker hung instead of failing fast")
}

/// The process is gone or a zombie nobody reaped yet.
fn ended(pid: i32) -> bool {
    match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Err(_) => true,
        Ok(s) => s.rfind(')').and_then(|i| s[i + 2..].chars().next()) == Some('Z'),
    }
}

fn wait_ended(pid: i32, limit: Duration) -> Option<Duration> {
    let t0 = Instant::now();
    while t0.elapsed() < limit {
        if ended(pid) {
            return Some(t0.elapsed());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    None
}

#[test]
fn a_fifo_or_device_as_the_archive_fails_at_once() {
    let t = Tmp::new("fifo");
    let fifo = t.0.join("fifo.txt");
    mkfifo(&fifo);
    for p in [fifo.clone(), PathBuf::from("/dev/zero")] {
        let started = Instant::now();
        let q = p.clone();
        let r = within(Duration::from_secs(10), move || client::list(exe(), &q, None, &JobControl::new()));
        let ListError::Other(e) = r.unwrap_err() else { panic!("not a password problem") };
        assert!(e.contains("named pipe") || e.contains("device"), "{e}");
        let q = p.clone();
        let r = within(Duration::from_secs(10), move || client::test(exe(), &q, None, &JobControl::new(), &mut |_| {}));
        assert!(r.is_err());
        assert!(started.elapsed() < Duration::from_secs(5), "{p:?} took {:?}", started.elapsed());
    }
    let dest = t.0.join("dest");
    fs::create_dir(&dest).unwrap();
    let (f, d) = (fifo.clone(), dest.clone());
    let r = within(Duration::from_secs(10), move || {
        Extract { exe: exe(), archive: &f, dest: &d, password: None, threads: 1 }.run(&JobControl::new(), &mut |_| false, Conflict::KeepBoth, &mut |_| {})
    });
    assert!(r.unwrap_err().contains("named pipe"));
    assert_eq!(fs::read_dir(&dest).unwrap().count(), 0, "no stage left");
}

#[test]
fn the_worker_dies_with_its_caller() {
    // A shell starts the worker (waiting for its job on a pipe we keep open) and is then
    // killed: the worker must not stay behind, re-parented.
    let mut sh = Command::new("/bin/sh")
        .args(["-c", "exec 3<&0; \"$0\" <&3 3<&- & echo $!; exec sleep 60 3<&-", WORKER])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(sh.stdout.take().unwrap()).read_line(&mut line).unwrap();
    let pid: i32 = line.trim().parse().unwrap();
    // Let it arm its death signal.
    std::thread::sleep(Duration::from_millis(300));
    assert!(!ended(pid), "the worker should be waiting for its job");
    sh.kill().unwrap();
    let _ = sh.wait();
    let took = wait_ended(pid, Duration::from_secs(5));
    if took.is_none() {
        // SAFETY: our own test child; never leave it behind.
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
    assert!(took.is_some(), "the worker outlived its caller");
}
