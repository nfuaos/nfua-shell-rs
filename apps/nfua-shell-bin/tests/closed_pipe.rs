//! A reader that goes away (System Check closed mid-scan, `| head`) must not crash a CLI run
//! of the multi-call binary: no panic, no SIGABRT, no core dump, just a quiet clean exit.

use std::fs;
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::{Command, ExitStatus, Stdio};

/// Write end of a pipe whose read end is already closed: every write fails with EPIPE.
fn closed_pipe() -> Stdio {
    let mut fds = [0; 2];
    // SAFETY: `fds` is a valid out-array of two ints.
    assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
    // SAFETY: both fds were just created and are owned here.
    let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    drop(read);
    Stdio::from(write)
}

struct Sandbox(PathBuf);

impl Sandbox {
    /// Private HOME / runtime dir and a one-app catalog, so `--doctor` reads nothing of ours.
    fn new(tag: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("nfua-shell-bin-pipe-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("nfua-shell")).unwrap();
        fs::create_dir_all(dir.join("rt")).unwrap();
        fs::write(
            dir.join("nfua-shell/apps.toml"),
            "[[app]]\nid = \"calc\"\nname = \"Calculator\"\ndir = \"nfua-calc\"\nkind = \"app\"\nlauncher = \"nfua-calc\"\norder = 10\n",
        )
        .unwrap();
        Self(dir)
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new("prlimit");
        c.args(["--core=1:1", env!("CARGO_BIN_EXE_nfua-shell-bin")])
            .args(args)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &self.0)
            .env("XDG_CONFIG_HOME", self.0.join(".config"))
            .env("XDG_RUNTIME_DIR", self.0.join("rt"))
            .env("NFUA_SHELL_HERE", self.0.join("nfua-shell"))
            .stdin(Stdio::null());
        c
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn assert_clean(what: &str, status: ExitStatus, stderr: &[u8]) {
    let err = String::from_utf8_lossy(stderr);
    assert_eq!(
        status.signal(),
        None,
        "{what}: killed by a signal: {status:?}\n{err}"
    );
    assert!(!status.core_dumped(), "{what}: core dumped");
    assert_eq!(status.code(), Some(0), "{what}: {status:?}\n{err}");
    assert!(!err.contains("panicked"), "{what}: panicked:\n{err}");
}

#[test]
fn doctor_json_into_a_closed_pipe_exits_cleanly() {
    let sb = Sandbox::new("doctor");
    // Sanity: with a live reader the same run does produce JSON, so the closed-pipe run below
    // really writes into the broken pipe.
    let live = sb
        .cmd(&["nfua-shell", "--doctor", "--json", "--installed"])
        .output()
        .unwrap();
    assert!(
        live.stdout.starts_with(b"["),
        "doctor printed no JSON: {:?}",
        String::from_utf8_lossy(&live.stderr)
    );

    for args in [
        &["nfua-shell", "--doctor", "--json", "--installed"][..],
        &["nfua-shell", "--doctor", "--installed"][..],
    ] {
        let out = sb
            .cmd(args)
            .stdout(closed_pipe())
            .stderr(Stdio::piped())
            .output()
            .unwrap();
        assert_clean(&args.join(" "), out.status, &out.stderr);
    }
}

#[test]
fn doctor_with_stdout_and_stderr_closed_exits_cleanly() {
    let sb = Sandbox::new("both");
    let status = sb
        .cmd(&["nfua-shell", "--doctor", "--json", "--installed"])
        .stdout(closed_pipe())
        .stderr(closed_pipe())
        .status()
        .unwrap();
    assert_clean("doctor, both streams closed", status, b"");
}

#[test]
fn own_cli_output_into_a_closed_pipe_exits_cleanly() {
    let sb = Sandbox::new("own");
    for args in [&["--list"][..], &["--help"][..], &["--version"][..]] {
        let out = sb
            .cmd(args)
            .stdout(closed_pipe())
            .stderr(Stdio::piped())
            .output()
            .unwrap();
        assert_clean(&args.join(" "), out.status, &out.stderr);
    }
    // A usage error whose message can't be written still reports failure.
    let status = sb
        .cmd(&["--no-such-applet"])
        .stdout(Stdio::null())
        .stderr(closed_pipe())
        .status()
        .unwrap();
    assert_eq!(status.signal(), None);
    assert_eq!(status.code(), Some(2), "usage error keeps its exit code");
}
