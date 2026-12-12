//! Host names for the live view, from systemd-resolved over varlink. Never on the poll path:
//! names arrive on a reader thread (the names apps actually asked for, CNAME chain included) and
//! optional reverse lookups are rate limited and cached.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::IpAddr;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const MONITOR_SOCKET: &str = "/run/systemd/resolve/io.systemd.Resolve.Monitor";
pub const RESOLVE_SOCKET: &str = "/run/systemd/resolve/io.systemd.Resolve";

/// One varlink call: JSON, NUL-terminated.
pub fn frame(method: &str, params: Value, more: bool) -> Vec<u8> {
    let mut v = json!({"method": method, "parameters": params});
    if more {
        v["more"] = json!(true);
    }
    let mut b = serde_json::to_vec(&v).unwrap_or_default();
    b.push(0);
    b
}

/// The largest reply read (a full cache dump of a busy resolver is well below this).
pub const MAX_FRAME: usize = 4 << 20;

fn too_large() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, "varlink reply larger than the limit")
}

/// Read one NUL-terminated reply of at most `MAX_FRAME` bytes.
pub fn read_reply(r: &mut impl BufRead) -> std::io::Result<Option<Value>> {
    use std::io::Read;
    let mut buf = Vec::new();
    let n = r.take(MAX_FRAME as u64 + 1).read_until(0, &mut buf)?;
    if n == 0 {
        return Ok(None);
    }
    if buf.last() == Some(&0) {
        buf.pop();
    } else if n > MAX_FRAME {
        return Err(too_large());
    }
    serde_json::from_slice(&buf).map(Some).map_err(std::io::Error::other)
}

fn addr_of(v: &Value) -> Option<IpAddr> {
    let bytes: Vec<u8> = v.as_array()?.iter().map(|b| b.as_u64().map(|b| b as u8)).collect::<Option<_>>()?;
    match bytes.len() {
        4 => Some(IpAddr::from(<[u8; 4]>::try_from(bytes).ok()?)),
        16 => Some(IpAddr::from(<[u8; 16]>::try_from(bytes).ok()?)),
        _ => None,
    }
}

/// Every `(address, name)` pair in a resolved reply: answers of `SubscribeQueryResults` and the
/// cache entries of `DumpCache`. The question name is preferred, so a CNAME chain shows the name
/// the app asked for.
pub fn pairs(v: &Value) -> Vec<(IpAddr, String)> {
    let mut out = Vec::new();
    let asked = v
        .pointer("/parameters/question")
        .and_then(|q| q.as_array())
        .and_then(|q| q.first())
        .and_then(|q| q["name"].as_str())
        .map(str::to_string);
    fn walk(v: &Value, asked: &Option<String>, out: &mut Vec<(IpAddr, String)>) {
        match v {
            Value::Object(m) => {
                if let Some(a) = m.get("address").and_then(addr_of) {
                    let own = m.get("key").and_then(|k| k["name"].as_str()).map(str::to_string);
                    if let Some(name) = asked.clone().or(own) {
                        out.push((a, name.trim_end_matches('.').to_string()));
                    }
                }
                for x in m.values() {
                    walk(x, asked, out);
                }
            }
            Value::Array(a) => a.iter().for_each(|x| walk(x, asked, out)),
            _ => {}
        }
    }
    walk(v, &asked, &mut out);
    out.sort();
    out.dedup();
    out
}

/// Names seen so far, newest wins; bounded.
#[derive(Debug, Default)]
pub struct Names {
    map: HashMap<IpAddr, (String, Instant)>,
    failed: HashMap<IpAddr, Instant>,
}

const MAX_NAMES: usize = 20_000;
const FAIL_TTL: Duration = Duration::from_secs(600);

impl Names {
    pub fn add(&mut self, ip: IpAddr, name: String) {
        if self.map.len() >= MAX_NAMES {
            if let Some(oldest) = self.map.iter().min_by_key(|(_, (_, t))| *t).map(|(k, _)| *k) {
                self.map.remove(&oldest);
            }
        }
        self.failed.remove(&ip);
        self.map.insert(ip, (name, Instant::now()));
    }

    pub fn get(&self, ip: &IpAddr) -> Option<&str> {
        self.map.get(ip).map(|(n, _)| n.as_str())
    }

    pub fn fail(&mut self, ip: IpAddr) {
        self.failed.insert(ip, Instant::now());
    }

    /// Worth a reverse lookup now: unknown, and no recent failure.
    pub fn wants_ptr(&self, ip: &IpAddr) -> bool {
        !self.map.contains_key(ip) && self.failed.get(ip).is_none_or(|t| t.elapsed() > FAIL_TTL)
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

/// A subscription stream to resolved's monitor (root only).
pub struct Subscription {
    reader: BufReader<UnixStream>,
}

impl Subscription {
    pub fn open(socket: &Path) -> std::io::Result<Self> {
        let mut s = UnixStream::connect(socket)?;
        s.set_read_timeout(Some(Duration::from_secs(1)))?;
        s.write_all(&frame("io.systemd.Resolve.Monitor.SubscribeQueryResults", json!({}), true))?;
        Ok(Self { reader: BufReader::new(s) })
    }

    /// The next reply, `Ok(None)` on a quiet second.
    pub fn next_reply(&mut self) -> std::io::Result<Option<Value>> {
        match read_reply(&mut self.reader) {
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => Ok(None),
            Ok(None) => Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof)),
            other => other,
        }
    }
}

/// One-shot call. `timeout` bounds the whole call, not each read: a peer that answers one byte
/// at a time still ends within it.
pub fn call(socket: &Path, method: &str, params: Value, timeout: Duration) -> std::io::Result<Value> {
    use std::io::Read;
    let deadline = Instant::now() + timeout;
    let left = || {
        deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::TimedOut))
    };
    let mut s = UnixStream::connect(socket)?;
    s.set_write_timeout(Some(left()?))?;
    s.write_all(&frame(method, params, false))?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 16 << 10];
    loop {
        s.set_read_timeout(Some(left()?))?;
        let n = s.read(&mut chunk)?;
        if n == 0 {
            return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof));
        }
        if let Some(end) = chunk[..n].iter().position(|b| *b == 0) {
            buf.extend_from_slice(&chunk[..end]);
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.len() > MAX_FRAME {
            return Err(too_large());
        }
    }
    serde_json::from_slice(&buf).map_err(std::io::Error::other)
}

/// The cache of resolved, read once when a session opens.
pub fn dump_cache(socket: &Path) -> Vec<(IpAddr, String)> {
    call(socket, "io.systemd.Resolve.Monitor.DumpCache", json!({}), Duration::from_secs(2))
        .map(|v| pairs(&v))
        .unwrap_or_default()
}

/// PTR lookup (2 s at most).
pub fn reverse(socket: &Path, ip: IpAddr) -> Option<String> {
    let (family, bytes): (u32, Vec<u8>) = match ip {
        IpAddr::V4(v) => (2, v.octets().to_vec()),
        IpAddr::V6(v) => (10, v.octets().to_vec()),
    };
    let v = call(
        socket,
        "io.systemd.Resolve.ResolveAddress",
        json!({"family": family, "address": bytes}),
        Duration::from_secs(2),
    )
    .ok()?;
    v.pointer("/parameters/names/0/name").and_then(|n| n.as_str()).map(|n| n.trim_end_matches('.').to_string())
}

pub fn sockets(root: &crate::Config) -> (PathBuf, PathBuf) {
    (root.path(MONITOR_SOCKET), root.path(RESOLVE_SOCKET))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varlink_frames_end_with_nul() {
        let f = frame("a.b.C", json!({"x": 1}), true);
        assert_eq!(f.last(), Some(&0));
        let v: Value = serde_json::from_slice(&f[..f.len() - 1]).unwrap();
        assert_eq!(v["method"], "a.b.C");
        assert_eq!(v["more"], true);
        let mut r = std::io::Cursor::new(b"{\"parameters\":{}}\0{\"x\":2}\0".to_vec());
        assert_eq!(read_reply(&mut r).unwrap().unwrap()["parameters"], json!({}));
        assert_eq!(read_reply(&mut r).unwrap().unwrap()["x"], 2);
        assert!(read_reply(&mut r).unwrap().is_none());
    }

    #[test]
    fn answers_name_the_question_not_the_cname_target() {
        let v = json!({"parameters": {
            "state": "success",
            "question": [{"class": 1, "type": 1, "name": "www.example.org"}],
            "answer": [
                {"rr": {"key": {"class": 1, "type": 5, "name": "www.example.org"}, "name": "edge.cdn.net"}},
                {"rr": {"key": {"class": 1, "type": 1, "name": "edge.cdn.net"}, "address": [93, 184, 216, 34]}},
                {"rr": {"key": {"class": 1, "type": 28, "name": "edge.cdn.net"},
                        "address": [32, 1, 13, 184, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]}}
            ]}});
        let p = pairs(&v);
        assert_eq!(p.len(), 2);
        assert!(p.contains(&("93.184.216.34".parse().unwrap(), "www.example.org".into())));
        assert!(p.contains(&("2001:db8::1".parse().unwrap(), "www.example.org".into())));
    }

    #[test]
    fn cache_dump_uses_the_record_names() {
        let v = json!({"parameters": {"dump": [{"ifindex": 2, "cache": [
            {"key": {"class": 1, "type": 1, "name": "a.test."}, "rrs": [{"rr": {"key": {"name": "a.test."}, "address": [10, 0, 0, 1]}}]},
            {"key": {"class": 1, "type": 1, "name": "b.test"}, "address": [10, 0, 0, 2]}
        ]}]}});
        let p = pairs(&v);
        assert!(p.contains(&("10.0.0.1".parse().unwrap(), "a.test".into())));
        assert!(p.contains(&("10.0.0.2".parse().unwrap(), "b.test".into())));
    }

    #[test]
    fn names_cache_failures_for_a_while() {
        let mut n = Names::default();
        let ip: IpAddr = "1.1.1.1".parse().unwrap();
        assert!(n.wants_ptr(&ip));
        n.fail(ip);
        assert!(!n.wants_ptr(&ip));
        n.add(ip, "one.one.one.one".into());
        assert_eq!(n.get(&ip), Some("one.one.one.one"));
        assert!(!n.wants_ptr(&ip));
        assert_eq!(n.len(), 1);
    }

    #[test]
    fn oversized_replies_are_refused() {
        let mut big = vec![b'x'; MAX_FRAME + 10];
        big.push(0);
        let mut r = std::io::Cursor::new(big);
        assert_eq!(read_reply(&mut r).unwrap_err().kind(), std::io::ErrorKind::InvalidData);
        let mut ok = std::io::Cursor::new(b"{\"a\":1}\0".to_vec());
        assert_eq!(read_reply(&mut ok).unwrap(), Some(json!({"a": 1})));
    }

    #[test]
    fn a_slow_peer_cannot_stretch_a_call() {
        // A server that sends one byte every 100 ms and never ends its reply.
        let dir = std::env::temp_dir().join(format!("nfua-dns-slow-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let sock = dir.join("s");
        let _ = std::fs::remove_file(&sock);
        let l = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let t = std::thread::spawn(move || {
            if let Ok((mut c, _)) = l.accept() {
                for _ in 0..30 {
                    if c.write_all(b" ").is_err() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        });
        let t0 = Instant::now();
        let r = call(&sock, "x", json!({}), Duration::from_millis(500));
        assert!(r.is_err());
        assert!(t0.elapsed() < Duration::from_millis(1500), "{:?}", t0.elapsed());
        let _ = t.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_sockets_fail_quietly() {
        assert!(dump_cache(Path::new("/nonexistent/varlink")).is_empty());
        assert!(reverse(Path::new("/nonexistent/varlink"), "1.2.3.4".parse().unwrap()).is_none());
        assert!(Subscription::open(Path::new("/nonexistent/varlink")).is_err());
    }
}
