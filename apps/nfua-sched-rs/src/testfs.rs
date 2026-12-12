//! Test-only fake `/proc` + `/sys` trees in a private temp dir.

#![allow(dead_code)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// `create_dir_all` that forces 0755 on every directory it creates: another test temporarily
/// narrows the process-wide umask (secure socket bind), which would otherwise leave
/// untraversable directories behind when tests run in parallel.
fn mkdirs(dir: &Path) {
    if dir.is_dir() {
        return;
    }
    if let Some(parent) = dir.parent() {
        mkdirs(parent);
    }
    match fs::create_dir(dir) {
        Ok(()) => fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap(),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => panic!("mkdir {}: {e}", dir.display()),
    }
}

pub struct FakeRoot {
    pub base: PathBuf,
}

impl FakeRoot {
    pub fn new(tag: &str) -> Self {
        static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let base =
            std::env::temp_dir().join(format!("nfua-sched-test-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        mkdirs(&base.join("proc"));
        mkdirs(&base.join("sys"));
        Self { base }
    }

    pub fn proc(&self) -> PathBuf {
        self.base.join("proc")
    }

    pub fn sys(&self) -> PathBuf {
        self.base.join("sys")
    }

    pub fn write(&self, rel: &str, body: &str) {
        let p = self.base.join(rel);
        mkdirs(p.parent().unwrap());
        fs::write(&p, body).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o644)).unwrap();
    }

    pub fn read(&self, rel: &str) -> String {
        fs::read_to_string(self.base.join(rel)).unwrap()
    }

    /// `/proc/<pid>/stat` line with the fields the daemon parses
    /// (comm, ppid, flags, starttime, policy).
    pub fn stat_line(
        pid: u32,
        comm: &str,
        ppid: u32,
        starttime: u64,
        flags: u64,
        policy: u32,
    ) -> String {
        // After "S": ppid pgrp session tty tpgid flags minflt cminflt majflt cmajflt utime stime
        // cutime cstime priority nice num_threads itrealvalue starttime vsize rss rsslim
        // startcode endcode startstack kstkesp kstkeip signal blocked sigignore sigcatch wchan
        // nswap cnswap exit_signal processor rt_priority policy
        format!(
            "{pid} ({comm}) S {ppid} {pid} {pid} 0 -1 {flags} 0 0 0 0 0 0 0 0 20 0 1 0 {starttime} 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 17 0 0 {policy} 0 0 0\n"
        )
    }

    /// Create a process with one main thread.
    pub fn add_proc(&self, pid: u32, ppid: u32, comm: &str, argv: &[&str], starttime: u64) {
        let stat = Self::stat_line(pid, comm, ppid, starttime, 0x0040_0000, 0);
        self.write(&format!("proc/{pid}/stat"), &stat);
        self.write(&format!("proc/{pid}/comm"), &format!("{comm}\n"));
        let mut cmd = Vec::new();
        for a in argv {
            cmd.extend_from_slice(a.as_bytes());
            cmd.push(0);
        }
        let p = self.base.join(format!("proc/{pid}/cmdline"));
        fs::write(p, cmd).unwrap();
        self.add_thread(pid, pid, comm, "0-15", 0);
    }

    /// Add a thread under `/proc/<pid>/task/<tid>` with an affinity list and policy.
    pub fn add_thread(&self, pid: u32, tid: u32, comm: &str, cpus: &str, policy: u32) {
        self.add_thread_born(pid, tid, comm, cpus, policy, 100);
    }

    /// [`Self::add_thread`] with an explicit thread `starttime` (a reused TID is born later).
    pub fn add_thread_born(
        &self,
        pid: u32,
        tid: u32,
        comm: &str,
        cpus: &str,
        policy: u32,
        starttime: u64,
    ) {
        let stat = Self::stat_line(tid, comm, pid, starttime, 0x0040_0000, policy);
        self.write(&format!("proc/{pid}/task/{tid}/stat"), &stat);
        self.write(
            &format!("proc/{pid}/task/{tid}/status"),
            &format!("Name:\t{comm}\nTgid:\t{pid}\nPid:\t{tid}\nCpus_allowed_list:\t{cpus}\n"),
        );
    }

    pub fn remove(&self, rel: &str) {
        let p = self.base.join(rel);
        if p.is_dir() {
            fs::remove_dir_all(p).unwrap();
        } else {
            let _ = fs::remove_file(p);
        }
    }

    pub fn path(&self, rel: &str) -> PathBuf {
        self.base.join(rel)
    }

    pub fn exists(&self, rel: &str) -> bool {
        Path::new(&self.base.join(rel)).exists()
    }
}

impl Drop for FakeRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}
