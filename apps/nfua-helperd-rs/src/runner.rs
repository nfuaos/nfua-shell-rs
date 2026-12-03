//! Programs the helper may start. The set is closed: a request can never name a program.

use std::io::{Read, Write};
use std::os::fd::RawFd;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Tool {
    Ufw,
    UpdateGrub,
    OsProber,
    Umount,
    UdevReload,
    GroupAdd,
    GroupDel,
    GroupMod,
    Gpasswd,
    Chage,
    Cp,
    Systemctl,
    SmbPasswd,
    PdbEdit,
    SmbControl,
    TestParm,
    SmbStatus,
    AptGet,
    Journalctl,
    Snap,
    Flatpak,
    DpkgQuery,
    Rsync,
    Btrfs,
    Mount,
    Du,
    Blkid,
    AptCache,
    Dpkg,
    DpkgDeb,
    Ip,
    Iw,
    Locale,
    LocaleGen,
    LocaleDef,
    Findmnt,
    GpuSmi,
}

impl Tool {
    pub fn path(self) -> &'static str {
        match self {
            Tool::Ufw => "/usr/sbin/ufw",
            Tool::UpdateGrub => "/usr/sbin/update-grub",
            Tool::OsProber => "/usr/bin/os-prober",
            Tool::Umount => "/usr/bin/umount",
            Tool::UdevReload => "/usr/bin/udevadm",
            Tool::GroupAdd => "/usr/sbin/groupadd",
            Tool::GroupDel => "/usr/sbin/groupdel",
            Tool::GroupMod => "/usr/sbin/groupmod",
            Tool::Gpasswd => "/usr/bin/gpasswd",
            Tool::Chage => "/usr/bin/chage",
            Tool::Cp => "/usr/bin/cp",
            Tool::Systemctl => "/usr/bin/systemctl",
            Tool::SmbPasswd => "/usr/bin/smbpasswd",
            Tool::PdbEdit => "/usr/bin/pdbedit",
            Tool::SmbControl => "/usr/bin/smbcontrol",
            Tool::TestParm => "/usr/bin/testparm",
            Tool::SmbStatus => "/usr/bin/smbstatus",
            Tool::AptGet => "/usr/bin/apt-get",
            Tool::Journalctl => "/usr/bin/journalctl",
            Tool::Snap => "/usr/bin/snap",
            Tool::Flatpak => "/usr/bin/flatpak",
            Tool::DpkgQuery => "/usr/bin/dpkg-query",
            Tool::Rsync => "/usr/bin/rsync",
            Tool::Btrfs => "/usr/bin/btrfs",
            Tool::Mount => "/usr/bin/mount",
            Tool::Du => "/usr/bin/du",
            Tool::Blkid => "/usr/sbin/blkid",
            Tool::AptCache => "/usr/bin/apt-cache",
            Tool::Dpkg => "/usr/bin/dpkg",
            Tool::DpkgDeb => "/usr/bin/dpkg-deb",
            Tool::Ip => "/usr/bin/ip",
            Tool::Iw => "/usr/sbin/iw",
            Tool::Locale => "/usr/bin/locale",
            Tool::LocaleGen => "/usr/sbin/locale-gen",
            Tool::LocaleDef => "/usr/bin/localedef",
            Tool::Findmnt => "/usr/bin/findmnt",
            Tool::GpuSmi => "/usr/bin/nvidia-smi",
        }
    }

    fn timeout(self) -> Duration {
        Duration::from_secs(match self {
            // The first restore point is a full copy of the system.
            Tool::Rsync => 24 * 3600,
            Tool::Du => 3600,
            Tool::AptGet | Tool::LocaleGen => 1800,
            Tool::Flatpak => 900,
            Tool::Cp => 3600,
            Tool::UpdateGrub | Tool::OsProber => 300,
            Tool::Systemctl | Tool::Journalctl | Tool::Snap | Tool::Btrfs | Tool::DpkgQuery => 120,
            Tool::Ufw
            | Tool::GroupAdd
            | Tool::GroupDel
            | Tool::GroupMod
            | Tool::Gpasswd
            | Tool::Chage
            | Tool::SmbPasswd
            | Tool::PdbEdit
            | Tool::SmbControl
            | Tool::TestParm
            | Tool::AptCache
            | Tool::Dpkg
            | Tool::DpkgDeb
            | Tool::LocaleDef => 60,
            Tool::Umount | Tool::UdevReload | Tool::Mount | Tool::SmbStatus | Tool::Blkid => 30,
            Tool::Locale | Tool::Findmnt | Tool::GpuSmi => 30,
            Tool::Ip | Tool::Iw => 10,
        })
    }
}

#[derive(Debug, Clone, Default)]
pub struct Output {
    pub ok: bool,
    /// Exit code; `None` when a signal ended the program.
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl Output {
    /// The text worth showing when the program failed.
    pub fn why(&self) -> String {
        let t = if self.stderr.trim().is_empty() { &self.stdout } else { &self.stderr };
        t.trim().chars().take(600).collect()
    }
}

/// Gets each piece of standard output (split at line ends and carriage returns), and `None` about
/// once a second. `true` stops the program.
pub type Watch<'a> = &'a mut dyn FnMut(Option<&str>) -> bool;

/// What a program gets besides its arguments.
#[derive(Default)]
pub struct Io<'a> {
    /// Standard input: the only way a secret may travel.
    pub stdin: Option<&'a str>,
    /// Open files the program may use as `/proc/self/fd/N`.
    pub fds: &'a [RawFd],
    /// With a watcher the output is not collected.
    pub watch: Option<Watch<'a>>,
    /// Added to the fixed environment.
    pub env: &'a [(&'a str, &'a str)],
    /// Folder to run in (`/` without one).
    pub dir: Option<&'a Path>,
    /// A package job: no time limit, error output in line with the rest, its own session. A stop asks
    /// with SIGINT and never kills: half-unpacked packages are worse than waiting.
    pub package_job: bool,
}

pub trait Runner: Send + Sync {
    /// Run a tool to its end. `Err` = it could not be started or ran out of time.
    fn run_io(&self, tool: Tool, args: &[&str], io: Io<'_>) -> Result<Output, String>;

    fn run(&self, tool: Tool, args: &[&str]) -> Result<Output, String> {
        self.run_io(tool, args, Io::default())
    }
}

/// Runs the real programs: absolute path, empty environment, time limit.
#[derive(Debug, Default)]
pub struct SystemRunner;

fn spawn(tool: Tool, args: &[&str], io: &Io<'_>) -> std::io::Result<Child> {
    let mut cmd = Command::new(tool.path());
    cmd.args(args)
        .env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .env("LC_ALL", "C.UTF-8")
        .env("DEBIAN_FRONTEND", "noninteractive")
        .envs(io.env.iter().copied())
        .current_dir(io.dir.unwrap_or(Path::new("/")))
        .stdin(if io.stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if !io.fds.is_empty() || io.package_job {
        let (fds, job) = (io.fds.to_vec(), io.package_job);
        // Only plain system calls run between fork and exec, and only in the child: no other program
        // started at the same time ever inherits these files.
        unsafe {
            cmd.pre_exec(move || {
                if job && (libc::setsid() < 0 || libc::dup2(1, 2) < 0) {
                    return Err(std::io::Error::last_os_error());
                }
                for fd in &fds {
                    if libc::fcntl(*fd, libc::F_SETFD, 0) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
    }
    cmd.spawn()
}

/// Read to the end on a thread, so a full pipe never blocks the program.
fn collect(mut s: impl Read + Send + 'static) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = s.read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    })
}

/// Pieces of a stream, split at `\n` and `\r`.
fn pieces(mut s: impl Read + Send + 'static) -> Receiver<String> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let (mut buf, mut rest) = ([0u8; 16384], Vec::new());
        while let Ok(n @ 1..) = s.read(&mut buf) {
            for b in &buf[..n] {
                if matches!(b, b'\n' | b'\r') {
                    if tx.send(String::from_utf8_lossy(&std::mem::take(&mut rest)).into_owned()).is_err() {
                        return;
                    }
                } else {
                    rest.push(*b);
                }
            }
        }
        let _ = tx.send(String::from_utf8_lossy(&rest).into_owned());
    });
    rx
}

impl Runner for SystemRunner {
    fn run_io(&self, tool: Tool, args: &[&str], mut io: Io<'_>) -> Result<Output, String> {
        let name = tool.path();
        let mut child =
            spawn(tool, args, &io).map_err(|e| format!("{name} could not be started: {e}"))?;
        if let (Some(text), Some(mut pipe)) = (io.stdin, child.stdin.take()) {
            // A program that ends early closes the pipe; its exit code tells the story.
            let _ = pipe.write_all(text.as_bytes());
        }
        let err = child.stderr.take().map(collect);
        let stdout = child.stdout.take();
        let (out, lines) = match (&io.watch, stdout) {
            (Some(_), Some(s)) => (None, Some(pieces(s))),
            (None, Some(s)) => (Some(collect(s)), None),
            _ => (None, None),
        };
        let end = Instant::now() + tool.timeout();
        let mut tick = Instant::now();
        let mut kill_at: Option<Instant> = None;
        let status = loop {
            let done = child.try_wait().map_err(|e| e.to_string())?;
            if let (Some(w), Some(rx)) = (io.watch.as_mut(), &lines) {
                let mut stop = false;
                if done.is_some() {
                    // Everything the program still wrote (the channel closes at its end).
                    while let Ok(l) = rx.recv_timeout(Duration::from_secs(5)) {
                        w(Some(&l));
                    }
                } else {
                    while let Ok(l) = rx.try_recv() {
                        stop |= w(Some(&l));
                    }
                    if tick.elapsed() >= Duration::from_secs(1) {
                        tick = Instant::now();
                        stop |= w(None);
                    }
                }
                if stop && kill_at.is_none() {
                    let pid = child.id() as libc::pid_t;
                    // The child has not been waited for, so the pid (and its session) is still its own.
                    let (to, signal) = if io.package_job { (-pid, libc::SIGINT) } else { (pid, libc::SIGTERM) };
                    unsafe { libc::kill(to, signal) };
                    kill_at = Some(Instant::now() + Duration::from_secs(10));
                }
            }
            if let Some(s) = done {
                break s;
            }
            if !io.package_job && kill_at.is_some_and(|t| Instant::now() >= t) {
                let _ = child.kill();
            }
            if !io.package_job && Instant::now() >= end {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{name} did not finish in time"));
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        Ok(Output {
            ok: status.success(),
            code: status.code(),
            stdout: out.and_then(|t| t.join().ok()).unwrap_or_default(),
            stderr: err.and_then(|t| t.join().ok()).unwrap_or_default(),
        })
    }
}
