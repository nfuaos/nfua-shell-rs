//! Pool-free D-Bus connections.
//!
//! zbus (async-io backend) connects `unix:` addresses through `blocking::unblock`. The first such
//! call starts a `blocking-N` pool thread, and with blocking 1.7 the last pool thread never exits:
//! it re-arms a 500 ms condvar `wait_timeout` forever (2 wakeups/s for the rest of the session,
//! also while Task Manager sits hidden in the tray). Connecting the Unix socket on the calling
//! thread and handing the stream to `Builder::async_io_unix_stream` never touches that pool.
//! Any other transport (tcp, multi-address lists, ...) falls back to zbus' own resolution.

use std::env;
use std::os::unix::net::UnixStream;
use zbus::address::transport::{Transport, UnixSocket};
use zbus::blocking::connection::Builder;
use zbus::blocking::Connection;

/// The Unix socket of a single `unix:path=` / `unix:abstract=` address, else `None`.
pub fn unix_socket_of_address(addr: &str) -> Option<UnixSocket> {
    let addr = addr.trim();
    if addr.contains(';') {
        return None;
    }
    let parsed: zbus::Address = addr.parse().ok()?;
    match parsed.transport() {
        Transport::Unix(u) => match u.path() {
            p @ (UnixSocket::File(_) | UnixSocket::Abstract(_)) => Some(p.clone()),
            _ => None,
        },
        _ => None,
    }
}

fn connect_unix(sock: UnixSocket) -> Option<std::io::Result<UnixStream>> {
    Some(match sock {
        UnixSocket::File(p) => UnixStream::connect(p),
        UnixSocket::Abstract(name) => {
            use std::os::linux::net::SocketAddrExt;
            use std::os::unix::ffi::OsStrExt;
            std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes())
                .and_then(|a| UnixStream::connect_addr(&a))
        }
        _ => return None,
    })
}

/// Connection builder for `addr` that never starts zbus' blocking pool for Unix addresses.
pub fn builder_for_address(addr: &str) -> zbus::Result<Builder<'static>> {
    match unix_socket_of_address(addr).and_then(connect_unix) {
        Some(Ok(stream)) => Ok(Builder::async_io_unix_stream(stream)),
        Some(Err(e)) => Err(zbus::Error::InputOutput(std::sync::Arc::new(e))),
        None => Builder::address(addr),
    }
}

/// Session bus address resolved like zbus does (`DBUS_SESSION_BUS_ADDRESS`, else
/// `$XDG_RUNTIME_DIR/bus`, else `/run/user/<uid>/bus`).
pub fn session_address() -> String {
    if let Ok(a) = env::var("DBUS_SESSION_BUS_ADDRESS") {
        if !a.trim().is_empty() {
            return a;
        }
    }
    let runtime = env::var("XDG_RUNTIME_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        // SAFETY: `geteuid` has no preconditions.
        .unwrap_or_else(|| format!("/run/user/{}", unsafe { libc::geteuid() }));
    format!("unix:path={runtime}/bus")
}

/// System bus address (`DBUS_SYSTEM_BUS_ADDRESS`, else the well-known socket).
pub fn system_address() -> String {
    env::var("DBUS_SYSTEM_BUS_ADDRESS")
        .ok()
        .filter(|a| !a.trim().is_empty())
        .unwrap_or_else(|| "unix:path=/var/run/dbus/system_bus_socket".into())
}

/// Pool-free `Builder::session()`.
pub fn session_builder() -> zbus::Result<Builder<'static>> {
    builder_for_address(&session_address())
}

/// Pool-free `Connection::session()`.
pub fn session() -> zbus::Result<Connection> {
    session_builder()?.build()
}

/// Pool-free `Connection::system()`.
pub fn system() -> zbus::Result<Connection> {
    builder_for_address(&system_address())?.build()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn test_unix_socket_of_address() {
        assert_eq!(
            unix_socket_of_address("unix:path=/run/user/1000/bus"),
            Some(UnixSocket::File(PathBuf::from("/run/user/1000/bus")))
        );
        assert_eq!(
            unix_socket_of_address("unix:abstract=/tmp/dbus-x,guid=0123456789abcdef0123456789abcdef"),
            Some(UnixSocket::Abstract("/tmp/dbus-x".into()))
        );
        assert_eq!(unix_socket_of_address("tcp:host=127.0.0.1,port=1"), None);
        assert_eq!(unix_socket_of_address("unix:tmpdir=/tmp"), None);
        assert_eq!(unix_socket_of_address("unix:path=/a;unix:path=/b"), None);
        assert_eq!(unix_socket_of_address("nonsense"), None);
    }

    #[test]
    fn test_pool_free_connect_starts_no_blocking_thread() {
        // A refused Unix connect fails on the calling thread: no pool thread may appear.
        let dir = env::temp_dir().join(format!("nfua-tm-bus-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let missing = format!("unix:path={}", dir.join("absent").display());
        assert!(builder_for_address(&missing).is_err());
        let pool = std::fs::read_dir("/proc/self/task")
            .map(|d| {
                d.flatten()
                    .filter(|e| {
                        std::fs::read_to_string(e.path().join("comm"))
                            .map(|c| c.starts_with("blocking-"))
                            .unwrap_or(false)
                    })
                    .count()
            })
            .unwrap_or(0);
        assert_eq!(pool, 0, "zbus blocking pool thread was started");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
