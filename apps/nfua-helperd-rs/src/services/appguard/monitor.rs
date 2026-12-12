//! Live connections, only while a window has a session open.
//!
//! Each poll is one `NETLINK_SOCK_DIAG` dump of TCP and UDP over IPv4 and IPv6 with the `fw_sk`
//! owner storage attached, so the owning process comes from the kernel without scanning
//! `/proc/*/fd`. Sockets older than App Guard fall back to an inode→pid map that rescans only
//! processes whose CPU time moved. Processes are cached by `(pid, start time)`, never by a bare
//! pid. Host names arrive on a reader thread from systemd-resolved; the few reverse lookups a
//! poll may make run after the session lock is released.
//!
//! A session belongs to the bus name that opened it and only that name can poll or close it.
//! Process identities come from the kernel (no file of another process is ever opened), and a
//! caller who is not an administrator sees full program paths of its own processes only.

use super::abi::{self, FwApp, FwEvent, FwIdent, FwSk};
use super::dns::{self, Names};
use super::ident;
use super::Guard;
use nfua_common_rs::net::sockdiag::{DiagRow, InodeMap, SockDiag, AF_INET, AF_INET6};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::IpAddr;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// A session ends after this long without a poll.
pub const IDLE: Duration = Duration::from_secs(10);
/// Sessions open at once (each is one window).
pub const MAX_SESSIONS: usize = 8;
/// Sessions one user may hold at once.
pub const MAX_PER_USER: usize = 2;
/// Blocked events kept per session.
pub const MAX_EVENTS: usize = 2000;
/// Reverse lookups started per poll.
const PTR_PER_POLL: usize = 4;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Opts {
    pub reverse_dns: bool,
    pub include_listen: bool,
    pub include_loopback: bool,
}

/// Who polls: the bus name, the user, and whether that user administers this PC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Viewer {
    pub sender: String,
    pub uid: u32,
    pub admin: bool,
}

struct Session {
    owner: String,
    uid: u32,
    opts: Opts,
    last: Instant,
    seq: u64,
    rows: HashMap<String, Value>,
    bytes: HashMap<String, (u64, u64, Instant)>,
    events: VecDeque<Value>,
    hosts_sent: HashSet<IpAddr>,
}

/// What one process looks like, cached by `(pid, start)`.
#[derive(Debug, Clone, Default)]
struct Proc {
    exe: String,
    deleted: bool,
    comm: String,
    ident: Option<FwIdent>,
}

/// A socket with its owner.
#[derive(Debug, Clone)]
pub struct Owned {
    pub row: DiagRow,
    pub tgid: u32,
    /// Process start in clock ticks since boot (`/proc/<pid>/stat` field 22).
    pub start: u64,
    pub ident: Option<FwIdent>,
    /// From `fw_sk` (exact) or from the inode map (best effort).
    pub exact: bool,
}

impl Owned {
    pub fn key(&self) -> String {
        format!("{:x}:{}", self.row.cookie, self.start)
    }
}

fn clk_tck() -> u64 {
    // SAFETY: sysconf has no side effects.
    let t = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if t > 0 {
        t as u64
    } else {
        100
    }
}

/// `fw_sk.start_ns` (boot clock) → `/proc` start ticks, exactly as the kernel converts it.
pub fn ns_to_ticks(ns: u64, tck: u64) -> u64 {
    ns / (1_000_000_000 / tck.max(1))
}

/// `(start ticks, utime+stime)` from `/proc/<pid>/stat` (the name may hold spaces and parens).
pub fn parse_stat(text: &str) -> Option<(u64, u64)> {
    let rest = text.get(text.rfind(')')? + 2..)?;
    let f: Vec<&str> = rest.split_whitespace().collect();
    // After the name: field 3 is f[0]; utime #14, stime #15, starttime #22.
    let ut: u64 = f.get(11)?.parse().ok()?;
    let st: u64 = f.get(12)?.parse().ok()?;
    let start: u64 = f.get(19)?.parse().ok()?;
    Some((start, ut + st))
}

pub struct Monitor {
    proc_dir: PathBuf,
    dns_sockets: Option<(PathBuf, PathBuf)>,
    inner: Mutex<Inner>,
    names: Arc<Mutex<Names>>,
    dns_stop: Arc<AtomicBool>,
    dns_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

struct Inner {
    sessions: HashMap<String, Session>,
    procs: HashMap<(u32, u64), Proc>,
    diag: SockDiag,
    inodes: InodeMap,
    next_token: u64,
}

impl Monitor {
    /// `live_dns`: talk to the real resolver (production root only).
    pub fn new(cfg: &crate::Config, live_dns: bool) -> Self {
        Self {
            proc_dir: cfg.path("/proc"),
            dns_sockets: live_dns.then(|| dns::sockets(cfg)),
            inner: Mutex::new(Inner {
                sessions: HashMap::new(),
                procs: HashMap::new(),
                diag: SockDiag::new(),
                inodes: InodeMap::new(cfg.path("/proc")),
                next_token: 1,
            }),
            names: Arc::new(Mutex::new(Names::default())),
            dns_stop: Arc::new(AtomicBool::new(false)),
            dns_thread: Mutex::new(None),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn busy(&self) -> bool {
        !self.lock().sessions.is_empty()
    }

    pub fn session_count(&self) -> usize {
        self.lock().sessions.len()
    }

    /// Start a session for `viewer` (bound to its unique bus name). Returns its token.
    pub fn open(&self, viewer: &Viewer, opts: Opts, guard: &dyn Guard) -> Result<String, String> {
        let mut inner = self.lock();
        if inner.sessions.len() >= MAX_SESSIONS {
            return Err("too many live views are open".into());
        }
        if inner.sessions.values().filter(|s| s.uid == viewer.uid).count() >= MAX_PER_USER {
            return Err(format!("at most {MAX_PER_USER} live views per user"));
        }
        let first = inner.sessions.is_empty();
        let n = inner.next_token;
        inner.next_token += 1;
        let seed = format!("{}|{n}|{:?}|{}", viewer.sender, Instant::now(), std::process::id());
        let token = format!("m{n}-{}", &crate::hash::sha256_hex(seed.as_bytes())[..16]);
        inner.sessions.insert(
            token.clone(),
            Session {
                owner: viewer.sender.clone(),
                uid: viewer.uid,
                opts,
                last: Instant::now(),
                seq: 0,
                rows: HashMap::new(),
                bytes: HashMap::new(),
                events: VecDeque::new(),
                hosts_sent: HashSet::new(),
            },
        );
        drop(inner);
        if first {
            if let Err(e) = guard.set_monitor(true) {
                // The session never worked: it must not keep the helper busy.
                self.close(&token, &viewer.sender, guard);
                return Err(e);
            }
            // Old events from before the window opened are counted in fw_hits already.
            let _ = guard.drain_events();
            self.start_dns();
        }
        Ok(token)
    }

    /// End a session of `owner`; `false` when it did not exist or belongs to someone else.
    pub fn close(&self, token: &str, owner: &str, guard: &dyn Guard) -> bool {
        let mut inner = self.lock();
        let existed = inner.sessions.get(token).is_some_and(|s| s.owner == owner) && inner.sessions.remove(token).is_some();
        let last = existed && inner.sessions.is_empty();
        drop(inner);
        if last {
            self.stop_all(guard);
        }
        existed
    }

    fn stop_all(&self, guard: &dyn Guard) {
        let _ = guard.set_monitor(false);
        self.dns_stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.dns_thread.lock().unwrap_or_else(PoisonError::into_inner).take() {
            let _ = t.join();
        }
        let mut inner = self.lock();
        inner.procs.clear();
        inner.inodes = InodeMap::new(self.proc_dir.clone());
    }

    /// Drop sessions that stopped polling or whose window went away.
    pub fn expire(&self, guard: &dyn Guard, alive: &dyn Fn(&str) -> bool) -> usize {
        let mut inner = self.lock();
        let before = inner.sessions.len();
        inner.sessions.retain(|_, s| s.last.elapsed() < IDLE && alive(&s.owner));
        let gone = before - inner.sessions.len();
        let empty = before > 0 && inner.sessions.is_empty();
        drop(inner);
        if empty {
            self.stop_all(guard);
        }
        gone
    }

    fn start_dns(&self) {
        let Some((mon, _)) = self.dns_sockets.clone() else { return };
        self.dns_stop.store(false, Ordering::Relaxed);
        let names = self.names.clone();
        let stop = self.dns_stop.clone();
        let t = std::thread::Builder::new().name("fw-dns".into()).spawn(move || {
            // What resolved knows already, read here so opening a session never waits on it.
            for (ip, n) in dns::dump_cache(&mon) {
                names.lock().unwrap_or_else(PoisonError::into_inner).add(ip, n);
            }
            let mut sub = None;
            let mut backoff = Instant::now();
            while !stop.load(Ordering::Relaxed) {
                if sub.is_none() {
                    if backoff.elapsed() < Duration::from_secs(5) && backoff.elapsed() > Duration::ZERO {
                        std::thread::sleep(Duration::from_millis(500));
                        continue;
                    }
                    sub = dns::Subscription::open(&mon).ok();
                    backoff = Instant::now();
                    if sub.is_none() {
                        continue;
                    }
                }
                match sub.as_mut().map(|s| s.next_reply()) {
                    Some(Ok(Some(v))) => {
                        let mut n = names.lock().unwrap_or_else(PoisonError::into_inner);
                        for (ip, name) in dns::pairs(&v) {
                            n.add(ip, name);
                        }
                    }
                    Some(Ok(None)) => {}
                    _ => sub = None,
                }
            }
        });
        *self.dns_thread.lock().unwrap_or_else(PoisonError::into_inner) = t.ok();
    }

    /// What a process looks like. Only `/proc` text is read; the identity comes from `exes`
    /// (the kernel's own view), so no file of the process is ever opened.
    fn proc_info(
        &self,
        procs: &mut HashMap<(u32, u64), Proc>,
        exes: &mut Exes<'_>,
        pid: u32,
        start: u64,
    ) -> Proc {
        if let Some(p) = procs.get(&(pid, start)) {
            return p.clone();
        }
        let dir = self.proc_dir.join(pid.to_string());
        let (exe, deleted) = std::fs::read_link(dir.join("exe"))
            .map(|p| ident::parse_exe_link(&p.to_string_lossy()))
            .unwrap_or_default();
        let comm = std::fs::read_to_string(dir.join("comm")).unwrap_or_default().trim().to_string();
        let p = Proc { ident: exes.get(pid), exe, deleted, comm };
        if procs.len() > 8192 {
            procs.clear();
        }
        procs.insert((pid, start), p.clone());
        p
    }

    fn process_table(&self) -> HashMap<u32, (u64, u64)> {
        let mut out = HashMap::new();
        for e in std::fs::read_dir(&self.proc_dir).into_iter().flatten().flatten() {
            let name = e.file_name();
            let Ok(pid) = name.to_string_lossy().parse::<u32>() else { continue };
            if let Some(st) = std::fs::read_to_string(e.path().join("stat")).ok().as_deref().and_then(parse_stat) {
                out.insert(pid, st);
            }
        }
        out
    }

    /// Every TCP/UDP socket with its owner. `include_listen` keeps listening TCP and unconnected UDP.
    pub fn collect(&self, guard: &dyn Guard, include_listen: bool) -> Vec<Owned> {
        let mut inner = self.lock();
        self.collect_locked(&mut inner, guard, include_listen)
    }

    fn collect_locked(&self, inner: &mut Inner, guard: &dyn Guard, include_listen: bool) -> Vec<Owned> {
        let sk = guard.sk_map();
        let fds: Vec<i32> = sk.as_ref().map(|(_, fd)| vec![fd.as_raw_fd()]).unwrap_or_default();
        let map_id = sk.as_ref().map(|(id, _)| *id);
        let mut rows = Vec::new();
        for fam in [AF_INET, AF_INET6] {
            for proto in [libc::IPPROTO_TCP as u8, libc::IPPROTO_UDP as u8] {
                let got = inner.diag.dump(fam, proto, &fds).or_else(|_| inner.diag.dump(fam, proto, &[]));
                rows.extend(got.unwrap_or_default());
            }
        }
        rows.retain(|r| {
            let listening = (r.protocol == 6 && r.state == 10) || (r.protocol == 17 && r.dport == 0);
            include_listen || !listening
        });
        let tck = clk_tck();
        let mut out = Vec::with_capacity(rows.len());
        let mut need_inode = false;
        for r in &rows {
            let owner = map_id.and_then(|id| r.storage(id)).and_then(abi::read::<FwSk>);
            if owner.is_none() {
                need_inode = true;
            }
            out.push((r.clone(), owner));
        }
        let table = if need_inode { self.process_table() } else { HashMap::new() };
        if need_inode {
            inner.inodes.update(&table, false);
        }
        let mut exes = Exes::new(guard);
        let mut result = Vec::with_capacity(out.len());
        for (row, owner) in out {
            let o = match owner {
                Some(s) if s.tgid != 0 => Owned {
                    tgid: s.tgid,
                    start: ns_to_ticks(s.start_ns, tck),
                    ident: Some(FwIdent::new(s.dev, s.ino, s.igen)),
                    exact: true,
                    row,
                },
                _ => {
                    let pid = inner.inodes.inode_pid.get(&row.inode).copied().unwrap_or(0);
                    let start = table.get(&pid).map_or(0, |s| s.0);
                    let ident = if pid > 0 {
                        let mut procs = std::mem::take(&mut inner.procs);
                        let p = self.proc_info(&mut procs, &mut exes, pid, start);
                        inner.procs = procs;
                        p.ident
                    } else {
                        None
                    };
                    Owned { tgid: pid, start, ident, exact: false, row }
                }
            };
            result.push(o);
        }
        result
    }

    /// One poll by `viewer`: the changes since `since` (or everything when the client lost track).
    pub fn poll(
        &self,
        token: &str,
        viewer: &Viewer,
        since: u64,
        guard: &dyn Guard,
        app_of: &dyn Fn(&FwIdent) -> Option<FwApp>,
        names_of: &dyn Fn(u32) -> Option<String>,
    ) -> Result<Value, String> {
        // 1. Sockets and their owners, under the lock.
        let mut inner = self.lock();
        let Some(opts) = inner.sessions.get(token).filter(|s| s.owner == viewer.sender).map(|s| s.opts) else {
            return Err("this live view session has ended".into());
        };
        let owned = self.collect_locked(&mut inner, guard, opts.include_listen);
        let events = guard.drain_events();
        let mut procs = std::mem::take(&mut inner.procs);
        let mut exes = Exes::new(guard);
        let mut rows: HashMap<String, Value> = HashMap::new();
        let mut remotes: Vec<IpAddr> = Vec::new();
        let mut gone_files: Vec<(String, String)> = Vec::new();
        let mut apps: Map<String, Value> = Map::new();
        for o in &owned {
            let remote = o.row.remote_ip();
            if !opts.include_loopback && (remote.is_loopback() || o.row.local_ip().is_loopback() && remote.is_unspecified()) {
                continue;
            }
            let p = if o.tgid > 0 { self.proc_info(&mut procs, &mut exes, o.tgid, o.start) } else { Proc::default() };
            let ident = o.ident.or(p.ident);
            let app = ident.as_ref().and_then(app_of);
            let verdict = match app {
                Some(a) if a.flags & abi::FWA_BLOCK_ALL != 0 => "block",
                Some(a) if a.flags & abi::FWA_ALLOW_ALL != 0 => "allow",
                Some(a) if a.flags & abi::FWA_NET_RULES != 0 => "rules",
                _ => "default",
            };
            let key = o.key();
            let (sent, recv) = o.row.tcp.map_or((0, 0), |t| (t.sent, t.received));
            let tcp = o.row.protocol == 6;
            let state = if tcp {
                nfua_common_rs::net::sockdiag::tcp_state_name(o.row.state).to_string()
            } else if o.row.dport == 0 {
                "Unconnected".into()
            } else {
                "Connected".into()
            };
            let path = shown_path(viewer, o.row.uid, &p.exe);
            // A running file that was deleted may have been replaced by an update: looked at
            // below, without the lock, and only by `lstat`.
            if p.deleted && path == p.exe && !p.exe.is_empty() {
                gone_files.push((key.clone(), p.exe.clone()));
            }
            let v = json!({
                "key": key.clone(), "cookie": o.row.cookie, "start": o.start, "pid": o.tgid, "uid": o.row.uid,
                "proto": if tcp { "TCP" } else { "UDP" }, "family": if o.row.family == AF_INET6 { 6 } else { 4 },
                "local": o.row.local_ip().to_string(), "lport": o.row.sport,
                "remote": remote.to_string(), "rport": o.row.dport, "state": state,
                "sent": if tcp { json!(sent) } else { Value::Null },
                "recv": if tcp { json!(recv) } else { Value::Null },
                "path": path, "comm": p.comm, "deleted": p.deleted, "replaced": false,
                "verdict": verdict, "app_id": app.map_or(0, |a| a.app_id), "exact": o.exact,
            });
            if !remote.is_unspecified() {
                remotes.push(remote);
            }
            if let Some(a) = app {
                apps.entry(a.app_id.to_string()).or_insert_with(|| {
                    json!({"app_id": a.app_id, "flags": a.flags, "name": names_of(a.app_id).unwrap_or_default()})
                });
            }
            rows.insert(key, v);
        }
        inner.procs = procs;
        drop(inner);

        // 2. Slow work with no lock held: replaced files and reverse lookups (bounded).
        for (key, path) in &gone_files {
            if replaced_on_disk(Path::new(path)) {
                if let Some(v) = rows.get_mut(key) {
                    v["replaced"] = json!(true);
                }
            }
        }
        let hosts = self.host_names(&remotes, opts.reverse_dns);
        let event_values: Vec<Value> = events.iter().map(|e| event_json(e, names_of)).collect();
        let hits = guard.hits();
        let status = guard.status();

        // 3. The session's view, under the lock again.
        let mut inner = self.lock();
        let now = Instant::now();
        let sessions = &mut inner.sessions;
        for s in sessions.values_mut() {
            for e in &event_values {
                if s.events.len() >= MAX_EVENTS {
                    s.events.pop_front();
                }
                s.events.push_back(e.clone());
            }
        }
        let s = sessions
            .get_mut(token)
            .filter(|s| s.owner == viewer.sender)
            .ok_or("this live view session has ended")?;
        s.last = now;
        // Rates from byte deltas over the time between polls.
        for (k, v) in rows.iter_mut() {
            if let (Some(sent), Some(recv)) = (v["sent"].as_u64(), v["recv"].as_u64()) {
                if let Some((ps, pr, t)) = s.bytes.get(k) {
                    let dt = now.duration_since(*t).as_secs_f64().max(0.05);
                    v["up_rate"] = json!(((sent.saturating_sub(*ps)) as f64 / dt).round() as u64);
                    v["down_rate"] = json!(((recv.saturating_sub(*pr)) as f64 / dt).round() as u64);
                }
                s.bytes.insert(k.clone(), (sent, recv, now));
            }
        }
        s.bytes.retain(|k, _| rows.contains_key(k));
        let full = since == 0 || since != s.seq;
        let (upsert, gone): (Vec<Value>, Vec<String>) = if full {
            (rows.values().cloned().collect(), Vec::new())
        } else {
            (
                rows.iter().filter(|(k, v)| s.rows.get(*k) != Some(*v)).map(|(_, v)| v.clone()).collect(),
                s.rows.keys().filter(|k| !rows.contains_key(*k)).cloned().collect(),
            )
        };
        let new_hosts: Map<String, Value> = hosts
            .into_iter()
            .filter(|(ip, _)| full || ip.parse::<IpAddr>().is_ok_and(|ip| !s.hosts_sent.contains(&ip)))
            .collect();
        for ip in new_hosts.keys().filter_map(|i| i.parse::<IpAddr>().ok()) {
            s.hosts_sent.insert(ip);
        }
        s.rows = rows;
        s.seq += 1;
        let ev: Vec<Value> = s.events.drain(..).collect();
        let blocked: Vec<Value> = hits
            .iter()
            .map(|(id, (count, last))| json!({"app_id": id, "name": names_of(*id).unwrap_or_default(), "blocked": count, "last_ns": last}))
            .collect();
        Ok(json!({
            "seq": s.seq, "full": full, "upsert": upsert, "gone": gone, "hosts": new_hosts,
            "apps": apps.into_iter().map(|(_, v)| v).collect::<Vec<_>>(), "events": ev, "hits": blocked,
            "guard": status,
        }))
    }

    /// Names the resolver has seen, plus at most `PTR_PER_POLL` reverse lookups (2 s each, never
    /// with a lock held that a lookup could keep).
    fn host_names(&self, remotes: &[IpAddr], reverse: bool) -> Map<String, Value> {
        let mut hosts = Map::new();
        let mut want_ptr = Vec::new();
        {
            let names = self.names.lock().unwrap_or_else(PoisonError::into_inner);
            for ip in remotes {
                match names.get(ip) {
                    Some(n) => {
                        hosts.insert(ip.to_string(), json!(n));
                    }
                    None if reverse && want_ptr.len() < PTR_PER_POLL && names.wants_ptr(ip) && !want_ptr.contains(ip) => {
                        want_ptr.push(*ip);
                    }
                    None => {}
                }
            }
        }
        for ip in want_ptr {
            let got = self.dns_sockets.as_ref().and_then(|(_, r)| dns::reverse(r, ip));
            let mut names = self.names.lock().unwrap_or_else(PoisonError::into_inner);
            match got {
                Some(n) => {
                    hosts.insert(ip.to_string(), json!(n));
                    names.add(ip, n);
                }
                None => names.fail(ip),
            }
        }
        hosts
    }
}

/// Process id → executable identity from the kernel, asked for once and only when needed.
struct Exes<'a> {
    guard: &'a dyn Guard,
    map: Option<Option<HashMap<u32, FwIdent>>>,
}

impl<'a> Exes<'a> {
    fn new(guard: &'a dyn Guard) -> Self {
        Self { guard, map: None }
    }

    fn get(&mut self, pid: u32) -> Option<FwIdent> {
        let guard = self.guard;
        self.map.get_or_insert_with(|| guard.exe_idents()).as_ref().and_then(|m| m.get(&pid).copied())
    }
}

/// The program path a viewer may see: an administrator sees every path, anyone else only the
/// paths of their own processes (others show their name only).
pub fn shown_path(viewer: &Viewer, owner_uid: u32, path: &str) -> String {
    if viewer.admin || viewer.uid == 0 || owner_uid == viewer.uid {
        path.to_string()
    } else {
        String::new()
    }
}

/// A regular file sits at `path` again (an update replaced a running program). Looked up with
/// `lstat` only: nothing at the path is opened, so a FIFO or a device there is never touched.
pub fn replaced_on_disk(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file())
}

/// An administrator of this PC: root, or a member of `sudo`, `admin` or `wheel`.
pub fn is_admin(root: &crate::Config, uid: u32) -> bool {
    if uid == 0 {
        return true;
    }
    let passwd = std::fs::read_to_string(root.path("/etc/passwd")).unwrap_or_default();
    let Some((name, gid)) = passwd.lines().find_map(|l| {
        let f: Vec<&str> = l.split(':').collect();
        (f.get(2)?.parse::<u32>().ok()? == uid).then(|| Some((f[0].to_string(), f.get(3)?.parse::<u32>().ok()?))).flatten()
    }) else {
        return false;
    };
    let groups = std::fs::read_to_string(root.path("/etc/group")).unwrap_or_default();
    groups.lines().any(|l| {
        let f: Vec<&str> = l.split(':').collect();
        let admin_group = matches!(f.first(), Some(&("sudo" | "admin" | "wheel")));
        admin_group
            && (f.get(2).and_then(|g| g.parse::<u32>().ok()) == Some(gid)
                || f.get(3).is_some_and(|m| m.split(',').any(|u| u == name)))
    })
}

/// One denial as the window shows it.
pub fn event_json(e: &FwEvent, names_of: &dyn Fn(u32) -> Option<String>) -> Value {
    let comm_end = e.comm.iter().position(|c| *c == 0).unwrap_or(16);
    let addr = if e.family == abi::FWF_V4 as u8 {
        IpAddr::from([e.daddr[0], e.daddr[1], e.daddr[2], e.daddr[3]]).to_string()
    } else if e.family == abi::FWF_V6 as u8 {
        IpAddr::from(e.daddr).to_string()
    } else {
        String::new()
    };
    let hook = match u32::from(e.hook) {
        abi::FWH_CREATE => "create",
        abi::FWH_CONNECT => "connect",
        _ => "send",
    };
    let reason = match u32::from(e.reason) {
        abi::FWE_APP_BLOCK => "app",
        abi::FWE_RULE => "rule",
        abi::FWE_DEFAULT => "default",
        abi::FWE_MPTCP => "mptcp",
        _ => "raw",
    };
    let proto = match e.proto {
        6 => "TCP",
        17 => "UDP",
        1 | 58 => "ICMP",
        _ => "IP",
    };
    json!({
        "ts_ns": e.ts, "pid": e.tgid, "uid": e.uid, "app_id": e.app_id,
        "app": names_of(e.app_id).unwrap_or_default(),
        "comm": String::from_utf8_lossy(&e.comm[..comm_end]),
        "remote": addr, "rport": e.dport, "proto": proto, "hook": hook, "reason": reason,
    })
}
