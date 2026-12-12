//! A tiny `http://` client and a local mock of the validation API, for offline tests of the whole
//! nonce → submit → permalink flow. Real validation goes over HTTPS through the platform's own
//! transport; this client refuses anything but plain `http://` to a loopback address.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::validate::{Reply, Transport};

/// `http://host:port/path` → `(host:port, /path)`.
fn split_url(url: &str) -> Option<(String, String)> {
    let rest = url.strip_prefix("http://")?;
    let (host, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let host = if host.contains(':') { host.to_string() } else { format!("{host}:80") };
    Some((host, path.to_string()))
}

fn is_loopback(host_port: &str) -> bool {
    host_port.to_socket_addrs().map(|mut a| a.all(|s| s.ip().is_loopback())).unwrap_or(false)
}

/// Plain HTTP/1.1 to a loopback address only.
#[derive(Debug, Default)]
pub struct LoopbackHttp;

impl Transport for LoopbackHttp {
    fn post_json(&mut self, url: &str, body: &str) -> Result<Reply, String> {
        let (host, path) = split_url(url).ok_or("only http:// URLs")?;
        if !is_loopback(&host) {
            return Err("plain HTTP only to this machine".into());
        }
        let mut s = TcpStream::connect(&host).map_err(|e| e.to_string())?;
        s.set_read_timeout(Some(Duration::from_secs(10))).map_err(|e| e.to_string())?;
        s.set_write_timeout(Some(Duration::from_secs(10))).map_err(|e| e.to_string())?;
        let req = format!(
            "POST {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: {}\r\nContent-Type: application/json\r\nAccept: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            crate::validate::CLIENT_VERSION,
            body.len()
        );
        s.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
        let mut r = BufReader::new(s);
        let mut status = String::new();
        r.read_line(&mut status).map_err(|e| e.to_string())?;
        let code = status.split_whitespace().nth(1).and_then(|c| c.parse::<u16>().ok()).ok_or("no HTTP status")?;
        let mut len: Option<usize> = None;
        loop {
            let mut line = String::new();
            if r.read_line(&mut line).map_err(|e| e.to_string())? == 0 || line == "\r\n" || line == "\n" {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                if k.trim().eq_ignore_ascii_case("content-length") {
                    len = v.trim().parse().ok();
                }
            }
        }
        let mut buf = Vec::new();
        match len {
            Some(n) => {
                buf.resize(n.min(1 << 20), 0);
                r.read_exact(&mut buf).map_err(|e| e.to_string())?;
            }
            None => {
                r.take(1 << 20).read_to_end(&mut buf).map_err(|e| e.to_string())?;
            }
        }
        Ok(Reply { status: code, body: String::from_utf8_lossy(&buf).into_owned() })
    }
}

/// One request the mock received.
#[derive(Debug, Clone)]
pub struct Seen {
    pub method: String,
    pub path: String,
    pub body: String,
}

/// A local stand-in for nfuaos.org's validation API on `127.0.0.1:<random port>`.
///
/// `/api/probe/nonce` answers a fixed nonce; `/api/probe/submit` checks it and the schema
/// version and answers `id` (or the forced status). Every request is recorded.
pub struct MockApi {
    pub base: String,
    pub seen: Arc<Mutex<Vec<Seen>>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

pub const MOCK_NONCE: &str = "mock-nonce-1";

impl MockApi {
    /// Answer submits with `id`; `fail_status` makes the submit fail instead.
    pub fn start(id: &str, fail_status: Option<u16>) -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let base = format!("http://{}", listener.local_addr()?);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (seen2, stop2, id, base2) = (seen.clone(), stop.clone(), id.to_string(), base.clone());
        let thread = std::thread::spawn(move || {
            while !stop2.load(std::sync::atomic::Ordering::SeqCst) {
                match listener.accept() {
                    Ok((s, _)) => {
                        let _ = serve(s, &seen2, &id, fail_status, &base2);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(5)),
                    Err(_) => break,
                }
            }
        });
        Ok(Self { base, seen, stop, thread: Some(thread) })
    }

    pub fn requests(&self) -> Vec<Seen> {
        self.seen.lock().map(|v| v.clone()).unwrap_or_default()
    }
}

impl Drop for MockApi {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn serve(s: TcpStream, seen: &Mutex<Vec<Seen>>, id: &str, fail: Option<u16>, base: &str) -> std::io::Result<()> {
    s.set_nonblocking(false)?;
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut r = BufReader::new(s.try_clone()?);
    let mut line = String::new();
    r.read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let path = parts.next().unwrap_or_default().to_string();
    let mut len = 0usize;
    loop {
        let mut h = String::new();
        if r.read_line(&mut h)? == 0 || h == "\r\n" || h == "\n" {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                len = v.trim().parse().unwrap_or(0);
            }
        }
    }
    let mut body = vec![0u8; len.min(1 << 20)];
    r.read_exact(&mut body)?;
    let body = String::from_utf8_lossy(&body).into_owned();
    if let Ok(mut v) = seen.lock() {
        v.push(Seen { method: method.clone(), path: path.clone(), body: body.clone() });
    }
    let parsed: serde_json::Value = serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
    let (code, answer) = match (method.as_str(), path.as_str()) {
        ("POST", "/api/probe/nonce") => (200, serde_json::json!({ "nonce": MOCK_NONCE, "expires_in": 120 })),
        ("POST", "/api/probe/submit") => match fail {
            Some(c) => (c, serde_json::json!({ "error": "mock refusal" })),
            None if parsed["nonce"] != MOCK_NONCE || parsed["schema_version"] != 1 => (400, serde_json::json!({ "error": "bad nonce or schema" })),
            None => (200, serde_json::json!({ "id": id, "url": format!("{base}/probe/v/{id}") })),
        },
        _ => (404, serde_json::json!({ "error": "not found" })),
    };
    let text = answer.to_string();
    let mut w = s;
    write!(w, "HTTP/1.1 {code} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}", text.len())?;
    w.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::privacy::Scrubber;
    use crate::summary::Platform;
    use crate::validate::{run, ValidateError};

    fn ready() -> crate::summary::ProbeSummary {
        crate::demo::summary(Platform::Linux)
    }

    #[test]
    fn the_whole_flow_runs_against_a_local_mock() {
        let mock = MockApi::start("7k9m2x4p", None).unwrap();
        let v = run(&mut LoopbackHttp, &mock.base, &ready(), "tester", &Scrubber::default()).unwrap();
        assert_eq!(v.id, "7k9m2x4p");
        assert_eq!(v.url, format!("{}/probe/v/7k9m2x4p", mock.base));
        let seen = mock.requests();
        assert_eq!(seen.iter().map(|s| s.path.as_str()).collect::<Vec<_>>(), ["/api/probe/nonce", "/api/probe/submit"]);
        let body: serde_json::Value = serde_json::from_str(&seen[1].body).unwrap();
        assert_eq!(body["nonce"], MOCK_NONCE);
        assert_eq!(body["handle"], "tester");
        drop(mock);
        let refusing = MockApi::start("x", Some(503)).unwrap();
        assert_eq!(run(&mut LoopbackHttp, &refusing.base, &ready(), "", &Scrubber::default()), Err(ValidateError::Rejected(503, "mock refusal".into())));
    }

    #[test]
    fn plain_http_never_leaves_this_machine() {
        assert!(LoopbackHttp.post_json("http://example.com/api/probe/nonce", "{}").is_err());
        assert!(LoopbackHttp.post_json("https://127.0.0.1/x", "{}").is_err());
        assert_eq!(split_url("http://127.0.0.1:9/a/b"), Some(("127.0.0.1:9".into(), "/a/b".into())));
        assert_eq!(split_url("http://localhost"), Some(("localhost:80".into(), "/".into())));
    }
}
