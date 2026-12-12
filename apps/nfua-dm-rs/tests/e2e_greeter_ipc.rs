//! Live Unix `socketpair` end-to-end integration tests between `nfua-dm`'s IPC server
//! (`serve_greeter_ipc` + `MockAuthenticator` + `MockPower`) and `nfua-greeter-rs`'s real
//! `NfuaDmBackend`!
//!
//! Exercises:
//! 1. `Connect` + hints + `ListUsers` + `ListSessions` + `CanPower` + `Power`
//! 2. Interactive `Prompt` + wrong password rejection + error message + retry with right password
//! 3. `CancelAuth` mid-prompt without wedging PAM worker
//! 4. Manual username login (`authenticate(None)` -> `"login:"` text prompt -> `"Password:"` secret prompt)
//! 5. Autologin timer expiration -> `AuthenticateAutologin` -> `StartSession`

use std::os::fd::IntoRawFd;
use std::os::unix::net::UnixStream;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use nfua_dm_rs::config::DmConfig;
use nfua_dm_rs::ipc_server::{serve_greeter_ipc, GreeterContext, GreeterOutcome};
use nfua_dm_rs::pam::MockAuthenticator;
use nfua_dm_rs::power::{MockPower, PowerCaps};
use nfua_dm_rs::users::{DmUser, XSession};
use nfua_greeter_rs::ldm::{GreeterBackend, LdmEvent, NfuaDmBackend, PowerAction, SecretBuf};

fn sample_users() -> Vec<DmUser> {
    vec![
        DmUser {
            name: "alice".into(),
            display_name: "Alice".into(),
            uid: 1000,
            gid: 1000,
            home: "/home/alice".into(),
            shell: "/bin/bash".into(),
            image: "/var/lib/AccountsService/icons/alice".into(),
            session: "nfua-rust".into(),
            logged_in: false,
            login_time: 1700001000,
        },
        DmUser {
            name: "bob".into(),
            display_name: "Bob".into(),
            uid: 1001,
            gid: 1001,
            home: "/home/bob".into(),
            shell: "/bin/zsh".into(),
            image: String::new(),
            session: "other-desktop".into(),
            logged_in: true,
            login_time: 1700002000,
        },
    ]
}

fn sample_sessions() -> Vec<XSession> {
    vec![
        XSession {
            key: "nfua-rust".into(),
            name: "NFUA OS (Pure Rust)".into(),
            exec: "/usr/bin/nfua-sessiond --start".into(),
            try_exec: String::new(),
            desktop_names: "NFUA".into(),
        },
        XSession {
            key: "other-desktop".into(),
            name: "Other Desktop".into(),
            exec: "other-session".into(),
            try_exec: String::new(),
            desktop_names: "OTHER".into(),
        },
    ]
}

/// Wait up to 2 seconds for the backend to deliver at least one event matching `pred`.
fn wait_events(backend: &mut NfuaDmBackend, mut pred: impl FnMut(&[LdmEvent]) -> bool) -> Vec<LdmEvent> {
    let mut collected = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        collected.extend(backend.pump_events());
        if pred(&collected) {
            return collected;
        }
        if let Some((mut pfds, timeout)) = backend.poll_prepare() {
            if !pfds.is_empty() {
                let wait = if timeout < 0 { 50 } else { timeout.min(50) };
                unsafe {
                    libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, wait);
                }
                backend.poll_finish(&mut pfds);
            }
        }
    }
    collected
}

fn secret_of(pw: &str) -> SecretBuf {
    let mut sb = SecretBuf::new();
    for ch in pw.chars() {
        sb.push_char(ch);
    }
    sb
}

#[test]
fn test_e2e_prompt_wrong_password_cancel_and_login_session_start() {
    let (srv, cli) = UnixStream::pair().expect("socketpair");
    let srv_fd = srv.into_raw_fd();
    let cli_fd = cli.into_raw_fd();

    let server = std::thread::spawn(move || {
        let cfg = DmConfig {
            user_session: "nfua-rust".into(),
            greeter_show_manual_login: true,
            ..Default::default()
        };
        let auth = MockAuthenticator {
            valid_password: "correct-horse".into(),
            autologin_user: "alice".into(),
        };
        let power = MockPower {
            caps: PowerCaps {
                suspend: true,
                shutdown: true,
                restart: false,
            },
            allow_execute: false,
            auth_refused: true,
        };
        let stop = AtomicBool::new(false);
        let ctx = GreeterContext {
            cfg: &cfg,
            users: sample_users(),
            sessions: sample_sessions(),
            auth: &auth,
            power: &power,
            stop_flag: &stop,
            allow_autologin_timer: false,
            signals: None,
            watch: Vec::new(),
        };
        let res = serve_greeter_ipc(srv_fd, &ctx);
        unsafe {
            libc::close(srv_fd);
        }
        res
    });

    let mut backend = NfuaDmBackend::from_fd(cli_fd).unwrap();

    // 1. Connect, hints, users, login_times, sessions, power capabilities
    let hints = backend.connect(false).unwrap();
    assert_eq!(hints.default_session, "nfua-rust");
    assert!(hints.show_manual_login);
    let users = backend.users();
    assert_eq!(users.len(), 2);
    assert_eq!(users[0].name, "alice");
    assert_eq!(users[1].name, "bob");
    assert!(users[1].logged_in);
    let times = backend.login_times(&["alice".into(), "bob".into()]);
    assert_eq!(times.get("bob"), Some(&1700002000));
    let sessions = backend.sessions();
    assert_eq!(sessions.len(), 2);
    assert_eq!(sessions[0].key, "nfua-rust");
    assert!(backend.can_power(PowerAction::Suspend));
    assert!(backend.can_power(PowerAction::Shutdown));
    assert!(!backend.can_power(PowerAction::Restart));

    // Power action refused error propagates `auth_refused = true`
    let perr = backend.do_power(PowerAction::Shutdown).unwrap_err();
    assert!(perr.auth_refused);

    // 2. Wrong password attempt
    backend.authenticate(Some("alice")).unwrap();
    assert!(backend.in_authentication());
    let evs = wait_events(&mut backend, |e| {
        e.iter().any(|x| matches!(x, LdmEvent::Prompt { secret: true, .. }))
    });
    assert!(evs
        .iter()
        .any(|x| matches!(x, LdmEvent::Prompt { text, secret: true } if text == "Password:")));

    let mut bad_pw = secret_of("wrong-pass");
    backend.respond_secret(&mut bad_pw).unwrap();
    assert!(bad_pw.is_empty(), "secret buffer wiped after respond_secret");

    let evs = wait_events(&mut backend, |e| {
        e.iter().any(|x| matches!(x, LdmEvent::AuthComplete))
    });
    assert!(evs
        .iter()
        .any(|x| matches!(x, LdmEvent::Message { is_error: true, .. })));
    assert!(!backend.is_authenticated());
    assert!(!backend.in_authentication());

    // 3. Cancel authentication mid-prompt
    backend.authenticate(Some("alice")).unwrap();
    let _ = wait_events(&mut backend, |e| {
        e.iter().any(|x| matches!(x, LdmEvent::Prompt { .. }))
    });
    backend.cancel_authentication().unwrap();
    assert!(!backend.in_authentication());
    assert!(!backend.is_authenticated());

    // 4. Manual login (`authenticate(None)` -> username prompt -> password prompt -> success)
    backend.authenticate(None).unwrap();
    let evs = wait_events(&mut backend, |e| {
        e.iter().any(|x| matches!(x, LdmEvent::Prompt { secret: false, .. }))
    });
    assert!(evs
        .iter()
        .any(|x| matches!(x, LdmEvent::Prompt { secret: false, .. })));

    backend.respond_text("bob").unwrap();
    let evs = wait_events(&mut backend, |e| {
        e.iter().any(|x| matches!(x, LdmEvent::Prompt { secret: true, .. }))
    });
    assert!(evs
        .iter()
        .any(|x| matches!(x, LdmEvent::Prompt { secret: true, .. })));

    let mut good_pw = secret_of("correct-horse");
    backend.respond_secret(&mut good_pw).unwrap();
    assert!(good_pw.is_empty());

    let _ = wait_events(&mut backend, |e| {
        e.iter().any(|x| matches!(x, LdmEvent::AuthComplete))
    });
    assert!(backend.is_authenticated());
    assert_eq!(backend.authentication_user(), "bob");

    // 5. Start session -> server returns AuthenticatedSession
    backend.start_session(Some("nfua-rust")).unwrap();
    drop(backend);

    let outcome = server.join().unwrap().unwrap();
    match outcome {
        GreeterOutcome::StartSession(sess) => {
            assert_eq!(sess.username, "bob");
            assert_eq!(sess.session_key, "nfua-rust");
            assert_eq!(sess.handle.username(), "bob");
        }
        other => panic!("expected StartSession, got {other:?}"),
    }
}

#[test]
fn test_e2e_autologin_timer_and_session_start() {
    let (srv, cli) = UnixStream::pair().expect("socketpair");
    let srv_fd = srv.into_raw_fd();
    let cli_fd = cli.into_raw_fd();

    let server = std::thread::spawn(move || {
        let cfg = DmConfig {
            user_session: "nfua-rust".into(),
            autologin_user: "alice".into(),
            autologin_user_timeout: 1,
            ..Default::default()
        }; // 1 second timer
        let auth = MockAuthenticator {
            valid_password: "unused".into(),
            autologin_user: "alice".into(),
        };
        let power = MockPower::default();
        let stop = AtomicBool::new(false);
        let ctx = GreeterContext {
            cfg: &cfg,
            users: sample_users(),
            sessions: sample_sessions(),
            auth: &auth,
            power: &power,
            stop_flag: &stop,
            allow_autologin_timer: true,
            signals: None,
            watch: Vec::new(),
        };
        let res = serve_greeter_ipc(srv_fd, &ctx);
        unsafe {
            libc::close(srv_fd);
        }
        res
    });

    let mut backend = NfuaDmBackend::from_fd(cli_fd).unwrap();
    let hints = backend.connect(false).unwrap();
    assert_eq!(hints.autologin_user, "alice");
    assert_eq!(hints.autologin_timeout, 1);

    // Wait for AutologinExpired event from server
    let evs = wait_events(&mut backend, |e| {
        e.iter().any(|x| matches!(x, LdmEvent::AutologinExpired))
    });
    assert!(evs.iter().any(|x| matches!(x, LdmEvent::AutologinExpired)));

    // Trigger non-interactive autologin authentication
    backend.authenticate_autologin().unwrap();
    let _ = wait_events(&mut backend, |e| {
        e.iter().any(|x| matches!(x, LdmEvent::AuthComplete))
    });
    assert!(backend.is_authenticated());
    assert_eq!(backend.authentication_user(), "alice");

    // Start session with None (falls back to user's AccountsService session `nfua-rust`)
    backend.start_session(None).unwrap();
    drop(backend);

    let outcome = server.join().unwrap().unwrap();
    match outcome {
        GreeterOutcome::StartSession(sess) => {
            assert_eq!(sess.username, "alice");
            assert_eq!(sess.session_key, "nfua-rust");
        }
        other => panic!("expected StartSession, got {other:?}"),
    }
}

#[test]
fn test_e2e_autologin_refused_after_logout_cancel_manual_and_second_attempt() {
    // Case A: After logout (`allow_autologin_timer = false`), AuthenticateAutologin MUST be refused
    // even when `cfg.autologin_user` is configured!
    {
        let (srv, cli) = UnixStream::pair().expect("socketpair");
        let srv_fd = srv.into_raw_fd();
        let cli_fd = cli.into_raw_fd();
        let server = std::thread::spawn(move || {
            let cfg = DmConfig {
                user_session: "nfua-rust".into(),
                autologin_user: "alice".into(),
                autologin_user_timeout: 5,
                ..Default::default()
            };
            let auth = MockAuthenticator {
                valid_password: "secret".into(),
                autologin_user: "alice".into(),
            };
            let power = MockPower::default();
            let stop = AtomicBool::new(false);
            let ctx = GreeterContext {
                cfg: &cfg,
                users: sample_users(),
                sessions: sample_sessions(),
                auth: &auth,
                power: &power,
                stop_flag: &stop,
                allow_autologin_timer: false,
                signals: None,
                watch: Vec::new(),
            };
            let res = serve_greeter_ipc(srv_fd, &ctx);
            unsafe { libc::close(srv_fd); }
            res
        });

        let mut backend = NfuaDmBackend::from_fd(cli_fd).unwrap();
        let hints = backend.connect(false).unwrap();
        assert_eq!(hints.autologin_user, "");
        assert_eq!(hints.autologin_timeout, 0);
        let err = backend.authenticate_autologin().unwrap_err();
        assert!(err.auth_refused);
        assert!(!backend.is_authenticated());
        drop(backend);
        assert!(matches!(
            server.join().unwrap().unwrap(),
            GreeterOutcome::Disconnected
        ));
    }

    // Case B: After CancelAutologin, AuthenticateAutologin MUST be refused!
    {
        let (srv, cli) = UnixStream::pair().expect("socketpair");
        let srv_fd = srv.into_raw_fd();
        let cli_fd = cli.into_raw_fd();
        let server = std::thread::spawn(move || {
            let cfg = DmConfig {
                user_session: "nfua-rust".into(),
                autologin_user: "alice".into(),
                autologin_user_timeout: 30,
                ..Default::default()
            };
            let auth = MockAuthenticator {
                valid_password: "secret".into(),
                autologin_user: "alice".into(),
            };
            let power = MockPower::default();
            let stop = AtomicBool::new(false);
            let ctx = GreeterContext {
                cfg: &cfg,
                users: sample_users(),
                sessions: sample_sessions(),
                auth: &auth,
                power: &power,
                stop_flag: &stop,
                allow_autologin_timer: true,
                signals: None,
                watch: Vec::new(),
            };
            let res = serve_greeter_ipc(srv_fd, &ctx);
            unsafe { libc::close(srv_fd); }
            res
        });

        let mut backend = NfuaDmBackend::from_fd(cli_fd).unwrap();
        let _ = backend.connect(false).unwrap();
        backend.cancel_autologin();
        let err = backend.authenticate_autologin().unwrap_err();
        assert!(err.auth_refused);
        drop(backend);
        assert!(matches!(
            server.join().unwrap().unwrap(),
            GreeterOutcome::Disconnected
        ));
    }

    // Case C: After manual Authenticate, AuthenticateAutologin MUST be refused!
    {
        let (srv, cli) = UnixStream::pair().expect("socketpair");
        let srv_fd = srv.into_raw_fd();
        let cli_fd = cli.into_raw_fd();
        let server = std::thread::spawn(move || {
            let cfg = DmConfig {
                user_session: "nfua-rust".into(),
                autologin_user: "alice".into(),
                autologin_user_timeout: 30,
                ..Default::default()
            };
            let auth = MockAuthenticator {
                valid_password: "secret".into(),
                autologin_user: "alice".into(),
            };
            let power = MockPower::default();
            let stop = AtomicBool::new(false);
            let ctx = GreeterContext {
                cfg: &cfg,
                users: sample_users(),
                sessions: sample_sessions(),
                auth: &auth,
                power: &power,
                stop_flag: &stop,
                allow_autologin_timer: true,
                signals: None,
                watch: Vec::new(),
            };
            let res = serve_greeter_ipc(srv_fd, &ctx);
            unsafe { libc::close(srv_fd); }
            res
        });

        let mut backend = NfuaDmBackend::from_fd(cli_fd).unwrap();
        let _ = backend.connect(false).unwrap();
        backend.authenticate(Some("bob")).unwrap();
        let _ = wait_events(&mut backend, |e| {
            e.iter().any(|x| matches!(x, LdmEvent::Prompt { .. }))
        });
        backend.cancel_authentication().unwrap();
        let err = backend.authenticate_autologin().unwrap_err();
        assert!(err.auth_refused);
        drop(backend);
        assert!(matches!(
            server.join().unwrap().unwrap(),
            GreeterOutcome::Disconnected
        ));
    }

    // Case D: One-shot gate — second AuthenticateAutologin attempt MUST be refused!
    {
        let (srv, cli) = UnixStream::pair().expect("socketpair");
        let srv_fd = srv.into_raw_fd();
        let cli_fd = cli.into_raw_fd();
        let server = std::thread::spawn(move || {
            let cfg = DmConfig {
                user_session: "nfua-rust".into(),
                autologin_user: "alice".into(),
                autologin_user_timeout: 1,
                ..Default::default()
            };
            let auth = MockAuthenticator {
                valid_password: "secret".into(),
                autologin_user: "alice".into(),
            };
            let power = MockPower::default();
            let stop = AtomicBool::new(false);
            let ctx = GreeterContext {
                cfg: &cfg,
                users: sample_users(),
                sessions: sample_sessions(),
                auth: &auth,
                power: &power,
                stop_flag: &stop,
                allow_autologin_timer: true,
                signals: None,
                watch: Vec::new(),
            };
            let res = serve_greeter_ipc(srv_fd, &ctx);
            unsafe { libc::close(srv_fd); }
            res
        });

        let mut backend = NfuaDmBackend::from_fd(cli_fd).unwrap();
        let _ = backend.connect(false).unwrap();
        backend.authenticate_autologin().unwrap();
        let _ = wait_events(&mut backend, |e| {
            e.iter().any(|x| matches!(x, LdmEvent::AuthComplete))
        });
        backend.cancel_authentication().unwrap();
        let err = backend.authenticate_autologin().unwrap_err();
        assert!(err.auth_refused);
        drop(backend);
        assert!(matches!(
            server.join().unwrap().unwrap(),
            GreeterOutcome::Disconnected
        ));
    }
}

#[test]
fn test_e2e_embedded_nul_password_rejected_both_sides() {
    let (srv, cli) = UnixStream::pair().expect("socketpair");
    let srv_fd = srv.into_raw_fd();
    let cli_fd = cli.into_raw_fd();

    let server = std::thread::spawn(move || {
        let cfg = DmConfig {
            user_session: "nfua-rust".into(),
            ..Default::default()
        };
        let auth = MockAuthenticator {
            valid_password: "secret".into(),
            autologin_user: String::new(),
        };
        let power = MockPower::default();
        let stop = AtomicBool::new(false);
        let ctx = GreeterContext {
            cfg: &cfg,
            users: sample_users(),
            sessions: sample_sessions(),
            auth: &auth,
            power: &power,
            stop_flag: &stop,
            allow_autologin_timer: false,
            signals: None,
            watch: Vec::new(),
        };
        let res = serve_greeter_ipc(srv_fd, &ctx);
        unsafe { libc::close(srv_fd); }
        res
    });

    // 1. Client-side `NfuaDmBackend::respond_secret` rejects embedded NUL and wipes SecretBuf
    let mut backend = NfuaDmBackend::from_fd(cli_fd).unwrap();
    let _ = backend.connect(false).unwrap();
    backend.authenticate(Some("alice")).unwrap();
    let _ = wait_events(&mut backend, |e| {
        e.iter().any(|x| matches!(x, LdmEvent::Prompt { secret: true, .. }))
    });
    let mut nul_pw = secret_of("sec\0ret");
    assert!(backend.respond_secret(&mut nul_pw).is_err());
    assert!(nul_pw.is_empty(), "secret buffer must still be wiped on NUL error");
    drop(backend);
    assert!(matches!(
        server.join().unwrap().unwrap(),
        GreeterOutcome::Disconnected
    ));

    // 2. Server-side `serve_greeter_ipc` independently rejects a raw JSON frame containing `\u0000`
    let (srv2, mut cli2) = UnixStream::pair().expect("socketpair");
    let srv2_fd = srv2.into_raw_fd();
    let server2 = std::thread::spawn(move || {
        let cfg = DmConfig::default();
        let auth = MockAuthenticator {
            valid_password: "secret".into(),
            autologin_user: String::new(),
        };
        let power = MockPower::default();
        let stop = AtomicBool::new(false);
        let ctx = GreeterContext {
            cfg: &cfg,
            users: sample_users(),
            sessions: sample_sessions(),
            auth: &auth,
            power: &power,
            stop_flag: &stop,
            allow_autologin_timer: false,
            signals: None,
            watch: Vec::new(),
        };
        let res = serve_greeter_ipc(srv2_fd, &ctx);
        unsafe { libc::close(srv2_fd); }
        res
    });

    use std::io::{Read, Write};
    fn send_raw(s: &mut UnixStream, body: &[u8]) {
        s.write_all(&(body.len() as u32).to_be_bytes()).unwrap();
        s.write_all(body).unwrap();
    }
    fn recv_json(s: &mut UnixStream) -> serde_json::Value {
        let mut hdr = [0u8; 4];
        s.read_exact(&mut hdr).unwrap();
        let len = u32::from_be_bytes(hdr) as usize;
        let mut buf = vec![0u8; len];
        s.read_exact(&mut buf).unwrap();
        serde_json::from_slice(&buf).unwrap()
    }

    send_raw(&mut cli2, br#"{"type":"authenticate","user":"alice"}"#);
    // Drain ok + prompt (order between ok and prompt event can vary)
    let mut saw_ok = false;
    let mut saw_prompt = false;
    while !(saw_ok && saw_prompt) {
        let v = recv_json(&mut cli2);
        if v["type"] == "ok" {
            saw_ok = true;
        } else if v["type"] == "event" && v["event"] == "prompt" {
            saw_prompt = true;
        }
    }
    send_raw(
        &mut cli2,
        br#"{"type":"respond","response":"sec\u0000ret","secret":true}"#,
    );
    let reply = recv_json(&mut cli2);
    assert_eq!(reply["type"], "error");
    assert!(reply["message"].as_str().unwrap_or("").contains("NUL"));
    drop(cli2);
    assert!(matches!(
        server2.join().unwrap().unwrap(),
        GreeterOutcome::Disconnected
    ));
}

#[test]
fn test_e2e_large_list_users_512k_server_frame() {
    let (srv, cli) = UnixStream::pair().expect("socketpair");
    let srv_fd = srv.into_raw_fd();
    let cli_fd = cli.into_raw_fd();

    let many_users: Vec<DmUser> = (0..800)
        .map(|i| DmUser {
            name: format!("user{i:04}"),
            display_name: format!("Enterprise User {i:04}"),
            uid: 2000 + i,
            gid: 2000 + i,
            home: format!("/home/user{i:04}"),
            shell: "/bin/bash".into(),
            image: format!("/var/lib/AccountsService/icons/user{i:04}"),
            session: "nfua-rust".into(),
            logged_in: false,
            login_time: 1700000000 + i as u64,
        })
        .collect();

    let server = std::thread::spawn(move || {
        let cfg = DmConfig::default();
        let auth = MockAuthenticator {
            valid_password: "secret".into(),
            autologin_user: String::new(),
        };
        let power = MockPower::default();
        let stop = AtomicBool::new(false);
        let ctx = GreeterContext {
            cfg: &cfg,
            users: many_users,
            sessions: sample_sessions(),
            auth: &auth,
            power: &power,
            stop_flag: &stop,
            allow_autologin_timer: false,
            signals: None,
            watch: Vec::new(),
        };
        let res = serve_greeter_ipc(srv_fd, &ctx);
        unsafe { libc::close(srv_fd); }
        res
    });

    let mut backend = NfuaDmBackend::from_fd(cli_fd).unwrap();
    let _ = backend.connect(false).unwrap();
    assert_eq!(backend.users().len(), 800);
    drop(backend);
    assert!(matches!(
        server.join().unwrap().unwrap(),
        GreeterOutcome::Disconnected
    ));
}

/// Raw-frame client for protocol-level checks the high-level backend never produces.
struct Raw {
    s: UnixStream,
    events: Vec<serde_json::Value>,
}

impl Raw {
    fn send(&mut self, v: serde_json::Value) {
        use std::io::Write;
        let body = serde_json::to_vec(&v).unwrap();
        self.s.write_all(&(body.len() as u32).to_be_bytes()).unwrap();
        self.s.write_all(&body).unwrap();
    }
    fn frame(&mut self) -> serde_json::Value {
        use std::io::Read;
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

/// Exactly one reply per outstanding prompt, bound to the attempt: a reply with no prompt
/// waiting, a second reply to the same prompt, and a reply tagged with another attempt's id
/// are all refused, so a greeter can never queue replies toward the PAM worker.
#[test]
fn test_e2e_one_reply_per_outstanding_prompt_bound_to_attempt() {
    let (srv, cli) = UnixStream::pair().expect("socketpair");
    let srv_fd = srv.into_raw_fd();
    let server = std::thread::spawn(move || {
        let cfg = DmConfig {
            user_session: "nfua-rust".into(),
            ..Default::default()
        };
        let auth = MockAuthenticator {
            valid_password: "pw-ok".into(),
            autologin_user: String::new(),
        };
        let power = MockPower::default();
        let stop = AtomicBool::new(false);
        let ctx = GreeterContext {
            cfg: &cfg,
            users: sample_users(),
            sessions: sample_sessions(),
            auth: &auth,
            power: &power,
            stop_flag: &stop,
            allow_autologin_timer: false,
            signals: None,
            watch: Vec::new(),
        };
        let r = serve_greeter_ipc(srv_fd, &ctx);
        unsafe { libc::close(srv_fd) };
        r
    });
    let mut c = Raw { s: cli, events: Vec::new() };
    assert_eq!(c.rpc(serde_json::json!({"type": "connect"}))["type"], "hints");

    // No transaction, no prompt: refused.
    let r = c.rpc(serde_json::json!({"type": "respond", "response": "x", "secret": true}));
    assert_eq!(r["type"], "error");

    // Manual login: "login:" prompt for attempt 41.
    assert_eq!(c.rpc(serde_json::json!({"type": "authenticate", "auth_id": 41}))["type"], "ok");
    let p = c.wait_event("prompt");
    assert_eq!(p["auth_id"], 41);
    // A reply for another attempt is refused and does not consume the prompt.
    let r = c.rpc(serde_json::json!({"type": "respond", "response": "alice", "auth_id": 40}));
    assert_eq!(r["type"], "error", "{r}");
    assert!(r["message"].as_str().unwrap().contains("another authentication attempt"));
    // The right reply is accepted.
    let r = c.rpc(serde_json::json!({"type": "respond", "response": "alice", "auth_id": 41}));
    assert_eq!(r["type"], "ok");
    // The password prompt (the last one) takes exactly one reply: a second reply right after
    // it is refused, whether or not the transaction has completed yet.
    let p = c.wait_event("prompt");
    assert_eq!(p["secret"], true);
    let r = c.rpc(serde_json::json!({"type": "respond", "response": "pw-ok", "secret": true, "auth_id": 41}));
    assert_eq!(r["type"], "ok");
    let r = c.rpc(serde_json::json!({"type": "respond", "response": "spam", "secret": true, "auth_id": 41}));
    assert_eq!(r["type"], "error", "second reply to one prompt must be refused");
    let done = c.wait_event("auth_complete");
    assert_eq!(done["authenticated"], true, "{done}");
    // After completion nothing is outstanding.
    let r = c.rpc(serde_json::json!({"type": "respond", "response": "late", "secret": true}));
    assert_eq!(r["type"], "error");
    drop(c);
    assert!(matches!(server.join().unwrap(), Ok(GreeterOutcome::Disconnected)));
}
