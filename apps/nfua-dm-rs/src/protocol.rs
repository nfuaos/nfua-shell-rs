//! Length-prefixed JSON IPC framing over a Unix `socketpair` (`NFUA_DM_FD`).
//!
//! Wire format: 4-byte big-endian `u32` payload length followed by UTF-8 JSON bytes.
//! Client -> Server frames are capped strictly at 64 KiB; Server -> Greeter frames allow
//! up to 512 KiB (for large `ListUsers` responses).

use std::io;
use std::os::unix::io::RawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::pam::SecretString;
use crate::power::PowerAction;
use crate::xauth::{zeroize_bytes, zeroize_vec_cap};

/// Maximum client -> server IPC frame payload size (strictly 64 KiB).
pub const MAX_CLIENT_FRAME_BYTES: usize = 64 * 1024;
/// Backwards-compatible alias for the client frame cap (64 KiB).
pub const MAX_FRAME_BYTES: usize = MAX_CLIENT_FRAME_BYTES;
/// Maximum server -> greeter IPC frame payload size (512 KiB for large `ListUsers`).
pub const MAX_SERVER_FRAME_BYTES: usize = 512 * 1024;
/// Default cumulative write deadline for a single IPC send operation.
pub const DEFAULT_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// Requests sent from `nfua-greeter` to `nfua-dm`.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientRequest {
    Connect {
        #[serde(default)]
        resettable: bool,
    },
    ListUsers,
    ListSessions,
    CanPower,
    Power {
        action: PowerAction,
    },
    Authenticate {
        #[serde(default)]
        user: Option<String>,
        /// Greeter-chosen attempt id, echoed on every event of this transaction.
        #[serde(default)]
        auth_id: Option<u64>,
    },
    AuthenticateAutologin {
        #[serde(default)]
        auth_id: Option<u64>,
    },
    CancelAutologin,
    Respond {
        /// Parsed straight into a zeroizing buffer.
        response: SecretString,
        #[serde(default)]
        secret: bool,
        /// Attempt this reply belongs to; a reply for another attempt is refused.
        #[serde(default)]
        auth_id: Option<u64>,
    },
    CancelAuth,
    StartSession {
        #[serde(default)]
        session: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct WireUser {
    pub name: String,
    pub display_name: String,
    pub image: String,
    pub session: String,
    pub logged_in: bool,
    pub login_time: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct WireSession {
    pub key: String,
    pub name: String,
}

/// Replies & async events sent from `nfua-dm` to `nfua-greeter`.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMessage {
    Hints {
        default_session: String,
        hide_users: bool,
        show_manual_login: bool,
        lock_hint: bool,
        select_user: String,
        autologin_user: String,
        autologin_timeout: i32,
    },
    Users {
        users: Vec<WireUser>,
    },
    Sessions {
        sessions: Vec<WireSession>,
    },
    PowerCaps {
        suspend: bool,
        shutdown: bool,
        restart: bool,
    },
    Ok,
    Error {
        message: String,
        auth_refused: bool,
    },
    Event {
        event: &'static str,
        #[serde(skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        secret: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        is_error: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        authenticated: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        user: Option<String>,
        /// Attempt id of the transaction this event belongs to (when the greeter sent one).
        #[serde(skip_serializing_if = "Option::is_none")]
        auth_id: Option<u64>,
    },
}

impl ServerMessage {
    /// Tag an event with the attempt id it belongs to.
    pub fn with_auth_id(mut self, id: Option<u64>) -> Self {
        if let Self::Event { auth_id, .. } = &mut self {
            *auth_id = id;
        }
        self
    }

    pub fn ev_prompt(text: String, secret: bool) -> Self {
        Self::Event {
            event: "prompt",
            text: Some(text),
            secret: Some(secret),
            is_error: None,
            authenticated: None,
            user: None,
            auth_id: None,
        }
    }

    pub fn ev_message(text: String, is_error: bool) -> Self {
        Self::Event {
            event: "message",
            text: Some(text),
            secret: None,
            is_error: Some(is_error),
            authenticated: None,
            user: None,
            auth_id: None,
        }
    }

    pub fn ev_auth_complete(authenticated: bool, user: String) -> Self {
        Self::Event {
            event: "auth_complete",
            text: None,
            secret: None,
            is_error: None,
            authenticated: Some(authenticated),
            user: Some(user),
            auth_id: None,
        }
    }

    pub fn ev_autologin_expired() -> Self {
        Self::Event {
            event: "autologin_expired",
            text: None,
            secret: None,
            is_error: None,
            authenticated: None,
            user: None,
            auth_id: None,
        }
    }

    pub fn ev_reset() -> Self {
        Self::Event {
            event: "reset",
            text: None,
            secret: None,
            is_error: None,
            authenticated: None,
            user: None,
            auth_id: None,
        }
    }
}

/// Write all bytes in `data` to `fd` with a cumulative deadline, `POLLERR | POLLHUP | POLLNVAL`
/// detection, and optional `stop_flag` cancellation.
pub fn send_all_fd(
    fd: RawFd,
    mut data: &[u8],
    timeout: Duration,
    stop_flag: Option<&AtomicBool>,
) -> io::Result<()> {
    let deadline = Instant::now() + timeout;
    while !data.is_empty() {
        if stop_flag.is_some_and(|s| s.load(Ordering::SeqCst)) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "IPC write aborted by stop signal",
            ));
        }
        let n = unsafe {
            libc::send(
                fd,
                data.as_ptr().cast::<libc::c_void>(),
                data.len(),
                libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT,
            )
        };
        if n > 0 {
            data = &data[n as usize..];
        } else if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "IPC peer closed while writing",
            ));
        } else {
            let err = io::Error::last_os_error();
            let raw = err.raw_os_error().unwrap_or(0);
            if raw == libc::EINTR {
                if Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "IPC write timed out",
                    ));
                }
                continue;
            }
            if raw == libc::EAGAIN || raw == libc::EWOULDBLOCK {
                let now = Instant::now();
                if now >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "IPC write timed out",
                    ));
                }
                let rem = deadline.saturating_duration_since(now);
                let poll_ms = rem.as_millis().clamp(1, 250) as libc::c_int;
                let mut pfd = libc::pollfd {
                    fd,
                    events: libc::POLLOUT,
                    revents: 0,
                };
                let prc = unsafe { libc::poll(&mut pfd, 1, poll_ms) };
                if prc < 0 {
                    let perr = io::Error::last_os_error();
                    if perr.raw_os_error() == Some(libc::EINTR) {
                        continue;
                    }
                    return Err(perr);
                }
                if prc > 0 && (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0
                {
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "IPC peer closed or errored while writing",
                    ));
                }
                continue;
            }
            return Err(err);
        }
    }
    Ok(())
}

/// Write a single length-prefixed JSON [`ServerMessage`] frame to `fd`.
pub fn send_server_msg(fd: RawFd, msg: &ServerMessage) -> io::Result<()> {
    send_server_msg_with_stop(fd, msg, None)
}

/// Write a single length-prefixed JSON [`ServerMessage`] frame to `fd` with `stop_flag` support.
pub fn send_server_msg_with_stop(
    fd: RawFd,
    msg: &ServerMessage,
    stop_flag: Option<&AtomicBool>,
) -> io::Result<()> {
    let payload = serde_json::to_vec(msg)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    if payload.is_empty() || payload.len() > MAX_SERVER_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("server frame size {} out of bounds", payload.len()),
        ));
    }
    let header = (payload.len() as u32).to_be_bytes();
    send_all_fd(fd, &header, DEFAULT_WRITE_TIMEOUT, stop_flag)?;
    send_all_fd(fd, &payload, DEFAULT_WRITE_TIMEOUT, stop_flag)
}

/// Incremental non-blocking frame reader that wipes consumed bytes (protecting secret frames).
pub struct FrameReader {
    buf: Vec<u8>,
    eof: bool,
}

impl Default for FrameReader {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameReader {
    pub fn new() -> Self {
        Self {
            buf: Vec::with_capacity(4096),
            eof: false,
        }
    }

    /// Append `data`, growing by hand so the old allocation (which may hold a secret frame)
    /// is wiped before it is freed instead of being left behind by `Vec`'s reallocation.
    fn push_wiping(&mut self, data: &[u8]) {
        let need = self.buf.len() + data.len();
        if need > self.buf.capacity() {
            let mut grown = Vec::with_capacity(need.next_power_of_two().max(4096));
            grown.extend_from_slice(&self.buf);
            zeroize_vec_cap(&mut self.buf);
            self.buf = grown;
        }
        self.buf.extend_from_slice(data);
    }

    /// Remove the first `n` bytes, wiping them and the stale tail the shift leaves in the
    /// spare capacity.
    fn consume_wiping(&mut self, n: usize) {
        let old_len = self.buf.len();
        zeroize_bytes(&mut self.buf[..n]);
        self.buf.copy_within(n.., 0);
        self.buf.truncate(old_len - n);
        let len = self.buf.len();
        // SAFETY: bytes `len..old_len` are initialized (they held data before the truncate)
        // and still inside the allocation.
        unsafe {
            let tail = std::slice::from_raw_parts_mut(self.buf.as_mut_ptr().add(len), old_len - len);
            zeroize_bytes(tail);
        }
    }

    pub fn is_eof(&self) -> bool {
        self.eof
    }

    /// Non-blockingly pull available bytes from `fd`.
    pub fn read_available(&mut self, fd: RawFd) -> io::Result<()> {
        let mut tmp = [0u8; 4096];
        loop {
            let n = unsafe {
                libc::recv(
                    fd,
                    tmp.as_mut_ptr().cast::<libc::c_void>(),
                    tmp.len(),
                    libc::MSG_DONTWAIT,
                )
            };
            if n > 0 {
                self.push_wiping(&tmp[..n as usize]);
                zeroize_bytes(&mut tmp[..n as usize]);
                if self.buf.len() > MAX_CLIENT_FRAME_BYTES * 2 {
                    zeroize_vec_cap(&mut self.buf);
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "IPC frame buffer overflow",
                    ));
                }
            } else if n == 0 {
                self.eof = true;
                break;
            } else {
                let err = io::Error::last_os_error();
                let raw = err.raw_os_error().unwrap_or(0);
                if raw == libc::EINTR {
                    continue;
                }
                if raw == libc::EAGAIN || raw == libc::EWOULDBLOCK {
                    break;
                }
                return Err(err);
            }
        }
        Ok(())
    }

    /// Pop the next complete [`ClientRequest`], wiping its raw wire bytes immediately after parsing.
    pub fn next_request(&mut self) -> io::Result<Option<ClientRequest>> {
        if self.buf.len() < 4 {
            return Ok(None);
        }
        let len = u32::from_be_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]]) as usize;
        if len == 0 || len > MAX_CLIENT_FRAME_BYTES {
            zeroize_vec_cap(&mut self.buf);
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid client frame length {len}"),
            ));
        }
        if self.buf.len() < 4 + len {
            return Ok(None);
        }
        let parsed = serde_json::from_slice::<ClientRequest>(&self.buf[4..4 + len])
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("invalid JSON: {e}")));
        self.consume_wiping(4 + len);
        parsed.map(Some)
    }
}

impl Drop for FrameReader {
    fn drop(&mut self) {
        zeroize_vec_cap(&mut self.buf);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;

    #[test]
    fn test_send_all_fd_exits_cleanly_on_closed_peer_and_pollhup() {
        let (a, b) = UnixStream::pair().unwrap();
        drop(b);
        let err = send_all_fd(a.as_raw_fd(), b"hello", Duration::from_millis(500), None)
            .expect_err("write to closed peer must fail cleanly");
        assert!(matches!(
            err.kind(),
            io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
        ));
    }

    #[test]
    fn test_send_all_fd_respects_cumulative_deadline_and_stop_flag() {
        let (a, _b) = UnixStream::pair().unwrap();
        // Pre-set stop flag -> aborts immediately without blocking
        let stop = AtomicBool::new(true);
        let err = send_all_fd(
            a.as_raw_fd(),
            b"payload",
            Duration::from_secs(5),
            Some(&stop),
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);

        // Fill socket buffer so writes block, then verify cumulative deadline triggers promptly
        let huge = vec![0x41u8; 4 * 1024 * 1024];
        let t0 = Instant::now();
        let err = send_all_fd(a.as_raw_fd(), &huge, Duration::from_millis(120), None).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(t0.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn test_frame_reader_leaves_no_secret_bytes_behind() {
        let (a, b) = UnixStream::pair().unwrap();
        let secret = "Pa55-word-that-must-vanish";
        let mut frames = Vec::new();
        // Enough frames to force several buffer growths.
        for i in 0..40 {
            let body = if i == 7 {
                format!(r#"{{"type":"respond","response":"{secret}","secret":true,"auth_id":7}}"#)
            } else {
                format!(r#"{{"type":"respond","response":"filler-{i:04}-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx","secret":false}}"#)
            };
            frames.extend_from_slice(&(body.len() as u32).to_be_bytes());
            frames.extend_from_slice(body.as_bytes());
        }
        use std::io::Write;
        (&a).write_all(&frames).unwrap();
        let mut fr = FrameReader::new();
        fr.read_available(b.as_raw_fd()).unwrap();
        let mut n = 0;
        while let Some(req) = fr.next_request().unwrap() {
            if let ClientRequest::Respond { response, auth_id, .. } = req {
                if n == 7 {
                    assert_eq!(response.as_bytes(), secret.as_bytes());
                    assert_eq!(auth_id, Some(7));
                }
            }
            n += 1;
        }
        assert_eq!(n, 40);
        let cap = fr.buf.capacity();
        // SAFETY: the whole allocation was initialized by earlier frames or is zeroed spare.
        let raw = unsafe { std::slice::from_raw_parts(fr.buf.as_ptr(), cap.min(frames.len())) };
        assert!(
            !raw.windows(secret.len()).any(|w| w == secret.as_bytes()),
            "secret left in the reader buffer"
        );
    }

    #[test]
    fn test_frame_size_limits_server_512k_client_64k() {
        // Server can send > 64 KiB (up to 512 KiB)
        let (srv, cli) = UnixStream::pair().unwrap();
        let big_users: Vec<WireUser> = (0..1200)
            .map(|i| WireUser {
                name: format!("user_{i:04}"),
                display_name: format!("Test User Number {i:04}"),
                image: format!("/var/lib/AccountsService/icons/user_{i:04}"),
                session: "nfua-rust".into(),
                logged_in: false,
                login_time: 1700000000 + i as u64,
            })
            .collect();
        let msg = ServerMessage::Users { users: big_users };
        let encoded_len = serde_json::to_vec(&msg).unwrap().len();
        assert!(encoded_len > MAX_CLIENT_FRAME_BYTES);
        assert!(encoded_len <= MAX_SERVER_FRAME_BYTES);

        let reader_handle = std::thread::spawn(move || {
            use std::io::Read;
            let mut cli = cli;
            let mut hdr = [0u8; 4];
            cli.read_exact(&mut hdr).unwrap();
            let len = u32::from_be_bytes(hdr) as usize;
            let mut buf = vec![0u8; len];
            cli.read_exact(&mut buf).unwrap();
            len
        });
        send_server_msg(srv.as_raw_fd(), &msg).expect("512 KiB server frame should succeed");
        assert_eq!(reader_handle.join().unwrap(), encoded_len);

        // Client reader strictly rejects frames > 64 KiB
        let mut fr = FrameReader::new();
        let bad_len = ((MAX_CLIENT_FRAME_BYTES + 1) as u32).to_be_bytes();
        fr.buf.extend_from_slice(&bad_len);
        assert!(fr.next_request().is_err());
    }
}
