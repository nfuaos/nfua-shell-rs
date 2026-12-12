//! Automatic LAN SMB discovery for File Explorer -> Network.
//!
//! - Hosts: native Avahi D-Bus `ServiceBrowser` for `_smb._tcp` on the system bus (a tiny
//!   built-in D-Bus client, no extra crates) plus `gio list network://` as a complement, both
//!   bounded to ~1.5 s and run on a background thread. Results are cached for 30 s.
//! - Shares of one host: `gio mount -a smb://<host>/` + `gio list smb://<host>/`, with
//!   `smbclient -g -N -L <host>` as a fallback, also on a background thread.
//! - Every finished scan writes an eventfd (`wake_fd`) so the main loop repaints at once.
//! - Unit tests, harness / automation / hidden-display runs never touch the real network or
//!   the system bus: they see only an injected mock list (`set_mock` or `NFUA_EXPLORER_NET_MOCK`).

use std::collections::{HashMap, HashSet};
use std::env;
use std::io::{Read, Write};
use std::os::fd::RawFd;
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use nfua_common_rs::paths;

/// Discovered hosts are reused for this long before a new scan starts on its own.
pub const CACHE_TTL: Duration = Duration::from_secs(30);
/// Upper bound for each host discovery source.
const SCAN_BUDGET: Duration = Duration::from_millis(1500);
/// Upper bound for one share-list command.
const SHARE_BUDGET: Duration = Duration::from_secs(6);
/// Upper bound for mounting a host browse root before listing shares.
const MOUNT_BUDGET: Duration = Duration::from_secs(8);

/// A computer on the LAN that offers SMB file sharing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmbHost {
    /// Friendly name shown in the list (service name or host name without `.local`).
    pub name: String,
    /// Host used in the URI (`server.local`, a plain name or an IP address).
    pub host: String,
    /// Resolved address when known (used for de-duplication only).
    pub address: Option<String>,
}

impl SmbHost {
    /// `smb://<host>/`
    pub fn uri(&self) -> String {
        host_uri(&self.host)
    }
}

/// One share offered by a host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmbShare {
    pub name: String,
    pub uri: String,
}

/// Snapshot of the share list of one host.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShareView {
    pub shares: Vec<SmbShare>,
    pub scanning: bool,
    pub error: Option<String>,
}

#[derive(Default)]
struct ShareCache {
    shares: Vec<SmbShare>,
    at: Option<Instant>,
    scanning: bool,
    error: Option<String>,
}

#[derive(Default)]
struct State {
    hosts: Vec<SmbHost>,
    hosts_at: Option<Instant>,
    hosts_scanning: bool,
    shares: HashMap<String, ShareCache>,
    mock: Option<Mock>,
}

#[derive(Debug, Clone, Default)]
struct Mock {
    hosts: Vec<SmbHost>,
    shares: HashMap<String, Vec<String>>,
}

fn state() -> &'static Mutex<State> {
    static S: OnceLock<Mutex<State>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(State::default()))
}

fn lock() -> std::sync::MutexGuard<'static, State> {
    state().lock().unwrap_or_else(|p| p.into_inner())
}

// ---------------------------------------------------------------------------
// Wake-up eventfd
// ---------------------------------------------------------------------------

fn wake_fd_cell() -> &'static OnceLock<RawFd> {
    static FD: OnceLock<RawFd> = OnceLock::new();
    &FD
}

/// Readable when discovery results arrived (add to the main loop's `poll`); -1 if unavailable.
pub fn wake_fd() -> RawFd {
    *wake_fd_cell().get_or_init(|| unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) })
}

fn wake() {
    let fd = wake_fd();
    if fd >= 0 {
        let one: u64 = 1;
        unsafe {
            libc::write(fd, (&one as *const u64).cast(), 8);
        }
    }
}

/// Clear the wake-up fd; `true` when new results arrived since the last call.
pub fn take_wake() -> bool {
    let fd = wake_fd();
    if fd < 0 {
        return false;
    }
    let mut v: u64 = 0;
    let n = unsafe { libc::read(fd, (&mut v as *mut u64).cast(), 8) };
    n == 8 && v > 0
}

// ---------------------------------------------------------------------------
// Test / automation gate and mock list
// ---------------------------------------------------------------------------

/// True when the real network and the system bus must stay untouched.
pub fn live_blocked() -> bool {
    if cfg!(test) {
        return true;
    }
    let hidden = env::var("NFUA_COMMON_HIDDEN").is_ok_and(|v| v == "1");
    let gated = paths::in_test() || paths::in_automation() || hidden || crate::fs_ops::is_automated_session();
    gated && env::var_os("NFUA_EXPLORER_ALLOW_LIVE_NET").is_none()
}

pub type MockHostsPayload = (Vec<SmbHost>, HashMap<String, Vec<String>>);

/// Inject a deterministic host / share list (tests). `None` removes it.
#[allow(dead_code)]
pub fn set_mock(hosts: Option<MockHostsPayload>) {
    let mut st = lock();
    st.mock = hosts.map(|(hosts, shares)| Mock { hosts, shares });
    st.hosts.clear();
    st.hosts_at = None;
    st.hosts_scanning = false;
    st.shares.clear();
}

/// Parse a mock file: `{"hosts":[{"name":..,"host":..,"address":..}],"shares":{"host":["a"]}}`.
fn parse_mock(text: &str) -> Option<Mock> {
    let v: serde_json::Value = serde_json::from_str(text).ok()?;
    let mut mock = Mock::default();
    for h in v.get("hosts").and_then(|h| h.as_array()).into_iter().flatten() {
        let host = h.get("host").and_then(|s| s.as_str()).unwrap_or("").trim().to_string();
        if host.is_empty() {
            continue;
        }
        let name = h
            .get("name")
            .and_then(|s| s.as_str())
            .map(str::to_string)
            .unwrap_or_else(|| friendly_host(&host));
        let address = h.get("address").and_then(|s| s.as_str()).map(str::to_string);
        mock.hosts.push(SmbHost { name, host, address });
    }
    if let Some(map) = v.get("shares").and_then(|s| s.as_object()) {
        for (host, list) in map {
            let names = list
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|s| s.as_str().map(str::to_string))
                .collect();
            mock.shares.insert(host_key(host), names);
        }
    }
    Some(mock)
}

fn current_mock(st: &mut State) -> Option<Mock> {
    if st.mock.is_none() && !cfg!(test) {
        if let Ok(p) = env::var("NFUA_EXPLORER_NET_MOCK") {
            if let Ok(text) = std::fs::read_to_string(&p) {
                st.mock = parse_mock(&text);
            }
        }
    }
    st.mock.clone()
}

// ---------------------------------------------------------------------------
// Public cache API (host list)
// ---------------------------------------------------------------------------

/// Start a host scan unless one is running or the cache is still fresh.
pub fn request_hosts() {
    let mut st = lock();
    if let Some(mock) = current_mock(&mut st) {
        st.hosts = dedup_hosts(mock.hosts);
        st.hosts_at = Some(Instant::now());
        st.hosts_scanning = false;
        return;
    }
    if live_blocked() || st.hosts_scanning {
        return;
    }
    if st.hosts_at.is_some_and(|t| t.elapsed() < CACHE_TTL) {
        return;
    }
    st.hosts_scanning = true;
    drop(st);
    let spawned = thread::Builder::new().name("net-discovery".into()).spawn(|| {
        let avahi = thread::spawn(|| avahi_browse_smb(SCAN_BUDGET).unwrap_or_default());
        let gio = gio_network_hosts(SCAN_BUDGET);
        let mut all = avahi.join().unwrap_or_default();
        all.extend(gio);
        let hosts = dedup_hosts(all);
        let mut st = lock();
        st.hosts = hosts;
        st.hosts_at = Some(Instant::now());
        st.hosts_scanning = false;
        drop(st);
        wake();
    });
    if spawned.is_err() {
        lock().hosts_scanning = false;
    }
}

/// Forget cached hosts and shares (F5 / Refresh); the next request scans again.
pub fn invalidate() {
    let mut st = lock();
    st.hosts_at = None;
    st.shares.retain(|_, c| c.scanning);
    for c in st.shares.values_mut() {
        c.at = None;
    }
}

/// Cached hosts and whether a scan is still running.
pub fn cached_hosts() -> (Vec<SmbHost>, bool) {
    let st = lock();
    (st.hosts.clone(), st.hosts_scanning)
}

pub fn is_scanning() -> bool {
    lock().hosts_scanning
}

// ---------------------------------------------------------------------------
// Public cache API (shares of one host)
// ---------------------------------------------------------------------------

/// Start listing the shares of `host` unless fresh or already running.
pub fn request_shares(host: &str) {
    let key = host_key(host);
    let mut st = lock();
    if let Some(mock) = current_mock(&mut st) {
        let names = mock.shares.get(&key).cloned();
        let c = st.shares.entry(key).or_default();
        c.at = Some(Instant::now());
        c.scanning = false;
        match names {
            Some(n) => {
                c.shares = n.iter().map(|s| SmbShare { name: s.clone(), uri: share_uri(host, s) }).collect();
                c.error = None;
            }
            None => {
                c.shares.clear();
                c.error = Some(format!("Could not find the computer {host}."));
            }
        }
        return;
    }
    if live_blocked() {
        let c = st.shares.entry(key).or_default();
        c.error = Some("Network browsing is disabled in test/automation mode.".into());
        return;
    }
    let resolved_addr = st
        .hosts
        .iter()
        .find(|h| host_key(&h.host) == key)
        .and_then(|h| h.address.clone());
    let c = st.shares.entry(key.clone()).or_default();
    if c.scanning || c.at.is_some_and(|t| t.elapsed() < CACHE_TTL) {
        return;
    }
    c.scanning = true;
    drop(st);
    let host_owned = host.to_string();
    let spawned = thread::Builder::new().name("net-shares".into()).spawn(move || {
        let res = list_host_shares_live(&host_owned, resolved_addr.as_deref());
        let mut st = lock();
        let c = st.shares.entry(key).or_default();
        c.scanning = false;
        c.at = Some(Instant::now());
        match res {
            Ok(v) => {
                c.shares = v;
                c.error = None;
            }
            Err(e) => {
                c.shares.clear();
                c.error = Some(e);
            }
        }
        drop(st);
        wake();
    });
    if spawned.is_err() {
        if let Some(c) = lock().shares.get_mut(&host_key(host)) {
            c.scanning = false;
        }
    }
}

pub fn cached_shares(host: &str) -> ShareView {
    let st = lock();
    match st.shares.get(&host_key(host)) {
        Some(c) => ShareView { shares: c.shares.clone(), scanning: c.scanning, error: c.error.clone() },
        None => ShareView::default(),
    }
}

// ---------------------------------------------------------------------------
// Pure helpers (URIs, keys, parsing)
// ---------------------------------------------------------------------------

/// Comparison key for a host: lower case, no trailing dot, no `.local`, no IPv6 brackets.
pub fn host_key(host: &str) -> String {
    let h = host.trim().trim_matches(|c| c == '[' || c == ']').trim_end_matches('.').to_ascii_lowercase();
    h.strip_suffix(".local").map(str::to_string).unwrap_or(h)
}

/// Display name for a bare host (`server.local` -> `server`).
pub fn friendly_host(host: &str) -> String {
    let h = host.trim().trim_end_matches('.');
    if h.parse::<std::net::IpAddr>().is_ok() {
        return h.to_string();
    }
    let lower = h.to_ascii_lowercase();
    if lower.ends_with(".local") {
        h[..h.len() - 6].to_string()
    } else {
        h.to_string()
    }
}

/// Strictly validate a network host / IP address before passing it to `smbclient` or
/// building an `smb://` URI: must be non-empty, <= 253 bytes, never start with `-`,
/// contain only `[A-Za-z0-9._:-]`, and include at least one ASCII alphanumeric character.
pub fn is_valid_smb_host(host: &str) -> bool {
    let h = host.trim();
    if h.is_empty() || h.len() > 253 || h.starts_with('-') {
        return false;
    }
    let mut has_alnum = false;
    for b in h.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' => has_alnum = true,
            b'.' | b'_' | b':' | b'-' => {}
            _ => return false,
        }
    }
    has_alnum
}

fn host_authority(host: &str) -> String {
    let h = host.trim().trim_matches(|c| c == '[' || c == ']');
    if h.contains(':') {
        format!("[{h}]")
    } else {
        h.to_string()
    }
}

/// `smb://<host>/` (IPv6 literals are bracketed).
pub fn host_uri(host: &str) -> String {
    format!("smb://{}/", host_authority(host))
}

/// `smb://<host>/<share>/` with the share percent-encoded.
pub fn share_uri(host: &str, share: &str) -> String {
    format!("smb://{}/{}/", host_authority(host), crate::netmap::percent_encode_segment(share))
}

/// Host part of a host-only SMB address (`smb://host[:port]/`, `\\host`, `//host`), else `None`.
pub fn host_only_target(text: &str) -> Option<String> {
    let t = text.trim().trim_matches('"').trim();
    let rest = if t.len() >= 6 && t[..6].eq_ignore_ascii_case("smb://") {
        t[6..].to_string()
    } else {
        let r = t.strip_prefix("\\\\").or_else(|| t.strip_prefix("//"))?;
        r.replace('\\', "/")
    };
    let (authority, path) = rest.split_once('/').unwrap_or((rest.as_str(), ""));
    if path.split('/').any(|s| !s.is_empty()) {
        return None;
    }
    let host = parse_authority_host(authority)?;
    Some(host)
}

/// Strip `user@` and `:port` from a URI authority.
fn parse_authority_host(authority: &str) -> Option<String> {
    let hp = authority.rsplit_once('@').map(|(_, h)| h).unwrap_or(authority);
    let host = if let Some(s) = hp.strip_prefix('[') {
        s.split_once(']').map(|(h, _)| h).unwrap_or(s)
    } else {
        hp.split_once(':').map(|(h, _)| h).unwrap_or(hp)
    };
    let host = crate::netmap::percent_decode(host.trim());
    is_valid_smb_host(&host).then_some(host)
}

/// Merge duplicates (same host key or same address), keep first-seen order.
pub fn dedup_hosts(list: Vec<SmbHost>) -> Vec<SmbHost> {
    let mut out: Vec<SmbHost> = Vec::new();
    for h in list {
        let k = host_key(&h.host);
        let pos = out.iter().position(|o| {
            host_key(&o.host) == k
                || (h.address.is_some() && o.address == h.address)
                || host_key(&o.name) == host_key(&h.name) && !h.name.is_empty()
        });
        match pos {
            Some(i) => {
                if out[i].address.is_none() {
                    out[i].address = h.address.clone();
                }
            }
            None => out.push(h),
        }
    }
    out
}

/// Split one `gio list -a ...` line into (name, attributes).
fn gio_line_attrs(line: &str) -> Option<(String, HashMap<String, String>)> {
    let cols: Vec<&str> = line.splitn(4, '\t').collect();
    if cols.len() < 4 {
        return None;
    }
    let mut attrs = HashMap::new();
    let tail = cols[3].trim_end();
    let tail = tail.strip_prefix("standard::").unwrap_or(tail);
    for part in tail.split(" standard::") {
        if let Some((k, v)) = part.split_once('=') {
            attrs.insert(k.to_string(), v.to_string());
        }
    }
    Some((cols[0].to_string(), attrs))
}

/// Parse `gio list -a standard::display-name,standard::target-uri network://`.
pub fn parse_gio_network(out: &str) -> Vec<SmbHost> {
    let mut hosts = Vec::new();
    for line in out.lines() {
        let Some((raw, attrs)) = gio_line_attrs(line) else { continue };
        let Some(target) = attrs.get("target-uri") else { continue };
        if target.len() < 6 || !target[..6].eq_ignore_ascii_case("smb://") {
            continue;
        }
        let authority = target[6..].split('/').next().unwrap_or("");
        let Some(host) = parse_authority_host(authority) else { continue };
        let name = attrs
            .get("display-name")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| if raw.is_empty() { friendly_host(&host) } else { raw });
        hosts.push(SmbHost { name, host, address: None });
    }
    hosts
}

fn visible_share(name: &str) -> bool {
    !name.is_empty() && !name.ends_with('$')
}

/// Parse `gio list -a standard::display-name,standard::target-uri smb://<host>/`.
pub fn parse_gio_shares(host: &str, out: &str) -> Vec<SmbShare> {
    let mut seen = HashSet::new();
    let mut shares = Vec::new();
    for line in out.lines() {
        let Some((raw, attrs)) = gio_line_attrs(line) else { continue };
        let from_uri = attrs.get("target-uri").and_then(|u| {
            let rest = u.get(6..)?;
            let (_, path) = rest.split_once('/')?;
            let seg = path.split('/').find(|s| !s.is_empty())?;
            Some(crate::netmap::percent_decode(seg))
        });
        let name = from_uri
            .or_else(|| attrs.get("display-name").cloned())
            .unwrap_or(raw)
            .trim()
            .to_string();
        if visible_share(&name) && seen.insert(name.to_lowercase()) {
            shares.push(SmbShare { uri: share_uri(host, &name), name });
        }
    }
    shares
}

/// Parse `smbclient -g -N -L <host>` (`Disk|name|comment`).
pub fn parse_smbclient_shares(host: &str, out: &str) -> Vec<SmbShare> {
    let mut seen = HashSet::new();
    let mut shares = Vec::new();
    for line in out.lines() {
        let mut cols = line.splitn(3, '|');
        if cols.next() != Some("Disk") {
            continue;
        }
        let name = cols.next().unwrap_or("").trim().to_string();
        if visible_share(&name) && seen.insert(name.to_lowercase()) {
            shares.push(SmbShare { uri: share_uri(host, &name), name });
        }
    }
    shares
}

// ---------------------------------------------------------------------------
// Live sources (never reached while `live_blocked()`)
// ---------------------------------------------------------------------------

/// Run a command with a deadline; kills the child (by its own pid) when it overruns.
fn run_bounded(cmd: &mut Command, budget: Duration) -> Option<(bool, String, String)> {
    let mut child = cmd
        .env("LC_ALL", "C.UTF-8")
        .env_remove("LANGUAGE")
        .env_remove("LC_MESSAGES")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let mut so = child.stdout.take()?;
    let mut se = child.stderr.take()?;
    let t_out = thread::spawn(move || {
        let mut s = String::new();
        let _ = so.read_to_string(&mut s);
        s
    });
    let t_err = thread::spawn(move || {
        let mut s = String::new();
        let _ = se.read_to_string(&mut s);
        s
    });
    let start = Instant::now();
    let ok = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st.success(),
            Ok(None) if start.elapsed() < budget => thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break false;
            }
        }
    };
    let out = t_out.join().unwrap_or_default();
    let err = t_err.join().unwrap_or_default();
    Some((ok, out, err))
}

fn gio_network_hosts(budget: Duration) -> Vec<SmbHost> {
    if live_blocked() {
        return Vec::new();
    }
    match run_bounded(
        Command::new("gio").args(["list", "-a", "standard::display-name,standard::target-uri", "--", "network://"]),
        budget,
    ) {
        Some((_, out, _)) => parse_gio_network(&out),
        None => Vec::new(),
    }
}

/// Returns `true` when `gio list` failed because the SMB location is not yet mounted.
pub(crate) fn is_not_mounted_error(err: &str) -> bool {
    err.to_ascii_lowercase().contains("not mounted")
}

/// Extract the last meaningful stderr/stdout line and strip any leading `gio: ` prefix.
pub(crate) fn clean_gio_error(err: &str) -> String {
    let line = err
        .lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty() && !l.starts_with("Error creating proxy"))
        .unwrap_or("");
    line.strip_prefix("gio: ").unwrap_or(line).trim().to_string()
}

/// Build the user-facing error when share listing fails, preferring the real mount or
/// `smbclient` reason over a raw `"The specified location is not mounted"` message.
pub(crate) fn format_share_list_error(
    host: &str,
    list_err: &str,
    mount_err: &str,
    smb_err: &str,
) -> String {
    let fhost = friendly_host(host);
    let l_clean = clean_gio_error(list_err);
    let m_clean = clean_gio_error(mount_err);
    let s_clean = clean_gio_error(smb_err);

    let chosen = if !l_clean.is_empty() && !is_not_mounted_error(&l_clean) {
        l_clean
    } else if !m_clean.is_empty() && !is_not_mounted_error(&m_clean) {
        m_clean
    } else if !s_clean.is_empty() && !is_not_mounted_error(&s_clean) {
        s_clean
    } else if is_not_mounted_error(&l_clean) || is_not_mounted_error(&m_clean) {
        return format!(
            "Could not list shared folders on {fhost}: could not connect to the server (it may be offline or require sign-in)."
        );
    } else {
        String::new()
    };

    if chosen.is_empty() {
        format!("No shared folders were found on {fhost}.")
    } else {
        format!("Could not list shared folders on {fhost}: {chosen}")
    }
}

/// List shares at `uri` via `gio list`; if listing fails (e.g. `"The specified location
/// is not mounted"`), attempt `gio mount <uri>` (then `gio mount -a <uri>` fallback)
/// with bounded timeouts and retry listing.
fn try_gio_list_with_mount(host: &str, uri: &str) -> (Option<Vec<SmbShare>>, String, String) {
    let attrs = "standard::display-name,standard::target-uri";
    let mut list_err = String::new();
    let mut mount_err = String::new();

    if let Some((ok, out, err)) =
        run_bounded(Command::new("gio").args(["list", "-a", attrs, "--", uri]), SHARE_BUDGET)
    {
        if ok {
            return (Some(parse_gio_shares(host, &out)), list_err, mount_err);
        }
        list_err = clean_gio_error(&err);
    }

    // Mount the SMB browse target first (non-anonymous first so saved credentials / default
    // negotiation work, then explicit `-a` anonymous fallback).
    let mut mounted = false;
    if let Some((ok, out, err)) =
        run_bounded(Command::new("gio").args(["mount", "--", uri]), MOUNT_BUDGET)
    {
        let whole = format!("{out}\n{err}");
        if ok || whole.to_ascii_lowercase().contains("already mounted") {
            mounted = true;
        } else {
            mount_err = clean_gio_error(if err.trim().is_empty() { &out } else { &err });
        }
    }
    if !mounted {
        if let Some((ok, out, err)) =
            run_bounded(Command::new("gio").args(["mount", "-a", "--", uri]), MOUNT_BUDGET)
        {
            let whole = format!("{out}\n{err}");
            if ok || whole.to_ascii_lowercase().contains("already mounted") {
                mounted = true;
            } else if mount_err.is_empty() {
                mount_err = clean_gio_error(if err.trim().is_empty() { &out } else { &err });
            }
        }
    }

    // Retry listing after mount (with one brief pause if GVFS is still registering the mount).
    for attempt in 0..2 {
        if let Some((ok, out, err)) =
            run_bounded(Command::new("gio").args(["list", "-a", attrs, "--", uri]), SHARE_BUDGET)
        {
            if ok {
                return (Some(parse_gio_shares(host, &out)), String::new(), mount_err);
            }
            list_err = clean_gio_error(&err);
            if attempt == 0 && mounted && is_not_mounted_error(&list_err) {
                thread::sleep(Duration::from_millis(150));
                continue;
            }
        }
        break;
    }

    (None, list_err, mount_err)
}

fn list_host_shares_live(host: &str, resolved_addr: Option<&str>) -> Result<Vec<SmbShare>, String> {
    if live_blocked() {
        return Err("Network browsing is disabled in test/automation mode.".into());
    }
    let host = host.trim();
    if !is_valid_smb_host(host) {
        return Err("Invalid network host name.".into());
    }
    let uri = host_uri(host);
    let (mut listed, mut list_err, mut mount_err) = try_gio_list_with_mount(host, &uri);
    if let Some(v) = listed.as_ref().filter(|v| !v.is_empty()) {
        return Ok(v.clone());
    }

    // If Avahi resolved a concrete IP address (e.g. for a `.local` mDNS host), retry via IP.
    let alt_addr = resolved_addr
        .map(str::trim)
        .filter(|a| is_valid_smb_host(a) && host_key(a) != host_key(host));
    if let Some(addr) = alt_addr {
        let addr_uri = host_uri(addr);
        let (alt_listed, alt_list_err, alt_mount_err) = try_gio_list_with_mount(host, &addr_uri);
        if let Some(v) = alt_listed.as_ref().filter(|v| !v.is_empty()) {
            return Ok(v.clone());
        }
        if listed.is_none() {
            listed = alt_listed;
        }
        if (list_err.is_empty() || is_not_mounted_error(&list_err)) && !alt_list_err.is_empty() {
            list_err = alt_list_err;
        }
        if mount_err.is_empty() && !alt_mount_err.is_empty() {
            mount_err = alt_mount_err;
        }
    }

    let mut smb_err = String::new();
    for target in std::iter::once(host).chain(alt_addr) {
        if let Some((_, out, err)) =
            run_bounded(Command::new("smbclient").args(["-g", "-N", "-L", target]), SHARE_BUDGET)
        {
            let v = parse_smbclient_shares(host, &out);
            if !v.is_empty() {
                return Ok(v);
            }
            if smb_err.is_empty() {
                smb_err = clean_gio_error(&err);
            }
        }
    }

    if listed.is_some() {
        return Err(format!("No shared folders were found on {}.", friendly_host(host)));
    }
    Err(format_share_list_error(host, &list_err, &mount_err, &smb_err))
}

// ---------------------------------------------------------------------------
// Minimal D-Bus client (system bus, Avahi only)
// ---------------------------------------------------------------------------

const AVAHI_DEST: &str = "org.freedesktop.Avahi";
const AVAHI_SERVER: &str = "org.freedesktop.Avahi.Server";
const AVAHI_BROWSER: &str = "org.freedesktop.Avahi.ServiceBrowser";
const SMB_TYPE: &str = "_smb._tcp";

/// Little-endian D-Bus marshaller (offsets are relative to an 8-aligned start).
#[derive(Default)]
struct Wr {
    b: Vec<u8>,
}

impl Wr {
    fn pad(&mut self, n: usize) {
        while !self.b.len().is_multiple_of(n) {
            self.b.push(0);
        }
    }
    fn u8(&mut self, v: u8) {
        self.b.push(v);
    }
    fn u32(&mut self, v: u32) {
        self.pad(4);
        self.b.extend_from_slice(&v.to_le_bytes());
    }
    fn i32(&mut self, v: i32) {
        self.u32(v as u32);
    }
    fn str(&mut self, s: &str) {
        self.u32(s.len() as u32);
        self.b.extend_from_slice(s.as_bytes());
        self.b.push(0);
    }
    fn sig(&mut self, s: &str) {
        self.b.push(s.len() as u8);
        self.b.extend_from_slice(s.as_bytes());
        self.b.push(0);
    }
}

/// Typed body arguments for the few calls we make.
enum Arg<'a> {
    I(i32),
    U(u32),
    S(&'a str),
}

fn build_call(serial: u32, path: &str, iface: Option<&str>, member: &str, dest: &str, args: &[Arg]) -> Vec<u8> {
    let mut body = Wr::default();
    let mut signature = String::new();
    for a in args {
        match a {
            Arg::I(v) => {
                signature.push('i');
                body.i32(*v);
            }
            Arg::U(v) => {
                signature.push('u');
                body.u32(*v);
            }
            Arg::S(s) => {
                signature.push('s');
                body.str(s);
            }
        }
    }
    let mut m = Wr::default();
    m.u8(b'l');
    m.u8(1); // METHOD_CALL
    m.u8(0);
    m.u8(1);
    m.u32(body.b.len() as u32);
    m.u32(serial);
    m.u32(0); // header fields length, patched below
    let fields_start = m.b.len();
    let field = |m: &mut Wr, code: u8, ty: &str, val: &str| {
        m.pad(8);
        m.u8(code);
        m.sig(ty);
        if ty == "g" {
            m.sig(val);
        } else {
            m.str(val);
        }
    };
    field(&mut m, 1, "o", path);
    if let Some(i) = iface {
        field(&mut m, 2, "s", i);
    }
    field(&mut m, 3, "s", member);
    field(&mut m, 6, "s", dest);
    if !signature.is_empty() {
        field(&mut m, 8, "g", &signature);
    }
    let flen = (m.b.len() - fields_start) as u32;
    m.b[12..16].copy_from_slice(&flen.to_le_bytes());
    m.pad(8);
    m.b.extend_from_slice(&body.b);
    m.b
}

/// D-Bus unmarshaller over one byte slice (both byte orders).
struct Rd<'a> {
    b: &'a [u8],
    p: usize,
    le: bool,
}

impl<'a> Rd<'a> {
    fn align(&mut self, n: usize) -> Option<()> {
        let np = self.p.div_ceil(n) * n;
        (np <= self.b.len()).then(|| self.p = np)
    }
    fn u8(&mut self) -> Option<u8> {
        let v = *self.b.get(self.p)?;
        self.p += 1;
        Some(v)
    }
    fn u16(&mut self) -> Option<u16> {
        self.align(2)?;
        let s: [u8; 2] = self.b.get(self.p..self.p + 2)?.try_into().ok()?;
        self.p += 2;
        Some(if self.le { u16::from_le_bytes(s) } else { u16::from_be_bytes(s) })
    }
    fn u32(&mut self) -> Option<u32> {
        self.align(4)?;
        let s: [u8; 4] = self.b.get(self.p..self.p + 4)?.try_into().ok()?;
        self.p += 4;
        Some(if self.le { u32::from_le_bytes(s) } else { u32::from_be_bytes(s) })
    }
    fn i32(&mut self) -> Option<i32> {
        self.u32().map(|v| v as i32)
    }
    fn str(&mut self) -> Option<String> {
        let n = self.u32()? as usize;
        let s = self.b.get(self.p..self.p + n)?;
        self.p += n + 1;
        Some(String::from_utf8_lossy(s).into_owned())
    }
    fn sig(&mut self) -> Option<String> {
        let n = self.u8()? as usize;
        let s = self.b.get(self.p..self.p + n)?;
        self.p += n + 1;
        Some(String::from_utf8_lossy(s).into_owned())
    }
}

/// One parsed incoming message.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Msg {
    kind: u8,
    reply_serial: Option<u32>,
    path: String,
    iface: String,
    member: String,
    signature: String,
    le: bool,
    body: Vec<u8>,
}

/// Total length of the message at the start of `buf`, once its fixed header is in.
fn msg_len(buf: &[u8]) -> Option<usize> {
    if buf.len() < 16 {
        return None;
    }
    let le = buf[0] == b'l';
    let rd = |o: usize| {
        let s: [u8; 4] = buf[o..o + 4].try_into().unwrap_or([0; 4]);
        (if le { u32::from_le_bytes(s) } else { u32::from_be_bytes(s) }) as usize
    };
    let body = rd(4);
    let fields = rd(12);
    Some((16 + fields).div_ceil(8) * 8 + body)
}

fn parse_msg(buf: &[u8]) -> Option<Msg> {
    let le = match buf.first()? {
        b'l' => true,
        b'B' => false,
        _ => return None,
    };
    let mut r = Rd { b: buf, p: 1, le };
    let kind = r.u8()?;
    r.p = 4;
    let body_len = r.u32()? as usize;
    let _serial = r.u32()?;
    let flen = r.u32()? as usize;
    let fend = 16 + flen;
    let mut m = Msg { kind, le, ..Default::default() };
    while r.p < fend {
        r.align(8)?;
        if r.p >= fend {
            break;
        }
        let code = r.u8()?;
        let ty = r.sig()?;
        match ty.as_str() {
            "s" | "o" => {
                let v = r.str()?;
                match code {
                    1 => m.path = v,
                    2 => m.iface = v,
                    3 => m.member = v,
                    _ => {}
                }
            }
            "u" => {
                let v = r.u32()?;
                if code == 5 {
                    m.reply_serial = Some(v);
                }
            }
            "g" => {
                let v = r.sig()?;
                if code == 8 {
                    m.signature = v;
                }
            }
            _ => return None,
        }
    }
    let bstart = fend.div_ceil(8) * 8;
    m.body = buf.get(bstart..bstart + body_len)?.to_vec();
    Some(m)
}

impl Msg {
    fn rd(&self) -> Rd<'_> {
        Rd { b: &self.body, p: 0, le: self.le }
    }
}

/// `ItemNew` body `iissssu` -> (interface, protocol, name, type, domain).
fn parse_item_new(m: &Msg) -> Option<(i32, i32, String, String, String)> {
    if !m.signature.starts_with("iisss") {
        return None;
    }
    let mut r = m.rd();
    Some((r.i32()?, r.i32()?, r.str()?, r.str()?, r.str()?))
}

/// `ResolveService` reply `iissssisqaayu` -> (host name, address).
fn parse_resolve_reply(m: &Msg) -> Option<(String, String)> {
    if !m.signature.starts_with("iissssis") {
        return None;
    }
    let mut r = m.rd();
    r.i32()?;
    r.i32()?;
    r.str()?;
    r.str()?;
    r.str()?;
    let host = r.str()?;
    r.i32()?;
    let addr = r.str()?;
    let _port = r.u16();
    Some((host, addr))
}

struct Bus {
    s: UnixStream,
    buf: Vec<u8>,
    serial: u32,
}

impl Bus {
    fn connect_system(deadline: Instant) -> Option<Self> {
        let path = env::var("DBUS_SYSTEM_BUS_ADDRESS")
            .ok()
            .and_then(|a| {
                a.split(';')
                    .filter_map(|e| e.strip_prefix("unix:"))
                    .flat_map(|e| e.split(','))
                    .find_map(|kv| kv.strip_prefix("path=").map(str::to_string))
            })
            .unwrap_or_else(|| "/run/dbus/system_bus_socket".into());
        let mut s = UnixStream::connect(path).ok()?;
        s.set_write_timeout(Some(Duration::from_millis(500))).ok()?;
        let uid = unsafe { libc::geteuid() }.to_string();
        let hex: String = uid.bytes().map(|b| format!("{b:02x}")).collect();
        s.write_all(format!("\0AUTH EXTERNAL {hex}\r\n").as_bytes()).ok()?;
        let mut bus = Bus { s, buf: Vec::new(), serial: 0 };
        let line = bus.read_line(deadline)?;
        if !line.starts_with("OK") {
            return None;
        }
        bus.s.write_all(b"BEGIN\r\n").ok()?;
        let hello = bus.call("/org/freedesktop/DBus", Some("org.freedesktop.DBus"), "Hello", "org.freedesktop.DBus", &[])?;
        bus.wait_reply(hello, deadline, |_| {})?;
        Some(bus)
    }

    fn fill(&mut self, deadline: Instant) -> Option<()> {
        let left = deadline.checked_duration_since(Instant::now())?;
        if left.is_zero() {
            return None;
        }
        self.s.set_read_timeout(Some(left.max(Duration::from_millis(1)))).ok()?;
        let mut chunk = [0u8; 8192];
        match self.s.read(&mut chunk) {
            Ok(0) | Err(_) => None,
            Ok(n) => {
                self.buf.extend_from_slice(&chunk[..n]);
                Some(())
            }
        }
    }

    fn read_line(&mut self, deadline: Instant) -> Option<String> {
        loop {
            if let Some(i) = self.buf.windows(2).position(|w| w == b"\r\n") {
                let line = String::from_utf8_lossy(&self.buf[..i]).into_owned();
                self.buf.drain(..i + 2);
                return Some(line);
            }
            self.fill(deadline)?;
        }
    }

    fn next_msg(&mut self, deadline: Instant) -> Option<Msg> {
        loop {
            if let Some(n) = msg_len(&self.buf) {
                if n > 64 * 1024 * 1024 {
                    return None;
                }
                if self.buf.len() >= n {
                    let raw: Vec<u8> = self.buf.drain(..n).collect();
                    return parse_msg(&raw);
                }
            }
            self.fill(deadline)?;
        }
    }

    fn call(&mut self, path: &str, iface: Option<&str>, member: &str, dest: &str, args: &[Arg]) -> Option<u32> {
        self.serial += 1;
        let msg = build_call(self.serial, path, iface, member, dest, args);
        self.s.write_all(&msg).ok()?;
        Some(self.serial)
    }

    /// Wait for the reply to `serial`; other messages go to `other`.
    fn wait_reply(&mut self, serial: u32, deadline: Instant, mut other: impl FnMut(Msg)) -> Option<Msg> {
        loop {
            let m = self.next_msg(deadline)?;
            if m.reply_serial == Some(serial) {
                return (m.kind == 2).then_some(m);
            }
            other(m);
        }
    }
}

/// Browse `_smb._tcp` through Avahi and resolve each service to a host name.
fn avahi_browse_smb(budget: Duration) -> Option<Vec<SmbHost>> {
    if live_blocked() {
        return None;
    }
    let deadline = Instant::now() + budget;
    let mut bus = Bus::connect_system(deadline)?;
    let rule = format!("type='signal',sender='{AVAHI_DEST}',interface='{AVAHI_BROWSER}'");
    let add = bus.call("/org/freedesktop/DBus", Some("org.freedesktop.DBus"), "AddMatch", "org.freedesktop.DBus", &[Arg::S(&rule)])?;
    bus.wait_reply(add, deadline, |_| {})?;
    let mut early: Vec<Msg> = Vec::new();
    let new = bus.call(
        "/",
        Some(AVAHI_SERVER),
        "ServiceBrowserNew",
        AVAHI_DEST,
        &[Arg::I(-1), Arg::I(-1), Arg::S(SMB_TYPE), Arg::S("local"), Arg::U(0)],
    )?;
    let reply = bus.wait_reply(new, deadline, |m| early.push(m))?;
    let browser = reply.rd().str()?;

    // (name, interface, protocol) of every service, first sighting wins.
    let mut services: Vec<(String, i32, i32)> = Vec::new();
    let take = |m: &Msg, services: &mut Vec<(String, i32, i32)>| -> bool {
        if m.kind != 4 || m.path != browser || m.iface != AVAHI_BROWSER {
            return false;
        }
        match m.member.as_str() {
            "ItemNew" => {
                if let Some((i, p, name, ty, _)) = parse_item_new(m) {
                    if ty == SMB_TYPE && !services.iter().any(|s| s.0 == name) {
                        services.push((name, i, p));
                    }
                }
                false
            }
            "AllForNow" | "Failure" => true,
            _ => false,
        }
    };
    let mut done = false;
    for m in &early {
        done |= take(m, &mut services);
    }
    while !done {
        match bus.next_msg(deadline) {
            Some(m) => done = take(&m, &mut services),
            None => break,
        }
    }

    // Resolve all services in one pipelined round (short extra budget).
    let rdead = Instant::now() + Duration::from_millis(1000);
    let mut pending: HashMap<u32, String> = HashMap::new();
    for (name, i, p) in &services {
        if let Some(sn) = bus.call(
            "/",
            Some(AVAHI_SERVER),
            "ResolveService",
            AVAHI_DEST,
            &[Arg::I(*i), Arg::I(*p), Arg::S(name), Arg::S(SMB_TYPE), Arg::S("local"), Arg::I(-1), Arg::U(0)],
        ) {
            pending.insert(sn, name.clone());
        }
    }
    let mut resolved: HashMap<String, (String, String)> = HashMap::new();
    while !pending.is_empty() {
        let Some(m) = bus.next_msg(rdead) else { break };
        if let Some(name) = m.reply_serial.and_then(|s| pending.remove(&s)) {
            if m.kind == 2 {
                if let Some(hr) = parse_resolve_reply(&m) {
                    resolved.insert(name, hr);
                }
            }
        }
    }
    let _ = bus.call(&browser, Some(AVAHI_BROWSER), "Free", AVAHI_DEST, &[]);
    Some(hosts_from_services(&services.into_iter().map(|s| s.0).collect::<Vec<_>>(), &resolved))
}

/// Turn browsed service names (+ resolved host / address) into hosts.
/// Unresolved names are kept only when they look like a host name (`<name>.local`).
fn hosts_from_services(names: &[String], resolved: &HashMap<String, (String, String)>) -> Vec<SmbHost> {
    let mut out = Vec::new();
    for name in names {
        match resolved.get(name) {
            Some((host, addr)) if !host.is_empty() => out.push(SmbHost {
                name: name.clone(),
                host: host.trim_end_matches('.').to_string(),
                address: (!addr.is_empty()).then(|| addr.clone()),
            }),
            _ => {
                if !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
                    out.push(SmbHost { name: name.clone(), host: format!("{name}.local"), address: None });
                }
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn h(name: &str, host: &str, addr: Option<&str>) -> SmbHost {
        SmbHost { name: name.into(), host: host.into(), address: addr.map(str::to_string) }
    }

    #[test]
    fn gate_blocks_live_network_in_unit_tests() {
        assert!(live_blocked());
        assert!(gio_network_hosts(Duration::from_millis(10)).is_empty());
        assert!(avahi_browse_smb(Duration::from_millis(10)).is_none());
        assert!(list_host_shares_live("server-a.local", None).is_err());
    }

    #[test]
    fn parses_gio_network_listing() {
        let out = "dnssd-server-server-a._smb._tcp\t0\t(shortcut)\tstandard::display-name=server-a standard::target-uri=smb://server-a.local:445/\n\
                   smb-root\t0\t(shortcut)\tstandard::display-name=Workgroup Network standard::target-uri=smb:///\n\
                   dnssd-server-box._sftp-ssh._tcp\t0\t(shortcut)\tstandard::display-name=box standard::target-uri=sftp://box.local/\n\
                   dnssd-server-My NAS._smb._tcp\t0\t(shortcut)\tstandard::display-name=My NAS standard::target-uri=smb://user@[fe80::1]:445/\n\
                   garbage line\n";
        let hosts = parse_gio_network(out);
        assert_eq!(hosts, vec![h("server-a", "server-a.local", None), h("My NAS", "fe80::1", None)]);
        assert_eq!(hosts[1].uri(), "smb://[fe80::1]/");
    }

    #[test]
    fn parses_gio_share_listing_and_hides_admin_shares() {
        let out = "Media Files\t0\t(mountable)\tstandard::display-name=Media Files standard::target-uri=smb://server-a.local/Media%20Files\n\
                   Backup\t0\t(mountable)\tstandard::display-name=Backup standard::target-uri=smb://server-a.local/Backup\n\
                   IPC$\t0\t(mountable)\tstandard::display-name=IPC$ standard::target-uri=smb://server-a.local/IPC%24\n\
                   backup\t0\t(mountable)\tstandard::display-name=backup standard::target-uri=smb://server-a.local/backup\n";
        let shares = parse_gio_shares("server-a.local", out);
        assert_eq!(
            shares,
            vec![
                SmbShare { name: "Media Files".into(), uri: "smb://server-a.local/Media%20Files/".into() },
                SmbShare { name: "Backup".into(), uri: "smb://server-a.local/Backup/".into() },
            ]
        );
    }

    #[test]
    fn parses_smbclient_grepable_listing() {
        let out = "Disk|Media Files|\nDisk|Docs|team docs\nIPC|IPC$|IPC Service (server-a)\nDisk|print$|Printer Drivers\nSMB1 disabled -- no workgroup available\n";
        let names: Vec<String> = parse_smbclient_shares("10.0.0.5", out).into_iter().map(|s| s.name).collect();
        assert_eq!(names, vec!["Media Files", "Docs"]);
        assert_eq!(parse_smbclient_shares("10.0.0.5", out)[1].uri, "smb://10.0.0.5/Docs/");
    }

    #[test]
    fn dedups_hosts_by_name_local_suffix_and_address() {
        let list = vec![
            h("server-a", "server-a.local", Some("10.0.0.5")),
            h("server-a", "SERVER-A.local.", None),
            h("other", "server-a", None),
            h("byip", "10.0.0.5", Some("10.0.0.5")),
            h("server-b", "server-b.local", None),
        ];
        let out = dedup_hosts(list);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].host, "server-a.local");
        assert_eq!(out[1].host, "server-b.local");
    }

    #[test]
    fn builds_and_parses_host_uris() {
        assert_eq!(host_uri("server-a.local"), "smb://server-a.local/");
        assert_eq!(host_uri("fe80::1"), "smb://[fe80::1]/");
        assert_eq!(share_uri("server-a", "My Share"), "smb://server-a/My%20Share/");
        assert_eq!(host_only_target("smb://server-a.local/"), Some("server-a.local".into()));
        assert_eq!(host_only_target("SMB://user@server-a:445"), Some("server-a".into()));
        assert_eq!(host_only_target("\\\\server-a"), Some("server-a".into()));
        assert_eq!(host_only_target("\\\\server-a\\"), Some("server-a".into()));
        assert_eq!(host_only_target("//10.0.0.5/"), Some("10.0.0.5".into()));
        assert_eq!(host_only_target("smb://[fe80::1]:445/"), Some("fe80::1".into()));
        assert_eq!(host_only_target("smb://server-a/share"), None);
        assert_eq!(host_only_target("\\\\server-a\\share"), None);
        assert_eq!(host_only_target("/home"), None);
        assert_eq!(host_key("Server-A.local."), "server-a");
        assert_eq!(friendly_host("server-a.local"), "server-a");
        assert_eq!(friendly_host("10.0.0.5"), "10.0.0.5");
    }

    #[test]
    fn dbus_call_roundtrips_through_parser() {
        let raw = build_call(
            7,
            "/",
            Some(AVAHI_SERVER),
            "ServiceBrowserNew",
            AVAHI_DEST,
            &[Arg::I(-1), Arg::I(-1), Arg::S(SMB_TYPE), Arg::S("local"), Arg::U(0)],
        );
        assert_eq!(raw.len() % 4, 0);
        assert_eq!(msg_len(&raw), Some(raw.len()));
        let m = parse_msg(&raw).expect("parse");
        assert_eq!(m.kind, 1);
        assert_eq!(m.path, "/");
        assert_eq!(m.iface, AVAHI_SERVER);
        assert_eq!(m.member, "ServiceBrowserNew");
        assert_eq!(m.signature, "iissu");
        let mut r = m.rd();
        assert_eq!(r.i32(), Some(-1));
        assert_eq!(r.i32(), Some(-1));
        assert_eq!(r.str().as_deref(), Some(SMB_TYPE));
        assert_eq!(r.str().as_deref(), Some("local"));
        assert_eq!(r.u32(), Some(0));
    }

    /// Hand-built `ItemNew` signal and `ResolveService` reply as Avahi sends them.
    fn fake_msg(kind: u8, path: &str, member: &str, sig: &str, reply: Option<u32>, body: Wr) -> Vec<u8> {
        let mut m = Wr::default();
        m.u8(b'l');
        m.u8(kind);
        m.u8(0);
        m.u8(1);
        m.u32(body.b.len() as u32);
        m.u32(99);
        m.u32(0);
        let fs = m.b.len();
        m.pad(8);
        m.u8(1);
        m.sig("o");
        m.str(path);
        m.pad(8);
        m.u8(2);
        m.sig("s");
        m.str(AVAHI_BROWSER);
        m.pad(8);
        m.u8(3);
        m.sig("s");
        m.str(member);
        if let Some(rs) = reply {
            m.pad(8);
            m.u8(5);
            m.sig("u");
            m.u32(rs);
        }
        m.pad(8);
        m.u8(8);
        m.sig("g");
        m.sig(sig);
        let flen = (m.b.len() - fs) as u32;
        m.b[12..16].copy_from_slice(&flen.to_le_bytes());
        m.pad(8);
        m.b.extend_from_slice(&body.b);
        m.b
    }

    #[test]
    fn parses_avahi_item_new_and_resolve_reply() {
        let mut b = Wr::default();
        b.i32(2);
        b.i32(0);
        b.str("server-a");
        b.str(SMB_TYPE);
        b.str("local");
        b.u32(4);
        let raw = fake_msg(4, "/Client1/ServiceBrowser1", "ItemNew", "iissssu", None, b);
        let m = parse_msg(&raw).unwrap();
        assert_eq!(m.member, "ItemNew");
        assert_eq!(parse_item_new(&m), Some((2, 0, "server-a".into(), SMB_TYPE.into(), "local".into())));

        let mut b = Wr::default();
        b.i32(2);
        b.i32(0);
        b.str("server-a");
        b.str(SMB_TYPE);
        b.str("local");
        b.str("server-a.local");
        b.i32(0);
        b.str("10.0.0.5");
        b.pad(2);
        b.b.extend_from_slice(&445u16.to_le_bytes());
        let raw = fake_msg(2, "/", "ResolveService", "iissssisqaayu", Some(5), b);
        let m = parse_msg(&raw).unwrap();
        assert_eq!(m.reply_serial, Some(5));
        assert_eq!(parse_resolve_reply(&m), Some(("server-a.local".into(), "10.0.0.5".into())));
    }

    #[test]
    fn unresolved_services_keep_only_host_like_names() {
        let mut resolved = HashMap::new();
        resolved.insert("Office Files".to_string(), ("filebox.local.".to_string(), "10.0.0.9".to_string()));
        let names = vec!["Office Files".to_string(), "server-c".to_string(), "Weird Name".to_string()];
        let out = hosts_from_services(&names, &resolved);
        assert_eq!(
            out,
            vec![
                h("Office Files", "filebox.local", Some("10.0.0.9")),
                h("server-c", "server-c.local", None),
            ]
        );
    }

    #[test]
    fn parses_mock_file() {
        let m = parse_mock(r#"{"hosts":[{"host":"server-a.local"},{"name":"B","host":"10.0.0.6"},{"host":""}],"shares":{"server-a.local":["Docs"]}}"#).unwrap();
        assert_eq!(m.hosts, vec![h("server-a", "server-a.local", None), h("B", "10.0.0.6", None)]);
        assert_eq!(m.shares.get("server-a"), Some(&vec!["Docs".to_string()]));
    }

    #[test]
    fn appends_discovered_hosts_without_duplicates() {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let hosts = vec![
            h("server-a", "server-a.local", Some("10.0.0.5")),
            h("server-b", "server-b.local", None),
        ];
        crate::fs_ops::append_discovered_hosts(&mut out, &mut seen, &hosts);
        // A second scan (other source, other spelling, by address) adds nothing new.
        let again = vec![h("SERVER-A", "server-a", None), h("x", "10.0.0.5", Some("10.0.0.5")), h("server-b", "Server-B.local.", None)];
        crate::fs_ops::append_discovered_hosts(&mut out, &mut seen, &again);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].name, "server-a");
        assert_eq!(out[0].path, std::path::PathBuf::from("smb://server-a.local/"));
        assert_eq!(out[0].kind_label, "Network computer (SMB)");
        assert!(out.iter().all(|e| e.is_dir));
    }

    #[test]
    fn share_entries_reuse_existing_mounts() {
        let shares = vec![
            SmbShare { name: "Docs".into(), uri: share_uri("server-a.local", "Docs") },
            SmbShare { name: "Media Files".into(), uri: share_uri("server-a.local", "Media Files") },
        ];
        let items = crate::fs_ops::host_share_entries(&shares, |s| (s == "Docs").then(|| "/tmp/mounted-docs".into()));
        assert_eq!(items[0].path, std::path::PathBuf::from("/tmp/mounted-docs"));
        assert_eq!(items[0].kind_label, "Shared folder (connected)");
        assert_eq!(items[1].path, std::path::PathBuf::from("smb://server-a.local/Media%20Files/"));
        assert_eq!(items[1].kind_label, "Shared folder");
        // The unmounted share address parses back for the mount + credentials flow.
        let t = crate::netmap::parse_target(&items[1].path.to_string_lossy()).unwrap();
        assert_eq!(t, crate::netmap::MapTarget::Smb { server: "server-a.local".into(), share: "Media Files".into(), rest: vec![] });
    }

    #[test]
    fn finds_kernel_cifs_mount_of_a_share() {
        let mounts = "//server-a/Docs /mnt/docs cifs rw 0 0\n//server-a.local/My\\040Share /mnt/my\\040share cifs rw 0 0\n/dev/sda1 / ext4 rw 0 0\n";
        assert_eq!(crate::fs_ops::cifs_mount_for(mounts, "server-a.local", "docs"), Some("/mnt/docs".into()));
        assert_eq!(crate::fs_ops::cifs_mount_for(mounts, "SERVER-A", "My Share"), Some("/mnt/my share".into()));
        assert_eq!(crate::fs_ops::cifs_mount_for(mounts, "server-b", "Docs"), None);
    }

    #[test]
    fn mock_list_drives_the_cache_without_network() {
        let mut shares = HashMap::new();
        shares.insert(host_key("server-a.local"), vec!["Docs".to_string(), "Media".to_string()]);
        set_mock(Some((vec![h("server-a", "server-a.local", None), h("server-a", "SERVER-A", None)], shares)));
        request_hosts();
        let (hosts, scanning) = cached_hosts();
        assert!(!scanning);
        assert_eq!(hosts, vec![h("server-a", "server-a.local", None)]);
        request_shares("server-a.local");
        let v = cached_shares("server-a");
        assert!(!v.scanning && v.error.is_none());
        assert_eq!(v.shares.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), vec!["Docs", "Media"]);
        assert_eq!(v.shares[0].uri, "smb://server-a.local/Docs/");
        request_shares("server-z");
        assert!(cached_shares("server-z").error.is_some());
        invalidate();
        set_mock(None);
        // Without a mock, unit tests never start a live scan.
        request_hosts();
        assert_eq!(cached_hosts(), (Vec::new(), false));
        request_shares("server-a");
        assert!(cached_shares("server-a").error.unwrap().contains("disabled"));
    }

    #[test]
    fn network_host_location_texts() {
        use crate::render::Location;
        let loc = Location::NetworkHost("server-a.local".into());
        assert_eq!(loc.title(), "server-a");
        assert_eq!(loc.address_text(), "\\\\server-a.local");
        assert_eq!(loc.kind_str(), "nethost");
        assert_eq!(host_only_target(&loc.address_text()), Some("server-a.local".into()));
        let crumbs = crate::render::build_breadcrumbs(&loc, &[], &[]);
        assert_eq!(crumbs.len(), 2);
        assert_eq!(crumbs[0].1, Location::Network);
        assert_eq!(crumbs[1].0, "server-a");
    }

    #[test]
    fn not_mounted_error_detection_and_formatting() {
        assert!(is_not_mounted_error(
            "gio: smb://server-a.local/: The specified location is not mounted"
        ));
        assert!(!is_not_mounted_error("gio: smb://server-a.local/: Connection refused"));

        // When gio list failed with "not mounted" and gio mount gave the real reason, surface mount_err.
        let msg = format_share_list_error(
            "server-a.local",
            "gio: smb://server-a.local/: The specified location is not mounted",
            "gio: smb://server-a.local/: Failed to retrieve share list from server: Connection refused",
            "",
        );
        assert!(msg.contains("Connection refused"), "got: {msg}");
        assert!(!msg.contains("not mounted"), "got: {msg}");

        // When only "not mounted" was returned, show a friendly offline/sign-in hint instead of raw GVFS wording.
        let fallback = format_share_list_error(
            "server-a.local",
            "gio: smb://server-a.local/: The specified location is not mounted",
            "",
            "",
        );
        assert!(fallback.contains("server-a"), "got: {fallback}");
        assert!(!fallback.contains("The specified location is not mounted"), "got: {fallback}");
    }

    #[test]
    fn validates_smb_hostnames_and_rejects_option_injection() {
        for good in ["server-a.local", "10.0.0.5", "fe80::1", "MY_NAS", "files.lan."] {
            assert!(is_valid_smb_host(good), "expected valid host: {good}");
        }
        for bad in [
            "",
            "   ",
            "-o",
            "--option=1",
            "-L",
            "host/share",
            "host;id",
            "host$(whoami)",
            "host name",
            "...",
            ":::",
        ] {
            assert!(!is_valid_smb_host(bad), "expected invalid host: {bad}");
        }
        assert_eq!(host_only_target("smb://-evil/"), None);
        assert_eq!(host_only_target("smb://--option=foo/"), None);
    }
}
