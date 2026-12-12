//! Framed Unix `socketpair` IPC server handling the live greeter connection (`NFUA_DM_FD`).

use std::io;
use std::os::unix::io::RawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};


use crate::config::DmConfig;
use crate::pam::{
    validate_pam_username, AuthSessionHandle, AuthTransaction, Authenticator, ConvEvent, ConvReply,
    WakeFn,
};
use crate::power::PowerBackend;
use crate::supervise::{pfd, poll_fds, ready, Signals};
use crate::protocol::{
    send_server_msg_with_stop, ClientRequest, FrameReader, ServerMessage, WireSession, WireUser,
};
use crate::users::{DmUser, XSession};

/// Authenticated session returned by [`serve_greeter_ipc`] when the greeter calls `StartSession`.
#[derive(Debug)]
pub struct AuthenticatedSession {
    pub username: String,
    pub session_key: String,
    pub handle: Box<dyn AuthSessionHandle>,
}

/// Terminal outcome of one greeter IPC loop.
#[derive(Debug)]
pub enum GreeterOutcome {
    StartSession(AuthenticatedSession),
    Disconnected,
    Stopped,
}

/// Context passed into [`serve_greeter_ipc`].
pub struct GreeterContext<'a> {
    pub cfg: &'a DmConfig,
    pub users: Vec<DmUser>,
    pub sessions: Vec<XSession>,
    pub auth: &'a dyn Authenticator,
    pub power: &'a dyn PowerBackend,
    pub stop_flag: &'a AtomicBool,
    pub allow_autologin_timer: bool,
    /// Daemon signalfd: a terminating signal ends the loop with [`GreeterOutcome::Stopped`].
    /// With `Some`, the loop sleeps with no timeout at all (zero idle wakeups); without it
    /// (in-process tests) it re-checks `stop_flag` every 250 ms.
    pub signals: Option<&'a Signals>,
    /// pidfds that end the loop with [`GreeterOutcome::Disconnected`] when they become readable
    /// (Xorg died, greeter/greeter-worker exited), with a label for the log.
    pub watch: Vec<(RawFd, &'static str)>,
}

struct WakePipe {
    read_fd: RawFd,
    write_fd: RawFd,
}

impl WakePipe {
    fn new() -> io::Result<Self> {
        let mut fds = [-1 as libc::c_int; 2];
        let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            read_fd: fds[0],
            write_fd: fds[1],
        })
    }

    fn notifier(self: &Arc<Self>) -> WakeFn {
        // Hold an Arc<WakePipe> so detached slow PAM workers can never write to a closed/reused FD.
        let pipe = Arc::clone(self);
        Box::new(move || {
            let b = [1u8; 1];
            unsafe {
                let _ = libc::write(pipe.write_fd, b.as_ptr().cast::<libc::c_void>(), 1);
            }
        })
    }

    fn drain(&self) {
        let mut buf = [0u8; 64];
        loop {
            let n = unsafe {
                libc::read(
                    self.read_fd,
                    buf.as_mut_ptr().cast::<libc::c_void>(),
                    buf.len(),
                )
            };
            if n <= 0 {
                break;
            }
        }
    }
}

impl Drop for WakePipe {
    fn drop(&mut self) {
        unsafe {
            if self.read_fd >= 0 {
                libc::close(self.read_fd);
            }
            if self.write_fd >= 0 {
                libc::close(self.write_fd);
            }
        }
    }
}

/// Extras of a real greeter run (none in the in-process tests).
#[derive(Default)]
pub struct GreeterExtras {
    /// Shown on the login screen right after it connects (a full disk, for example).
    pub notice: Option<String>,
    /// Called once the greeter has connected and asked for its hints: the login screen is
    /// really up (the boot-health marker).
    pub on_connect: Option<Box<dyn Fn()>>,
}

/// Run the greeter IPC server over `client_fd` until a session starts, the greeter disconnects,
/// or `stop_flag` is raised.
pub fn serve_greeter_ipc(
    client_fd: RawFd,
    ctx: &GreeterContext<'_>,
) -> io::Result<GreeterOutcome> {
    serve_greeter_ipc_with(client_fd, ctx, &GreeterExtras::default())
}

/// [`serve_greeter_ipc`] with the extras of a real greeter run.
pub fn serve_greeter_ipc_with(
    client_fd: RawFd,
    ctx: &GreeterContext<'_>,
    extras: &GreeterExtras,
) -> io::Result<GreeterOutcome> {
    let mut connected = false;
    let wake_pipe = Arc::new(WakePipe::new()?);
    let mut reader = FrameReader::new();

    let mut active_tx: Option<AuthTransaction> = None;
    let mut active_auth_id: Option<u64> = None;
    // Exactly one reply per prompt the PAM conversation is actually waiting on: a greeter can
    // never queue replies into the worker (which would back up into the daemon).
    let mut prompt_outstanding = false;
    let mut authenticated_handle: Option<Box<dyn AuthSessionHandle>> = None;
    // One-shot server-side autologin gate: starts enabled ONLY when this greeter run is
    // eligible for autologin, and is permanently disarmed on CancelAutologin, Authenticate,
    // or AuthenticateAutologin.
    let mut autologin_allowed = ctx.allow_autologin_timer && !ctx.cfg.autologin_user.is_empty();
    let mut autologin_deadline: Option<Instant> = if autologin_allowed
        && ctx.cfg.autologin_user_timeout > 0
    {
        Some(Instant::now() + Duration::from_secs(ctx.cfg.autologin_user_timeout as u64))
    } else {
        None
    };

    let default_session = if !ctx.cfg.user_session.is_empty() {
        ctx.cfg.user_session.clone()
    } else {
        ctx.sessions
            .first()
            .map(|s| s.key.clone())
            .unwrap_or_else(|| "nfua-rust".to_string())
    };

    let send_msg = |msg: &ServerMessage| -> io::Result<()> {
        send_server_msg_with_stop(client_fd, msg, Some(ctx.stop_flag))
    };

    loop {
        if ctx.stop_flag.load(Ordering::SeqCst) {
            if let Some(tx) = active_tx.take() {
                tx.cancel();
            }
            return Ok(GreeterOutcome::Stopped);
        }

        // 1. Drain any pending PAM conversation events and push them to the greeter.
        if let Some(ref mut tx) = active_tx {
            let mut finished = false;
            let aid = active_auth_id;
            while let Some(ev) = tx.try_event() {
                match ev {
                    ConvEvent::Prompt { text, secret } => {
                        prompt_outstanding = true;
                        send_msg(&ServerMessage::ev_prompt(text, secret).with_auth_id(aid))?;
                    }
                    ConvEvent::Message { text, is_error } => {
                        send_msg(&ServerMessage::ev_message(text, is_error).with_auth_id(aid))?;
                    }
                    ConvEvent::AuthComplete {
                        authenticated,
                        username,
                        error,
                        session,
                    } => {
                        finished = true;
                        prompt_outstanding = false;
                        let (eff_auth, eff_user) = if authenticated {
                            match session {
                                Some(handle)
                                    if validate_pam_username(handle.username()).is_ok() =>
                                {
                                    let canon = handle.username().to_string();
                                    authenticated_handle = Some(handle);
                                    (true, canon)
                                }
                                _ => {
                                    authenticated_handle = None;
                                    (false, String::new())
                                }
                            }
                        } else {
                            authenticated_handle = None;
                            // Non-credential failures (expired account, password change
                            // failed, PAM service error) are shown to the user verbatim.
                            if let Some(err) = error.filter(|e| !e.trim().is_empty()) {
                                send_msg(&ServerMessage::ev_message(err, true).with_auth_id(aid))?;
                            }
                            (false, username)
                        };
                        send_msg(&ServerMessage::ev_auth_complete(eff_auth, eff_user).with_auth_id(aid))?;
                        break;
                    }
                }
            }
            if finished {
                active_tx = None;
            }
        }

        // 2. Check autologin timer expiration.
        if let Some(dl) = autologin_deadline {
            if Instant::now() >= dl {
                autologin_deadline = None;
                if autologin_allowed {
                    send_msg(&ServerMessage::ev_autologin_expired())?;
                }
            }
        }

        // 3. Process any complete requests already buffered.
        while let Some(req) = reader.next_request()? {
            match req {
                ClientRequest::Connect { resettable: _ } => {
                    let msg = ServerMessage::Hints {
                        default_session: default_session.clone(),
                        hide_users: ctx.cfg.greeter_hide_users,
                        show_manual_login: ctx.cfg.greeter_show_manual_login,
                        lock_hint: false,
                        select_user: String::new(),
                        autologin_user: if autologin_allowed {
                            ctx.cfg.autologin_user.clone()
                        } else {
                            String::new()
                        },
                        autologin_timeout: if autologin_allowed {
                            ctx.cfg.autologin_user_timeout
                        } else {
                            0
                        },
                    };
                    send_msg(&msg)?;
                    if !connected {
                        connected = true;
                        if let Some(text) = &extras.notice {
                            // No attempt id: shown whatever the greeter is doing.
                            send_msg(&ServerMessage::ev_message(text.clone(), true))?;
                        }
                        if let Some(f) = &extras.on_connect {
                            f();
                        }
                    }
                }
                ClientRequest::ListUsers => {
                    // `greeter-hide-users`: never hand the account list to the greeter at all.
                    let shown: &[DmUser] = if ctx.cfg.greeter_hide_users { &[] } else { &ctx.users };
                    let users = shown
                        .iter()
                        .map(|u| WireUser {
                            name: u.name.clone(),
                            display_name: u.display_name.clone(),
                            image: u.image.clone(),
                            session: u.session.clone(),
                            logged_in: u.logged_in,
                            login_time: u.login_time,
                        })
                        .collect();
                    send_msg(&ServerMessage::Users { users })?;
                }
                ClientRequest::ListSessions => {
                    let sessions = ctx
                        .sessions
                        .iter()
                        .map(|s| WireSession {
                            key: s.key.clone(),
                            name: s.name.clone(),
                        })
                        .collect();
                    send_msg(&ServerMessage::Sessions { sessions })?;
                }
                ClientRequest::CanPower => {
                    let c = ctx.power.caps();
                    send_msg(&ServerMessage::PowerCaps {
                        suspend: c.suspend,
                        shutdown: c.shutdown,
                        restart: c.restart,
                    })?;
                }
                ClientRequest::Power { action } => match ctx.power.execute(action) {
                    Ok(()) => send_msg(&ServerMessage::Ok)?,
                    Err(e) => send_msg(&ServerMessage::Error {
                        message: e.message,
                        auth_refused: e.auth_refused,
                    })?,
                },
                ClientRequest::Authenticate { user, auth_id } => {
                    autologin_allowed = false;
                    autologin_deadline = None;
                    if let Some(old) = active_tx.take() {
                        old.cancel();
                    }
                    authenticated_handle = None;
                    active_auth_id = auth_id;
                    prompt_outstanding = false;
                    let tx = ctx.auth.start_auth(
                        &ctx.cfg.pam_service,
                        user,
                        true,
                        wake_pipe.notifier(),
                    );
                    active_tx = Some(tx);
                    send_msg(&ServerMessage::Ok)?;
                }
                ClientRequest::AuthenticateAutologin { auth_id } => {
                    autologin_deadline = None;
                    if !autologin_allowed {
                        send_msg(&ServerMessage::Error {
                            message: "autologin is not permitted".into(),
                            auth_refused: true,
                        })?;
                    } else {
                        autologin_allowed = false;
                        if let Some(old) = active_tx.take() {
                            old.cancel();
                        }
                        authenticated_handle = None;
                        active_auth_id = auth_id;
                        prompt_outstanding = false;
                        let tx = ctx.auth.start_auth(
                            &ctx.cfg.pam_autologin_service,
                            Some(ctx.cfg.autologin_user.clone()),
                            false,
                            wake_pipe.notifier(),
                        );
                        active_tx = Some(tx);
                        send_msg(&ServerMessage::Ok)?;
                    }
                }
                ClientRequest::CancelAutologin => {
                    autologin_allowed = false;
                    autologin_deadline = None;
                    send_msg(&ServerMessage::Ok)?;
                }
                ClientRequest::Respond {
                    response: sec,
                    secret,
                    auth_id,
                } => {
                    if secret {
                        unsafe {
                            let _ = libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
                        }
                    }
                    let refusal = if sec.as_bytes().contains(&0) {
                        Some("response must not contain NUL bytes")
                    } else if active_tx.is_none() || !prompt_outstanding {
                        Some("no active authentication prompt")
                    } else if auth_id.is_some() && auth_id != active_auth_id {
                        Some("response belongs to another authentication attempt")
                    } else {
                        None
                    };
                    match (refusal, active_tx.as_mut()) {
                        (None, Some(tx)) => {
                            prompt_outstanding = false;
                            if tx.send_reply(ConvReply::Response(sec)) {
                                send_msg(&ServerMessage::Ok)?;
                            } else {
                                send_msg(&ServerMessage::Error {
                                    message: "authentication worker is no longer listening".into(),
                                    auth_refused: false,
                                })?;
                            }
                        }
                        (why, _) => {
                            drop(sec);
                            send_msg(&ServerMessage::Error {
                                message: why.unwrap_or("no active authentication prompt").into(),
                                auth_refused: false,
                            })?;
                        }
                    }
                }
                ClientRequest::CancelAuth => {
                    prompt_outstanding = false;
                    if let Some(old) = active_tx.take() {
                        old.cancel();
                    }
                    authenticated_handle = None;
                    send_msg(&ServerMessage::Ok)?;
                }
                ClientRequest::StartSession { session } => {
                    if let Some(handle) = authenticated_handle.take() {
                        let canonical_user = handle.username().to_string();
                        if validate_pam_username(&canonical_user).is_err() {
                            send_msg(&ServerMessage::Error {
                                message: "invalid authenticated identity".into(),
                                auth_refused: true,
                            })?;
                            continue;
                        }
                        let chosen = session
                            .filter(|s| !s.is_empty())
                            .or_else(|| {
                                ctx.users
                                    .iter()
                                    .find(|u| u.name == canonical_user)
                                    .map(|u| u.session.clone())
                                    .filter(|s| !s.is_empty())
                            })
                            .unwrap_or_else(|| default_session.clone());
                        send_msg(&ServerMessage::Ok)?;
                        return Ok(GreeterOutcome::StartSession(AuthenticatedSession {
                            username: canonical_user,
                            session_key: chosen,
                            handle,
                        }));
                    } else {
                        send_msg(&ServerMessage::Error {
                            message: "not authenticated".into(),
                            auth_refused: true,
                        })?;
                    }
                }
            }
        }

        if reader.is_eof() {
            if let Some(tx) = active_tx.take() {
                tx.cancel();
            }
            return Ok(GreeterOutcome::Disconnected);
        }

        // 4. Sleep until the greeter socket, the PAM worker, the wake pipe, a signal, or a
        //    watched pidfd needs us. With the daemon signalfd there is no timeout at all.
        let timeout_ms: libc::c_int = match (autologin_deadline, ctx.signals) {
            (Some(dl), _) => {
                let rem = dl.saturating_duration_since(Instant::now());
                let ms = rem.as_micros().div_ceil(1000) as libc::c_int;
                if ctx.signals.is_some() { ms } else { ms.min(250) }
            }
            (None, Some(_)) => -1,
            (None, None) => 250,
        };
        let mut pfds = vec![
            pfd(client_fd, libc::POLLIN),
            pfd(wake_pipe.read_fd, libc::POLLIN),
        ];
        let tx_idx = active_tx.as_ref().and_then(|t| t.poll_fd()).map(|fd| {
            pfds.push(pfd(fd, libc::POLLIN));
            pfds.len() - 1
        });
        let sig_idx = ctx.signals.map(|s| {
            pfds.push(pfd(s.fd(), libc::POLLIN));
            pfds.len() - 1
        });
        let watch_base = pfds.len();
        for (fd, _) in &ctx.watch {
            pfds.push(pfd(*fd, libc::POLLIN));
        }
        poll_fds(&mut pfds, timeout_ms)?;
        let _ = tx_idx; // worker events are drained at the top of the loop
        if let (Some(i), Some(sig)) = (sig_idx, ctx.signals) {
            if ready(&pfds[i]) && sig.pump() {
                if let Some(tx) = active_tx.take() {
                    tx.cancel();
                }
                return Ok(GreeterOutcome::Stopped);
            }
        }
        for (k, (_, label)) in ctx.watch.iter().enumerate() {
            if ready(&pfds[watch_base + k]) {
                crate::log_msg(&format!("{label} exited while the greeter was shown"));
                if let Some(tx) = active_tx.take() {
                    tx.cancel();
                }
                return Ok(GreeterOutcome::Disconnected);
            }
        }
        if (pfds[1].revents & libc::POLLIN) != 0 {
            wake_pipe.drain();
        }
        if ready(&pfds[0]) {
            reader.read_available(client_fd)?;
        }
    }
}
