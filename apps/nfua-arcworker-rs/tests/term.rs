//! `SIGTERM` in the middle of a job ends the worker at once. One test only: it points the
//! worker at its own `archive.conf` through `XDG_CONFIG_HOME`.

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use nfua_archive_core::client::{self, Extract};
use nfua_archive_core::job::{self, CompressJob};
use nfua_archive_core::sink::Conflict;
use nfua_archive_core::{ArchiveFormat, JobControl, Level};

struct Tmp(PathBuf);

impl Tmp {
    fn new(tag: &str) -> Self {
        let d = std::env::temp_dir().join(format!("nfua-arcworker-{tag}-{}", std::process::id()));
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
fn sigterm_ends_a_running_job_promptly() {
    // A job waiting on the zip-bomb question (the archive has been read, nothing written yet).
    let t = Tmp::new("term");
    fs::create_dir_all(t.0.join("cfg/nfua")).unwrap();
    fs::write(t.0.join("cfg/nfua/archive.conf"), "max_total = 1M\n").unwrap();
    // SAFETY: the only test in this binary; nothing else reads the environment meanwhile.
    unsafe { std::env::set_var("XDG_CONFIG_HOME", t.0.join("cfg")) };
    let src = t.0.join("zeros");
    fs::File::create(&src).unwrap().set_len(4 << 20).unwrap();
    let arc = job::compress(
        &CompressJob {
            sources: vec![src.clone()],
            output: t.0.join("z.tar.gz"),
            format: ArchiveFormat::TarGz,
            level: Level::Fast,
            threads: 2,
            password: None,
            encrypt_names: false,
            store_symlinks: true,
            one_file_system: true,
        },
        &JobControl::new(),
    )
    .unwrap();
    fs::remove_file(&src).unwrap();
    let dest = t.0.join("dest");
    fs::create_dir(&dest).unwrap();
    let pid = std::sync::atomic::AtomicI32::new(0);
    let mut took = None;
    let r = Extract { exe: &client::Worker::program(env!("CARGO_BIN_EXE_nfua-arcworker-rs")), archive: &arc, dest: &dest, password: None, threads: 1 }.run(
        &JobControl::new(),
        &mut |_| {
            let p = pid.load(std::sync::atomic::Ordering::SeqCst);
            // SAFETY: the worker this very run started and has not reaped.
            unsafe { libc::kill(p, libc::SIGTERM) };
            took = wait_ended(p, Duration::from_secs(5));
            false
        },
        Conflict::KeepBoth,
        &mut |ev| {
            if ev["ev"] == "spawned" {
                pid.store(ev["pid"].as_i64().unwrap() as i32, std::sync::atomic::Ordering::SeqCst);
            }
        },
    );
    assert!(r.is_err());
    let took = took.expect("asked, and the worker ended on SIGTERM");
    assert!(took < Duration::from_secs(3), "{took:?}");
    assert_eq!(fs::read_dir(&dest).unwrap().count(), 0, "no stage left");
}
