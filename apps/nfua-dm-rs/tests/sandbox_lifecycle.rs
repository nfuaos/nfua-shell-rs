//! Full daemon lifecycle on a private virtual X server (non-root `--sandbox` harness).
//!
//! Runs the real `nfua-dm` binary with real `--session-worker` subprocesses, real Xvfb on a
//! free display `:180`–`:199` (never `:0`–`:99`), a stub greeter speaking the real IPC protocol
//! and a stub session; only PAM and the privilege drop are stood in (non-root). Exercises:
//!
//! 1. stale `/tmp/.X<n>-lock` (dead pid) + stale socket reclaimed (`display-exact=true`: no drift)
//! 2. greeter EOF without login → backoff → fresh X server + greeter
//! 3. three consecutive login → logout cycles (fresh session worker + cookie each time,
//!    `auth_id` echoed, `~/.Xauthority` merged as the user)
//! 4. X server SIGKILLed under a running session → session torn down → greeter again
//! 5. X server SIGKILLed under the greeter → recovery on the same display
//! 6. zero idle wakeups of the daemon and the session worker while a session runs
//! 7. SIGTERM → clean exit: no X server, worker, greeter or session process left behind,
//!    no lockfile, no cookie files
//! 8. the session gets the daemon's original core-dump limit back (soft and hard)
//! 9. a PAM conversation prompt after the greeter is gone is refused at once: no session,
//!    a fresh greeter instead of a hang

use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const PASSWORD: &str = "sbx-pass";
const ROLE_ENV: &str = "NFUA_DM_SBX_ROLE";
const ROOT_ENV: &str = "NFUA_DM_SBX_ROOT";

// ------------------------------------------------------------------------------------------
// Stub greeter / stub session (re-executed copies of this test binary)
// ------------------------------------------------------------------------------------------

fn bump_counter(root: &Path, name: &str) -> u32 {
    let p = root.join(name);
    let n = fs::read_to_string(&p)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
        + 1;
    fs::write(&p, n.to_string()).unwrap();
    n
}

fn plan_step(root: &Path, plan: &str, n: u32) -> String {
    fs::read_to_string(root.join(plan))
        .unwrap_or_default()
        .lines()
        .nth(n as usize - 1)
        .unwrap_or("hang")
        .trim()
        .to_string()
}

/// Verify the X server accepts us with the cookie the daemon handed out.
fn x_connect_ok() -> bool {
    x11rb::rust_connection::RustConnection::connect(None).is_ok()
}

struct RawClient {
    s: UnixStream,
    events: Vec<serde_json::Value>,
}

impl RawClient {
    fn send(&mut self, v: serde_json::Value) {
        let body = serde_json::to_vec(&v).unwrap();
        self.s
            .write_all(&(body.len() as u32).to_be_bytes())
            .unwrap();
        self.s.write_all(&body).unwrap();
    }
    fn frame(&mut self) -> serde_json::Value {
        let mut h = [0u8; 4];
        self.s.read_exact(&mut h).unwrap();
        let mut b = vec![0u8; u32::from_be_bytes(h) as usize];
        self.s.read_exact(&mut b).unwrap();
        serde_json::from_slice(&b).unwrap()
    }
    fn rpc(&mut self, v: serde_json::Value) -> serde_json::Value {
        self.send(v);
        loop {
            let f = self.frame();
            if f["type"] == "event" {
                self.events.push(f);
            } else {
                return f;
            }
        }
    }
    fn wait_event(&mut self, name: &str) -> serde_json::Value {
        loop {
            if let Some(i) = self.events.iter().position(|e| e["event"] == name) {
                return self.events.remove(i);
            }
            let f = self.frame();
            self.events.push(f);
        }
    }
}

fn stub_greeter(root: &Path) {
    let n = bump_counter(root, "greeter-count");
    let step = plan_step(root, "greeter-plan", n);
    let display = std::env::var("DISPLAY").unwrap_or_default();
    fs::write(
        root.join(format!("greeter-{n}.info")),
        format!(
            "display={display}\nx_ok={}\npid={}\n{}\n",
            x_connect_ok(),
            std::process::id(),
            fs::read_to_string("/proc/self/status")
                .unwrap_or_default()
                .lines()
                .filter(|l| l.starts_with("Sig")
                    || l.starts_with("PPid")
                    || l.starts_with("NSpgid")
                    || l.starts_with("Threads"))
                .collect::<Vec<_>>()
                .join("\n")
        ),
    )
    .unwrap();
    let fd: i32 = std::env::var("NFUA_DM_FD").unwrap().parse().unwrap();
    let s = unsafe { <UnixStream as std::os::fd::FromRawFd>::from_raw_fd(fd) };
    let mut c = RawClient {
        s,
        events: Vec::new(),
    };
    let hints = c.rpc(serde_json::json!({"type": "connect", "resettable": false}));
    assert_eq!(hints["type"], "hints");
    match step.as_str() {
        "exit" => std::process::exit(1),
        "login" => {
            let users = c.rpc(serde_json::json!({"type": "list_users"}));
            assert!(users["users"]
                .as_array()
                .unwrap()
                .iter()
                .any(|u| u["name"] == "tester"));
            let aid = 100 + n as u64;
            let r = c
                .rpc(serde_json::json!({"type": "authenticate", "user": "tester", "auth_id": aid}));
            assert_eq!(r["type"], "ok");
            let p = c.wait_event("prompt");
            assert_eq!(p["secret"], true);
            assert_eq!(p["auth_id"], aid);
            let r =
                c.rpc(serde_json::json!({"type": "respond", "response": PASSWORD, "secret": true}));
            assert_eq!(r["type"], "ok");
            let done = c.wait_event("auth_complete");
            assert_eq!(done["authenticated"], true, "{done}");
            assert_eq!(done["auth_id"], aid);
            let r = c.rpc(serde_json::json!({"type": "start_session"}));
            assert_eq!(r["type"], "ok");
            fs::write(root.join(format!("greeter-{n}.done")), "").unwrap();
            // The daemon tears us down; never exit first (that would look like a crash).
            std::thread::sleep(Duration::from_secs(60));
        }
        _ => std::thread::sleep(Duration::from_secs(120)),
    }
}

fn core_limit() -> String {
    let mut rl = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    unsafe { libc::getrlimit(libc::RLIMIT_CORE, &mut rl) };
    format!("{}:{}", rl.rlim_cur, rl.rlim_max)
}

fn stub_session(root: &Path) {
    let n = bump_counter(root, "session-count");
    let step = plan_step(root, "session-plan", n);
    let mut info = String::new();
    for k in [
        "DISPLAY",
        "XAUTHORITY",
        "XDG_SESSION_CLASS",
        "XDG_SESSION_TYPE",
        "HOME",
        "USER",
        "PATH",
    ] {
        info.push_str(&format!("{k}={}\n", std::env::var(k).unwrap_or_default()));
    }
    info.push_str(&format!(
        "x_ok={}\npid={}\n",
        x_connect_ok(),
        std::process::id()
    ));
    let status = fs::read_to_string("/proc/self/status").unwrap_or_default();
    let sigblk = status
        .lines()
        .find(|l| l.starts_with("SigBlk:"))
        .unwrap_or("")
        .to_string();
    info.push_str(&format!(
        "sigblk={}\n",
        sigblk.split_whitespace().last().unwrap_or("")
    ));
    let home_auth = Path::new(&std::env::var("HOME").unwrap()).join(".Xauthority");
    info.push_str(&format!("home_xauth={}\n", home_auth.is_file()));
    info.push_str(&format!("core={}\n", core_limit()));
    fs::write(root.join(format!("session-{n}.info")), info).unwrap();
    match step.as_str() {
        "logout" => std::thread::sleep(Duration::from_millis(300)),
        _ => std::thread::sleep(Duration::from_secs(120)),
    }
}

/// Re-exec entry point (no-op in a normal test run).
#[test]
fn stub_entry() {
    let (Ok(role), Ok(root)) = (std::env::var(ROLE_ENV), std::env::var(ROOT_ENV)) else {
        return;
    };
    let root = PathBuf::from(root);
    match role.as_str() {
        "greeter" => stub_greeter(&root),
        "session" => stub_session(&root),
        _ => {}
    }
}

// ------------------------------------------------------------------------------------------
// Harness
// ------------------------------------------------------------------------------------------

fn pick_display(range: std::ops::Range<u32>) -> Option<u32> {
    range.into_iter().find(|d| {
        !Path::new(&format!("/tmp/.X{d}-lock")).exists()
            && !Path::new(&format!("/tmp/.X11-unix/X{d}")).exists()
    })
}

fn dead_pid() -> i32 {
    let mut c = Command::new("/bin/true").spawn().unwrap();
    let pid = c.id() as i32;
    c.wait().unwrap();
    pid
}

fn xvfb_pid(d: u32) -> Option<i32> {
    let pid: i32 = fs::read_to_string(format!("/tmp/.X{d}-lock"))
        .ok()?
        .trim()
        .parse()
        .ok()?;
    let comm = fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
    let cmdline = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let ours = cmdline
        .split(|&b| b == 0)
        .any(|a| a == format!(":{d}").as_bytes());
    (comm.trim() == "Xvfb" && ours).then_some(pid)
}

fn wait_for(what: &str, timeout: Duration, mut f: impl FnMut() -> bool) {
    let t0 = Instant::now();
    let deadline = t0 + timeout;
    while Instant::now() < deadline {
        if f() {
            eprintln!("[sandbox] {what}: {:?}", t0.elapsed());
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("timed out waiting for {what}");
}

fn ctx_switches(pid: i32) -> Option<u64> {
    let st = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let mut total = 0;
    for l in st.lines() {
        if l.starts_with("voluntary_ctxt_switches") || l.starts_with("nonvoluntary_ctxt_switches") {
            total += l.split_whitespace().last()?.parse::<u64>().ok()?;
        }
    }
    Some(total)
}

fn children_of(pid: i32) -> Vec<i32> {
    let mut out = Vec::new();
    if let Ok(rd) = fs::read_dir("/proc") {
        for e in rd.flatten() {
            let Ok(p) = e.file_name().to_string_lossy().parse::<i32>() else {
                continue;
            };
            if let Ok(stat) = fs::read_to_string(format!("/proc/{p}/stat")) {
                let after = stat.rsplit_once(')').map(|x| x.1).unwrap_or("");
                let ppid: i32 = after
                    .split_whitespace()
                    .nth(1)
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                if ppid == pid {
                    out.push(p);
                }
            }
        }
    }
    out
}

fn cmdline_has(pid: i32, needle: &str) -> bool {
    fs::read(format!("/proc/{pid}/cmdline"))
        .map(|c| c.split(|&b| b == 0).any(|a| a == needle.as_bytes()))
        .unwrap_or(false)
}

fn alive(pid: i32) -> bool {
    // Zombies count as gone.
    fs::read_to_string(format!("/proc/{pid}/stat"))
        .map(|s| {
            !s.rsplit_once(')')
                .map(|x| x.1.trim_start().starts_with('Z'))
                .unwrap_or(true)
        })
        .unwrap_or(false)
}

struct Guard {
    root: PathBuf,
    display: u32,
    daemon: Option<Child>,
    daemon_env: Vec<(String, String)>,
}

impl Drop for Guard {
    fn drop(&mut self) {
        if let Some(mut d) = self.daemon.take() {
            let _ = d.kill();
            let _ = d.wait();
        }
        // Belt and braces: every process this test could have created, by verified PID only.
        if let Some(x) = xvfb_pid(self.display) {
            unsafe { libc::kill(x, libc::SIGKILL) };
        }
        for prefix in ["session-", "greeter-"] {
            for n in 1..20 {
                let p = self.root.join(format!("{prefix}{n}.info"));
                if let Some(pid) = fs::read_to_string(&p).ok().and_then(|s| {
                    s.lines()
                        .find_map(|l| l.strip_prefix("pid=").and_then(|v| v.parse::<i32>().ok()))
                }) {
                    if cmdline_has(pid, "stub_entry") {
                        unsafe { libc::kill(pid, libc::SIGKILL) };
                    }
                }
            }
        }
        if std::thread::panicking() {
            eprintln!(
                "---- daemon log ----\n{}\n---- files ----\n{:?}",
                fs::read_to_string(self.root.join("daemon.log")).unwrap_or_default(),
                fs::read_dir(&self.root)
                    .map(|r| r.flatten().map(|e| e.file_name()).collect::<Vec<_>>())
                    .unwrap_or_default()
            );
        }
        let _ = fs::remove_file(format!("/tmp/.X{}-lock", self.display));
        let _ = fs::remove_file(format!("/tmp/.X11-unix/X{}", self.display));
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn write_exec(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// Build the fake root (passwd, config, stub greeter/session, xsession) on `display`, plant
/// stale artifacts for it, and start the daemon.
fn setup(tag: &str, display: u32, greeter_plan: &str, session_plan: &str) -> Guard {
    setup_with_env(tag, display, greeter_plan, session_plan, &[])
}

fn setup_with_env(
    tag: &str,
    display: u32,
    greeter_plan: &str,
    session_plan: &str,
    daemon_env: &[(&str, &str)],
) -> Guard {
    let root = std::env::temp_dir().join(format!("nfua-dm-sbx-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let mut guard = Guard {
        root: root.clone(),
        display,
        daemon: None,
        daemon_env: daemon_env
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
    };
    let uid = unsafe { libc::getuid() };
    let gid = unsafe { libc::getgid() };
    let me = std::env::current_exe().unwrap();
    for d in [
        "etc/nfua-dm",
        "usr/share/xsessions",
        "home/tester",
        "greeter-home",
        "run",
    ] {
        fs::create_dir_all(root.join(d)).unwrap();
    }
    fs::write(
        root.join("etc/passwd"),
        format!(
            "_nfua-dm:x:{uid}:{gid}:Greeter:{g}:/usr/sbin/nologin\ntester:x:{uid}:{gid}:Tester:{h}:/bin/sh\n",
            g = root.join("greeter-home").display(),
            h = root.join("home/tester").display(),
        ),
    )
    .unwrap();
    let stub = |role: &str| {
        format!(
            "#!/bin/sh\n{ROLE_ENV}={role} {ROOT_ENV}='{}' exec '{}' --exact stub_entry --nocapture --test-threads=1 -q\n",
            root.display(),
            me.display()
        )
    };
    write_exec(&root.join("greeter.sh"), &stub("greeter"));
    write_exec(&root.join("session.sh"), &stub("session"));
    // Never the host's /etc/X11/Xsession (it would touch the real user manager).
    write_exec(
        &root.join("wrapper.sh"),
        "#!/bin/sh\nexec /bin/sh -c \"$1\"\n",
    );
    fs::write(
        root.join("usr/share/xsessions/stub.desktop"),
        format!(
            "[Desktop Entry]\nName=Stub\nExec={}\n",
            root.join("session.sh").display()
        ),
    )
    .unwrap();
    fs::write(
        root.join("etc/nfua-dm/nfua-dm.conf"),
        format!(
            "[Seat:*]\nxserver-command=/usr/bin/Xvfb -screen 0 1024x768x24\nminimum-display-number={display}\n\
             display-exact=true\ngreeter-command={}\ngreeter-user=_nfua-dm\nuser-session=stub\nsession-wrapper={}\n",
            root.join("greeter.sh").display(),
            root.join("wrapper.sh").display()
        ),
    )
    .unwrap();
    fs::write(root.join("greeter-plan"), greeter_plan).unwrap();
    fs::write(root.join("session-plan"), session_plan).unwrap();

    // Stale artifacts from a "crashed" server on our display: dead-pid lock + refusing socket.
    fs::write(
        format!("/tmp/.X{display}-lock"),
        format!("{:>10}\n", dead_pid()),
    )
    .unwrap();
    drop(UnixListener::bind(format!("/tmp/.X11-unix/X{display}")).unwrap());

    start_daemon(&mut guard);
    guard
}

fn start_daemon(guard: &mut Guard) -> i32 {
    let root = guard.root.clone();
    let log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(root.join("daemon.log"))
        .unwrap();
    let daemon = Command::new(env!("CARGO_BIN_EXE_nfua-dm"))
        .args(["--sandbox", "--config-root"])
        .arg(&root)
        .env("NFUA_DM_SANDBOX_PASSWORD", PASSWORD)
        .envs(guard.daemon_env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log)
        .spawn()
        .unwrap();
    let dpid = daemon.id() as i32;
    guard.daemon = Some(daemon);
    dpid
}

#[test]
fn test_sandbox_daemon_full_lifecycle() {
    if std::env::var(ROLE_ENV).is_ok() || !Path::new("/usr/bin/Xvfb").is_file() {
        return;
    }
    let Some(display) = pick_display(180..190) else {
        eprintln!("no free display in :180..:189; skipping");
        return;
    };
    // greeter 1 EOFs; 2-4 log in and the sessions log out (3 cycles); 5 logs in and holds
    // (X killed under the session); 6 hangs (X killed under the greeter); 7 logs in and holds
    // (idle measurement, then SIGTERM).
    let mut guard = setup(
        "life",
        display,
        "exit\nlogin\nlogin\nlogin\nlogin\nhang\nlogin\n",
        "logout\nlogout\nlogout\nhold\nhold\n",
    );
    let root = guard.root.clone();
    let dpid = guard.daemon.as_ref().unwrap().id() as i32;
    let log_text = || fs::read_to_string(root.join("daemon.log")).unwrap_or_default();
    let info = |name: &str| fs::read_to_string(root.join(name)).unwrap_or_default();
    let long = Duration::from_secs(20);

    // 1+2: reclaimed :display exactly, greeter 1 EOF, greeter 2 appears after backoff.
    wait_for("greeter 1", long, || root.join("greeter-1.info").exists());
    assert!(
        info("greeter-1.info").contains(&format!("display=:{display}\n")),
        "{}",
        log_text()
    );
    assert!(
        info("greeter-1.info").contains("x_ok=true"),
        "greeter cookie rejected"
    );
    assert!(
        info("greeter-1.info").contains("SigBlk:\t0000000000000000"),
        "greeter inherited blocked signals"
    );
    assert!(log_text().contains(&format!("reclaimed stale X lock/socket for :{display}")));

    // 3: three login -> logout cycles.
    for cycle in 1..=3u32 {
        let g = cycle + 1;
        wait_for(&format!("greeter {g} login"), long, || {
            root.join(format!("greeter-{g}.done")).exists()
        });
        wait_for(&format!("session {cycle}"), long, || {
            root.join(format!("session-{cycle}.info")).exists()
        });
        let s = info(&format!("session-{cycle}.info"));
        assert!(
            s.contains(&format!("DISPLAY=:{display}\n")),
            "session drifted off :{display}: {s}"
        );
        assert!(s.contains("x_ok=true"), "session cookie rejected: {s}");
        assert!(s.contains("XDG_SESSION_CLASS=user"));
        assert!(
            s.contains("sigblk=0000000000000000\n"),
            "session inherited blocked signals: {s}"
        );
        assert!(s.contains("USER=tester"));
        assert!(
            s.contains("home_xauth=true"),
            "~/.Xauthority not merged: {s}"
        );
        assert!(s.contains(&format!(
            "XAUTHORITY={}",
            root.join("run/nfua-dm/user-auth-").display()
        )));
        // The daemon zeroed only its own soft core limit; the session has the original back.
        assert!(
            s.contains(&format!("core={}\n", core_limit())),
            "session core limit differs from the daemon's original: {s}"
        );
    }
    // Every cycle used a fresh worker that fully exited (no worker left between sessions).
    wait_for("3 clean logouts", long, || {
        log_text()
            .matches("ended: Exited { code: 0, signal: 0 }")
            .count()
            >= 3
    });

    // 4: session 4 holds; kill its X server -> session torn down -> greeter 6.
    wait_for("session 4", long, || root.join("session-4.info").exists());
    let s4_pid: i32 = info("session-4.info")
        .lines()
        .find_map(|l| l.strip_prefix("pid=").and_then(|v| v.parse().ok()))
        .unwrap();
    let x = xvfb_pid(display).expect("session X server");
    unsafe { libc::kill(x, libc::SIGKILL) };
    wait_for("session 4 torn down after X death", long, || !alive(s4_pid));
    wait_for("greeter 6", long, || root.join("greeter-6.info").exists());
    assert!(log_text().contains("XServerDied"), "{}", log_text());
    assert!(info("greeter-6.info").contains(&format!("display=:{display}\n")));

    // 5: greeter 6 hangs; kill its X server -> recovery -> greeter 7 on the same display.
    // While it is up, the boot guard's "login screen is up" marker names greeter 6.
    let pid_in = |text: String| -> Option<i32> {
        text.lines().find_map(|l| l.strip_prefix("pid=").and_then(|v| v.trim().parse().ok()))
    };
    let g6_pid = pid_in(info("greeter-6.info")).expect("greeter 6 pid");
    let marker = root.join("run/nfua-dm/greeter-ready");
    wait_for("greeter-ready marker for greeter 6", long, || {
        pid_in(fs::read_to_string(&marker).unwrap_or_default()) == Some(g6_pid)
    });
    let x2 = loop {
        if let Some(p) = xvfb_pid(display) {
            if p != x {
                break p;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    unsafe { libc::kill(x2, libc::SIGKILL) };
    wait_for("greeter 7", long, || root.join("greeter-7.info").exists());
    assert!(info("greeter-7.info").contains(&format!("display=:{display}\n")));
    // The greeter of the dead X server is gone (never left spinning) and the dead server reaped.
    wait_for("greeter 6 gone after its X server died", long, || !alive(g6_pid));
    // Reaped, not left as a zombie of the daemon.
    wait_for("the killed X server reaped", long, || !Path::new(&format!("/proc/{x2}")).exists());
    wait_for("greeter-ready marker moved to greeter 7", long, || {
        pid_in(fs::read_to_string(&marker).unwrap_or_default()) != Some(g6_pid)
    });
    assert!(
        log_text().contains("X server exited while the greeter was shown"),
        "{}",
        log_text()
    );

    // 6: session 5 holds -> zero idle wakeups for the daemon and its session worker.
    wait_for("session 5", long, || root.join("session-5.info").exists());
    std::thread::sleep(Duration::from_millis(500));
    let worker = children_of(dpid)
        .into_iter()
        .find(|&p| cmdline_has(p, "--session-worker"))
        .expect("session worker is a child of the daemon");
    let (d0, w0) = (ctx_switches(dpid).unwrap(), ctx_switches(worker).unwrap());
    std::thread::sleep(Duration::from_secs(3));
    let (d1, w1) = (ctx_switches(dpid).unwrap(), ctx_switches(worker).unwrap());
    assert_eq!(
        d1 - d0,
        0,
        "daemon woke up {} times in 3 s while idle",
        d1 - d0
    );
    assert_eq!(
        w1 - w0,
        0,
        "session worker woke up {} times in 3 s while idle",
        w1 - w0
    );

    // 7: SIGTERM -> clean exit, nothing left behind.
    let s5_pid: i32 = info("session-5.info")
        .lines()
        .find_map(|l| l.strip_prefix("pid=").and_then(|v| v.parse().ok()))
        .unwrap();
    let x3 = xvfb_pid(display).expect("X server for session 5");
    let mut daemon = guard.daemon.take().unwrap();
    unsafe { libc::kill(dpid, libc::SIGTERM) };
    let t0 = Instant::now();
    let status = loop {
        if let Some(st) = daemon.try_wait().unwrap() {
            break st;
        }
        assert!(
            t0.elapsed() < Duration::from_secs(20),
            "daemon did not exit on SIGTERM"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success(), "daemon exit: {status}\n{}", log_text());
    assert!(!alive(worker), "session worker survived");
    assert!(!alive(s5_pid), "session survived");
    assert!(!alive(x3), "X server survived");
    assert!(
        !Path::new(&format!("/tmp/.X{display}-lock")).exists(),
        "lockfile left behind"
    );
    let leftovers: Vec<_> = fs::read_dir(root.join("run/nfua-dm"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name())
        .collect();
    assert!(
        leftovers.is_empty(),
        "cookie files left behind: {leftovers:?}"
    );
    assert!(log_text().contains("Stopped"), "{}", log_text());
}

/// `SIGKILL` the daemon (no cleanup code runs) during a session and during a greeter: the
/// session worker (`PR_SET_PDEATHSIG`) ends the session and closes PAM, the X server and the
/// greeter die with it, and a fresh daemon reclaims the same display (stale lock left by the
/// SIGKILLed X server) without drifting.
#[test]
fn test_sandbox_daemon_sigkill_leaves_no_orphans() {
    if std::env::var(ROLE_ENV).is_ok() || !Path::new("/usr/bin/Xvfb").is_file() {
        return;
    }
    let Some(display) = pick_display(190..200) else {
        eprintln!("no free display in :190..:199; skipping");
        return;
    };
    let mut guard = setup("kill", display, "login\nhang\nlogin\n", "hold\nhold\n");
    let root = guard.root.clone();
    let info = |name: &str| fs::read_to_string(root.join(name)).unwrap_or_default();
    let pid_in = |name: &str| -> i32 {
        info(name)
            .lines()
            .find_map(|l| l.strip_prefix("pid=").and_then(|v| v.parse().ok()))
            .unwrap()
    };
    let long = Duration::from_secs(20);

    // Daemon #1: SIGKILL while a session runs.
    wait_for("session 1", long, || root.join("session-1.info").exists());
    let d1 = guard.daemon.as_ref().unwrap().id() as i32;
    let worker = children_of(d1)
        .into_iter()
        .find(|&p| cmdline_has(p, "--session-worker"))
        .expect("session worker");
    let x1 = xvfb_pid(display).expect("X server 1");
    let s1 = pid_in("session-1.info");
    let mut d = guard.daemon.take().unwrap();
    d.kill().unwrap();
    d.wait().unwrap();
    wait_for("worker gone", long, || !alive(worker));
    wait_for("session gone", long, || !alive(s1));
    wait_for("X server gone", long, || !alive(x1));

    // Daemon #2: reclaims :display (the SIGKILLed server could not unlink its lock), then is
    // SIGKILLed while the greeter is up.
    start_daemon(&mut guard);
    wait_for("greeter 2", long, || root.join("greeter-2.info").exists());
    assert!(info("greeter-2.info").contains(&format!("display=:{display}\n")));
    let g2 = pid_in("greeter-2.info");
    let x2 = xvfb_pid(display).expect("X server 2");
    let mut d = guard.daemon.take().unwrap();
    d.kill().unwrap();
    d.wait().unwrap();
    wait_for("greeter gone", long, || !alive(g2));
    wait_for("X server 2 gone", long, || !alive(x2));

    // Daemon #3 recovers again on the same display and a login still works.
    start_daemon(&mut guard);
    wait_for("session 2", long, || root.join("session-2.info").exists());
    assert!(info("session-2.info").contains(&format!("DISPLAY=:{display}\n")));
    assert!(info("session-2.info").contains("x_ok=true"));
}

/// A PAM module that asks a question during `pam_open_session` (after the greeter has gone)
/// gets a conversation error at once: the session fails cleanly and a fresh greeter comes up,
/// instead of the worker waiting forever on a reply nobody can send.
#[test]
fn test_sandbox_post_greeter_prompt_is_refused_not_hung() {
    if std::env::var(ROLE_ENV).is_ok() || !Path::new("/usr/bin/Xvfb").is_file() {
        return;
    }
    let Some(display) = pick_display(170..180) else {
        eprintln!("no free display in :170..:179; skipping");
        return;
    };
    let guard = setup_with_env(
        "sprompt",
        display,
        "login\nhang\n",
        "hold\n",
        &[("NFUA_DM_SANDBOX_SESSION_PROMPT", "1")],
    );
    let root = guard.root.clone();
    let log_text = || fs::read_to_string(root.join("daemon.log")).unwrap_or_default();
    let long = Duration::from_secs(20);
    wait_for("greeter 1 login", long, || root.join("greeter-1.done").exists());
    let t0 = Instant::now();
    wait_for("greeter 2 after the refused prompt", long, || {
        root.join("greeter-2.info").exists()
    });
    assert!(
        t0.elapsed() < Duration::from_secs(10),
        "recovery took {:?} (no hang on the prompt)",
        t0.elapsed()
    );
    let log = log_text();
    assert!(log.contains("refusing a PAM prompt after authentication"), "{log}");
    assert!(log.contains("ended: Failed("), "{log}");
    assert!(!root.join("session-1.info").exists(), "no session may start");
}
