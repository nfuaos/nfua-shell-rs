//! Regression tests for an orphaned Start menu: a daemon whose X server dies must exit and
//! release its socket, and a daemon left over from an earlier X server must be retired by
//! the next `--toggle` instead of swallowing it.
//!
//! Both tests use the private hidden display `:134`, started and stopped (by PID) here.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const DISPLAY_NUM: u32 = 134;
static DISPLAY_LOCK: Mutex<()> = Mutex::new(());

struct Xvfb {
    child: Child,
}

impl Xvfb {
    fn start() -> Self {
        let sock = format!("/tmp/.X11-unix/X{DISPLAY_NUM}");
        let lock = format!("/tmp/.X{DISPLAY_NUM}-lock");
        assert!(
            !Path::new(&sock).exists() && !Path::new(&lock).exists(),
            "display :{DISPLAY_NUM} is already in use"
        );
        let mut child = Command::new("prlimit")
            .args([
                "--core=1:1",
                "Xvfb",
                &format!(":{DISPLAY_NUM}"),
                "-screen",
                "0",
                "1920x1080x24",
                "-nolisten",
                "tcp",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn Xvfb");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !Path::new(&sock).exists() {
            assert!(child.try_wait().unwrap().is_none(), "Xvfb exited early");
            assert!(
                Instant::now() < deadline,
                "Xvfb :{DISPLAY_NUM} did not come up"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        Self { child }
    }

    /// SIGTERM our own Xvfb by PID (after checking the PID really is it) and reap it.
    fn stop(&mut self) {
        if self.child.try_wait().ok().flatten().is_some() {
            return;
        }
        let pid = self.child.id();
        let cmdline = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        let cmdline = String::from_utf8_lossy(&cmdline).replace('\0', " ");
        assert!(
            cmdline.contains("Xvfb") && cmdline.contains(&format!(":{DISPLAY_NUM}")),
            "PID {pid} is not our Xvfb: {cmdline}"
        );
        // SAFETY: kill(2) on the PID of the child we spawned.
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGTERM);
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while self.child.try_wait().ok().flatten().is_none() {
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Xvfb {
    fn drop(&mut self) {
        self.stop();
    }
}

struct Sandbox {
    tmp: PathBuf,
}

impl Sandbox {
    fn new(tag: &str) -> Self {
        let tmp =
            std::env::temp_dir().join(format!("nfua-startmenu-stale-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        for d in [
            "home/.config/nfua/shell",
            "home/.local/share/applications",
            "home/.cache",
            "rt",
            "bin",
        ] {
            fs::create_dir_all(tmp.join(d)).unwrap();
        }
        fs::set_permissions(
            tmp.join("rt"),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        fs::write(
            tmp.join("home/.local/share/applications/nfua-calc.desktop"),
            "[Desktop Entry]\nType=Application\nName=Calculator\nExec=true\nIcon=accessories-calculator\n",
        )
        .unwrap();
        Self { tmp }
    }

    fn sock(&self) -> PathBuf {
        self.tmp.join("rt/sm.sock")
    }

    fn lock(&self) -> PathBuf {
        self.tmp.join("rt/sm.sock.lock")
    }

    fn menu(&self, args: &[&str]) -> Command {
        let mut c = Command::new("prlimit");
        c.args(["--core=1:1", env!("CARGO_BIN_EXE_nfua-startmenu-rs")])
            .args(args)
            .env_clear()
            .env(
                "PATH",
                std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()),
            )
            .env("DISPLAY", format!(":{DISPLAY_NUM}"))
            .env("HOME", self.tmp.join("home"))
            .env("XDG_CONFIG_HOME", self.tmp.join("home/.config"))
            .env("XDG_DATA_HOME", self.tmp.join("home/.local/share"))
            .env("XDG_DATA_DIRS", self.tmp.join("home/.local/share"))
            .env("XDG_CACHE_HOME", self.tmp.join("home/.cache"))
            .env("XDG_RUNTIME_DIR", self.tmp.join("rt"))
            .env("NFUA_STARTMENU_DRYRUN", "1")
            .env("NFUA_STARTMENU_TEST", "1")
            .env("NFUA_LOCK_STATE", "unlocked")
            .env("NFUA_STARTMENU_ONLY_USER_APPS", "1")
            .env("NFUA_STARTMENU_SERVER", self.sock())
            .env("NFUA_SEARCH_SOCKET", self.tmp.join("rt/searchd.sock"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        c
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.tmp);
    }
}

/// One request/reply on the menu socket; `None` when nobody answers. Also returns the
/// peer PID, to tell which process owns the socket.
fn ask(sock: &Path, line: &str) -> Option<(String, i32)> {
    let mut s = UnixStream::connect(sock).ok()?;
    s.set_read_timeout(Some(Duration::from_millis(1500))).ok()?;
    writeln!(s, "{line}").ok()?;
    let pid = peer_pid(&s);
    let mut out = String::new();
    BufReader::new(s).read_line(&mut out).ok()?;
    (!out.is_empty()).then(|| (out.trim().to_string(), pid))
}

fn peer_pid(s: &UnixStream) -> i32 {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: valid AF_UNIX socket and correctly sized out-parameters.
    unsafe {
        libc::getsockopt(
            s.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        );
    }
    cred.pid
}

fn wait_for(what: &str, within: Duration, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + within;
    while !f() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Kills and reaps a spawned child when the test ends, also on a failed assertion.
struct Reaped(Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        reap(&mut self.0);
    }
}

fn reap(child: &mut Child) {
    if child.try_wait().ok().flatten().is_none() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// Run a daemon, optionally open Start, kill the X server and check the daemon leaves
/// promptly and cleanly, removing its socket.
fn daemon_exits_when_x_dies(open_menu: bool) {
    let sb = Sandbox::new(if open_menu {
        "xdeath-open"
    } else {
        "xdeath-hidden"
    });
    let mut x = Xvfb::start();
    let mut daemon = Reaped(sb.menu(&["--daemon"]).spawn().expect("spawn daemon"));
    let daemon = &mut daemon.0;
    wait_for("daemon socket", Duration::from_secs(15), || {
        ask(&sb.sock(), "PING").is_some_and(|(r, _)| r == "PONG")
    });
    if open_menu {
        assert_eq!(ask(&sb.sock(), "SHOW").map(|r| r.0).as_deref(), Some("OK"));
        std::thread::sleep(Duration::from_millis(300));
    }

    x.stop();
    let killed_at = Instant::now();
    let status = loop {
        if let Some(st) = daemon.try_wait().unwrap() {
            break st;
        }
        if killed_at.elapsed() > Duration::from_secs(3) {
            panic!("Start menu daemon still running 3 s after its X server died");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(status.signal(), None, "daemon died by a signal: {status:?}");
    assert_eq!(status.code(), Some(0), "daemon exit status: {status:?}");
    assert!(!sb.sock().exists(), "daemon left its socket behind");
}

#[test]
fn open_start_menu_exits_and_unlinks_socket_when_x_server_dies() {
    let _g = DISPLAY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    daemon_exits_when_x_dies(true);
}

#[test]
fn hidden_start_menu_exits_and_unlinks_socket_when_x_server_dies() {
    let _g = DISPLAY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    daemon_exits_when_x_dies(false);
}

/// A process named like the Start menu that holds the instance lock and a listening socket
/// it never answers: what a daemon left over from an earlier session looks like from outside.
fn spawn_fake_owner(sb: &Sandbox) -> Child {
    // This test binary, run as `fake_owner_process` under the Start menu's process name
    // (the kernel takes `comm` from the executed path, i.e. the symlink).
    let fake = sb.tmp.join("bin/nfua-startmenu");
    std::os::unix::fs::symlink(std::env::current_exe().unwrap(), &fake).expect("symlink");
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(sb.lock())
        .unwrap();
    // SAFETY: valid fd.
    assert_eq!(
        unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    let listener = UnixListener::bind(sb.sock()).unwrap();
    let (lfd, sfd) = (lock.as_raw_fd(), listener.as_raw_fd());
    let mut cmd = Command::new(&fake);
    cmd.args([
        "fake_owner_process",
        "--exact",
        "--ignored",
        "--test-threads=1",
        "-q",
    ])
    .env("NFUA_TEST_FAKE_OWNER", "1")
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    // SAFETY: only async-signal-safe fcntl between fork and exec. Clearing FD_CLOEXEC on the
    // child's copies keeps the lock and the listening socket open across exec.
    unsafe {
        cmd.pre_exec(move || {
            for fd in [lfd, sfd] {
                if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    let child = cmd.spawn().expect("spawn fake owner");
    let comm = fs::read_to_string(format!("/proc/{}/comm", child.id())).unwrap_or_default();
    assert_eq!(
        comm.trim(),
        "nfua-startmenu",
        "fake owner must look like the Start menu"
    );
    // Like InstanceLock: the holder's PID is the lock file's content.
    fs::write(sb.lock(), format!("{}\n", child.id())).unwrap();
    drop(listener);
    drop(lock);
    child
}

/// Body of the fake owner process (see `spawn_fake_owner`); a no-op in a normal test run.
#[test]
#[ignore = "helper process for toggle_retires_an_owner_left_over_from_an_earlier_x_server"]
fn fake_owner_process() {
    if std::env::var_os("NFUA_TEST_FAKE_OWNER").is_some() {
        // Holds the inherited lock + socket and never answers, until signalled.
        std::thread::sleep(Duration::from_secs(600));
    }
}

#[test]
fn toggle_retires_an_owner_left_over_from_an_earlier_x_server() {
    let _g = DISPLAY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let sb = Sandbox::new("reclaim");
    let mut fake = Reaped(spawn_fake_owner(&sb));
    let fake = &mut fake.0;
    // The new X server comes up well after the old owner started (a re-login).
    std::thread::sleep(Duration::from_millis(200));
    let mut x = Xvfb::start();

    let mut menu = Reaped(sb.menu(&["--toggle"]).spawn().expect("spawn --toggle"));
    let menu = &mut menu.0;
    let menu_pid = menu.id() as i32;
    wait_for(
        "the stale owner to be retired",
        Duration::from_secs(8),
        || fake.try_wait().ok().flatten().is_some(),
    );
    wait_for(
        "the new instance to own the socket",
        Duration::from_secs(15),
        || ask(&sb.sock(), "PING").is_some_and(|(r, pid)| r == "PONG" && pid == menu_pid),
    );
    assert_eq!(ask(&sb.sock(), "q").map(|r| r.0).as_deref(), Some("OK"));
    wait_for("the new instance to quit", Duration::from_secs(5), || {
        menu.try_wait().ok().flatten().is_some()
    });
    assert!(!sb.sock().exists(), "socket left behind after quit");
    x.stop();
}

#[test]
fn toggle_leaves_a_healthy_owner_alone() {
    let _g = DISPLAY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let sb = Sandbox::new("healthy");
    let mut x = Xvfb::start();
    let mut daemon = Reaped(sb.menu(&["--daemon"]).spawn().expect("spawn daemon"));
    let daemon = &mut daemon.0;
    let daemon_pid = daemon.id() as i32;
    wait_for("daemon socket", Duration::from_secs(15), || {
        ask(&sb.sock(), "PING").is_some_and(|(r, _)| r == "PONG")
    });
    let st = sb.menu(&["--toggle"]).status().expect("run --toggle");
    assert!(st.success(), "--toggle: {st:?}");
    // Same owner, now open.
    let (r, pid) = ask(&sb.sock(), "PING").expect("daemon still answers");
    assert_eq!((r.as_str(), pid), ("PONG", daemon_pid));
    assert!(
        daemon.try_wait().unwrap().is_none(),
        "healthy daemon was stopped"
    );
    assert_eq!(ask(&sb.sock(), "q").map(|r| r.0).as_deref(), Some("OK"));
    wait_for("daemon quit", Duration::from_secs(5), || {
        daemon.try_wait().ok().flatten().is_some()
    });
    x.stop();
}
