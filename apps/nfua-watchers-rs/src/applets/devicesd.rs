//! `nfua-devicesd-rs`: Drop-in Rust Avahi IPP printer & device watcher replacing
//! `nfua-devices --watch` (`nfua_devices/watch.py` + `avahi.py` + `notify.py`) with
//! zero PyGObject/GLib overhead.
//!
//! 1:1 parity:
//! - Percent-encoded `dnssd://` URIs matching Python `urllib.parse.quote(name, safe="")`.
//! - Printer deduplication preferring `_ipps._tcp` (secure) over `_ipp._tcp`.
//! - Exclusive `flock` on `printers-seen.json.lock` matching `notify.py`.
//! - Avahi restart recovery via `org.freedesktop.DBus.NameOwnerChanged`.
//! - Retries transient `ResolveService` failures cleanly.
//! - Frees Avahi browser objects after `--once` discovery.
//! - Listens for `org.freedesktop.Notifications.ActionInvoked` to open `nfua-devices --printers`.

use nfua_common_rs::config;
use nfua_common_rs::ipc::{self, AskResult, LineServer};
use nfua_common_rs::paths;
use crate::{
    app_dir_path, connect_session, connect_system_safe, ensure_parent, in_hidden_test,
    name_owner_rule, percent_encode_component, push_server_fds, send_notification_on,
    signal_rule, spawn_signal_fanin, which_exe, SignalPipe,
};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use zbus::blocking::Connection;
use zbus::zvariant::OwnedObjectPath;

const APP: &str = "nfua-devices";
const TITLE: &str = "Devices and Printers";
const AVAHI_DEST: &str = "org.freedesktop.Avahi";
const AVAHI_SERVER: &str = "org.freedesktop.Avahi.Server";
const AVAHI_SERVER2: &str = "org.freedesktop.Avahi.Server2";
const AVAHI_BROWSER: &str = "org.freedesktop.Avahi.ServiceBrowser";
const TYPES: &[&str] = &["_ipps._tcp", "_ipp._tcp"];

const HELP: &str = "\
nfua-devicesd-rs: drop-in Rust Avahi IPP printer watcher for NFUA OS.

    nfua-devicesd-rs [--watch]          stay running, notify once per newly seen IPP printer
    nfua-devicesd-rs [--watch] --once   browse once, notify newly seen printers, exit
    nfua-devicesd-rs --status           print JSON watcher status (read-only)
    nfua-devicesd-rs --keys             list settings (none; JSON with --json)
    nfua-devicesd-rs --quit             stop the running watcher cleanly
    nfua-devicesd-rs --help             show this help";

fn watch_lock_path() -> PathBuf {
    paths::runtime_dir().join(format!("{APP}-watch.lock"))
}

fn control_socket_path() -> PathBuf {
    if let Ok(s) = env::var("NFUA_DEVICES_WATCH_SOCKET") {
        if !s.is_empty() {
            return PathBuf::from(s);
        }
    }
    ipc::socket_path(&format!("{APP}-watch"), false)
}

fn seen_file_path() -> PathBuf {
    app_dir_path(paths::XdgKind::Config, "devices").join("printers-seen.json")
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PrinterEntry {
    id: String,
    name: String,
    usb: bool,
    secure: bool,
    uri: String,
    address: String,
}

fn parse_txt_records(aay: &[Vec<u8>]) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for item in aay {
        let s = String::from_utf8_lossy(item);
        if let Some((k, v)) = s.split_once('=') {
            if !k.is_empty() {
                out.insert(k.to_ascii_lowercase(), v.to_string());
            }
        }
    }
    out
}

fn build_printer_entry(
    name: &str,
    stype: &str,
    address: &str,
    port: u16,
    txt_raw: &[Vec<u8>],
) -> PrinterEntry {
    let txt = parse_txt_records(txt_raw);
    let rp = txt
        .get("rp")
        .map(|s| s.trim_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "ipp/print".to_string());
    let usb = address.starts_with("127.") || address == "::1";
    let secure = stype.starts_with("_ipps");
    let uuid = txt
        .get("uuid")
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let id = if !uuid.is_empty() {
        uuid.clone()
    } else {
        name.to_ascii_lowercase()
    };
    let uri = if usb {
        format!("ipp://localhost:{port}/{rp}")
    } else {
        let qname = percent_encode_component(name);
        if !uuid.is_empty() {
            format!("dnssd://{qname}.{stype}.local/?uuid={uuid}")
        } else {
            format!("dnssd://{qname}.{stype}.local/")
        }
    };
    PrinterEntry {
        id,
        name: name.to_string(),
        usb,
        secure,
        uri,
        address: address.to_string(),
    }
}

/// Merge discovered printers by UUID (or lowercase name), preferring `_ipps._tcp`
/// over `_ipp._tcp`, sorted alphabetically by lowercase name (mirrors `avahi.py:merge`).
fn merge_printers(found: Vec<PrinterEntry>) -> Vec<PrinterEntry> {
    let mut out: HashMap<String, PrinterEntry> = HashMap::new();
    for mut e in found {
        let k = e.id.clone();
        match out.get(&k) {
            None => {
                out.insert(k, e);
            }
            Some(old) => {
                if e.secure && !old.secure && !old.usb {
                    if e.address.is_empty() {
                        e.address = old.address.clone();
                    }
                    out.insert(k, e);
                }
            }
        }
    }
    let mut list: Vec<PrinterEntry> = out.into_values().collect();
    list.sort_by_key(|e| e.name.to_ascii_lowercase());
    list
}

fn resolve_service(
    conn: &Connection,
    iface: i32,
    proto: i32,
    name: &str,
    stype: &str,
    domain: &str,
) -> Option<PrinterEntry> {
    let reply = conn
        .call_method(
            Some(AVAHI_DEST),
            "/",
            Some(AVAHI_SERVER),
            "ResolveService",
            &(iface, proto, name, stype, domain, 0i32, 0u32),
        )
        .ok()?;
    type AvahiResolvedItem = (
        i32,
        i32,
        String,
        String,
        String,
        String,
        i32,
        String,
        u16,
        Vec<Vec<u8>>,
        u32,
    );
    let (
        _i,
        _p,
        rname,
        rstype,
        _dom,
        _host,
        _ap,
        address,
        port,
        txt,
        _flags,
    ): AvahiResolvedItem = reply.body().deserialize().ok()?;
    Some(build_printer_entry(&rname, &rstype, &address, port, &txt))
}

fn mark_first_time_at(path: &Path, printers: &[PrinterEntry]) -> Vec<PrinterEntry> {
    ensure_parent(path);
    let lock_p = PathBuf::from(format!("{}.lock", path.display()));
    let lock_f = OpenOptions::new().create(true).append(true).open(&lock_p).ok();
    if let Some(ref f) = lock_f {
        // SAFETY: Blocking exclusive flock while updating printers-seen.json.
        unsafe {
            libc::flock(f.as_raw_fd(), libc::LOCK_EX);
        }
    }
    let mut seen = config::read(path);
    let mut fresh = Vec::new();
    for p in printers {
        if !p.id.is_empty() && !seen.contains_key(&p.id) {
            seen.insert(p.id.clone(), json!(p.name));
            fresh.push(p.clone());
        }
    }
    if !fresh.is_empty() {
        let _ = config::atomic_write_json(path, &seen);
    }
    drop(lock_f);
    fresh
}

fn mark_first_time(printers: &[PrinterEntry]) -> Vec<PrinterEntry> {
    mark_first_time_at(&seen_file_path(), printers)
}

fn notify_printer(
    p: &PrinterEntry,
    sess: Option<&Connection>,
    sent_ids: &Mutex<HashSet<u32>>,
) -> u32 {
    nfua_common_rs::i18n::reload_active_locale();
    let app_title = nfua_common_rs::i18n::tr(TITLE);
    let summary = format!("{}: {}", nfua_common_rs::i18n::tr("Printer ready"), p.name);
    let body = if p.usb {
        nfua_common_rs::i18n::tr("Found on USB. Open Devices and Printers to add it with one click.")
            .to_owned()
    } else {
        nfua_common_rs::i18n::tr("Found on the network. Open Devices and Printers to add it with one click.")
            .to_owned()
    };

    if let Ok(log_path) = env::var("NFUA_DEVICES_NOTIFY_LOG") {
        if !log_path.is_empty() {
            let lp = PathBuf::from(&log_path);
            ensure_parent(&lp);
            if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&lp) {
                let line = json!({
                    "summary": summary,
                    "body": body,
                    "app": app_title,
                    "uri": p.uri,
                    "secure": p.secure,
                });
                let _ = writeln!(f, "{line}");
            }
            return 1;
        }
    }
    if in_hidden_test() {
        return 0;
    }
    if let Some(c) = sess {
        let nid = send_notification_on(
            c,
            app_title,
            APP,
            &summary,
            &body,
            false,
            &["default", nfua_common_rs::i18n::tr("Open")],
            Some(APP),
        );
        if nid > 0 {
            sent_ids.lock().unwrap_or_else(|e| e.into_inner()).insert(nid);
        }
        nid
    } else {
        0
    }
}

struct WatcherState {
    started: Instant,
    browsers_active: AtomicUsize,
    printers_seen: AtomicU64,
    notifications_sent: AtomicU64,
    last_printer: Mutex<Option<String>>,
    sent_ids: Mutex<HashSet<u32>>,
}

fn start_avahi_browsers(conn: &Connection) -> HashSet<String> {
    let mut paths = HashSet::new();
    for &stype in TYPES {
        let Ok(reply) = conn.call_method(
            Some(AVAHI_DEST),
            "/",
            Some(AVAHI_SERVER2),
            "ServiceBrowserPrepare",
            &(-1i32, -1i32, stype, "local", 0u32),
        ) else {
            continue;
        };
        let Ok(obj_path) = reply.body().deserialize::<OwnedObjectPath>() else {
            continue;
        };
        let pstr = obj_path.to_string();
        if conn
            .call_method(
                Some(AVAHI_DEST),
                pstr.as_str(),
                Some(AVAHI_BROWSER),
                "Start",
                &(),
            )
            .is_ok()
        {
            paths.insert(pstr);
        }
    }
    paths
}

fn free_avahi_browsers(conn: &Connection, paths: &HashSet<String>) {
    for p in paths {
        let _ = conn.call_method(
            Some(AVAHI_DEST),
            p.as_str(),
            Some(AVAHI_BROWSER),
            "Free",
            &(),
        );
    }
}

fn run_once() -> i32 {
    let conn = match connect_system_safe(Some("NFUA_DEVICES_SYSTEM_BUS")) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{APP} --watch: {e}");
            return 1;
        }
    };
    let rule = match zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(AVAHI_BROWSER)
        .map(|r| r.build())
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("{APP} --watch: match rule failed: {e}");
            return 1;
        }
    };
    let Ok(iter) = zbus::blocking::MessageIterator::for_match_rule(rule, &conn, None) else {
        eprintln!("{APP} --watch: Avahi signal subscribe failed");
        return 1;
    };
    let bpaths = start_avahi_browsers(&conn);
    if bpaths.is_empty() {
        eprintln!("{APP} --watch: Avahi service unavailable");
        return 1;
    }

    type BrowseEvent = (String, String, Option<(i32, i32, String, String, String)>);
    let (tx, rx) = std::sync::mpsc::channel::<BrowseEvent>();
    let bpaths_t = bpaths.clone();
    thread::spawn(move || {
        for item in iter {
            let Ok(msg) = item else { break };
            let hdr = msg.header();
            let path = hdr.path().map(|p| p.as_str().to_string()).unwrap_or_default();
            if !bpaths_t.contains(&path) {
                continue;
            }
            let member = hdr.member().map(|m| m.as_str().to_string()).unwrap_or_default();
            if member == "ItemNew" {
                if let Ok((iface, proto, sname, stype, domain, _flags)) =
                    msg.body().deserialize::<(i32, i32, String, String, String, u32)>()
                {
                    let _ = tx.send((path, member, Some((iface, proto, sname, stype, domain))));
                }
            } else if member == "AllForNow" || member == "Failure" {
                let _ = tx.send((path, member, None));
            }
        }
    });

    let mut done = HashSet::new();
    let mut discovered = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && done.len() < bpaths.len() {
        let rem = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(rem) {
            Ok((path, member, payload)) => {
                if let Some((iface, proto, sname, stype, domain)) = payload {
                    if let Some(entry) = resolve_service(&conn, iface, proto, &sname, &stype, &domain) {
                        discovered.push(entry);
                    }
                } else if member == "AllForNow" || member == "Failure" {
                    done.insert(path);
                }
            }
            Err(_) => break,
        }
    }

    free_avahi_browsers(&conn, &bpaths);

    let merged = merge_printers(discovered);
    let sess = connect_session().ok();
    let sent_ids = Mutex::new(HashSet::new());
    let told = mark_first_time(&merged);
    for p in &told {
        notify_printer(p, sess.as_ref(), &sent_ids);
        println!("told: {}", p.name);
    }
    0
}

fn acquire_watch_lock() -> Option<fs::File> {
    let p = watch_lock_path();
    ensure_parent(&p);
    let f = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&p)
        .ok()?;
    // SAFETY: `flock` on an open file descriptor.
    let rc = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        return None;
    }
    let _ = f.set_len(0);
    let _ = (&f).write_all(format!("{}\n", std::process::id()).as_bytes());
    Some(f)
}

fn spawn_action_click_listener(state: Arc<WatcherState>, sess: Option<Connection>) {
    if env::var("NFUA_DEVICES_NOTIFY_LOG")
        .ok()
        .filter(|s| !s.is_empty())
        .is_some()
        || in_hidden_test()
    {
        return;
    }
    let Some(sess) = sess else { return };
    thread::spawn(move || {
        let Ok(rule) = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .interface("org.freedesktop.Notifications")
            .and_then(|r| r.member("ActionInvoked"))
            .map(|r| r.build())
        else {
            return;
        };
        let Ok(iter) = zbus::blocking::MessageIterator::for_match_rule(rule, &sess, None) else {
            return;
        };
        for item in iter {
            let Ok(msg) = item else { break };
            if let Ok((nid, _action)) = msg.body().deserialize::<(u32, String)>() {
                let ours = state
                    .sent_ids
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .contains(&nid);
                if ours {
                    if let Some(exe) = which_exe(APP) {
                        let mut cmd = Command::new(exe);
                        cmd.arg("--printers")
                            .stdin(Stdio::null())
                            .stdout(Stdio::null())
                            .stderr(Stdio::null());
                        let _ = paths::spawn_reaped(&mut cmd);
                    }
                }
            }
        }
    });
}

fn run_watch() -> i32 {
    let Some(_lock_file) = acquire_watch_lock() else {
        eprintln!("{APP} --watch runs already");
        return 0;
    };

    let sig_pipe = match SignalPipe::install(false) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{APP}: signal pipe error: {e}");
            return 1;
        }
    };

    let sys_conn = match connect_system_safe(Some("NFUA_DEVICES_SYSTEM_BUS")) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{APP} --watch: {e}");
            return 1;
        }
    };

    let state = Arc::new(WatcherState {
        started: Instant::now(),
        browsers_active: AtomicUsize::new(0),
        printers_seen: AtomicU64::new(0),
        notifications_sent: AtomicU64::new(0),
        last_printer: Mutex::new(None),
        sent_ids: Mutex::new(HashSet::new()),
    });

    let shared_sess = connect_session().ok();
    spawn_action_click_listener(Arc::clone(&state), shared_sess.clone());

    // Background Avahi signal + NameOwnerChanged listener thread (zero polling!)
    let st_avahi = Arc::clone(&state);
    let conn_avahi = sys_conn.clone();
    // Only Avahi browser hits and Avahi restarts: a bare `type='signal'` rule would wake the
    // watcher for every broadcast on the system bus.
    let rules = vec![
        signal_rule(None, AVAHI_BROWSER, "ItemNew", None, None),
        name_owner_rule(AVAHI_DEST),
    ];
    let Some(signals) = spawn_signal_fanin(&sys_conn, rules, "nfua-devicesd") else {
        eprintln!("{APP} --watch: Avahi signal subscribe failed");
        return 1;
    };
    // Start browsers only after subscribing, so their first ItemNew signals are never lost.
    let initial_bpaths = start_avahi_browsers(&sys_conn);
    state
        .browsers_active
        .store(initial_bpaths.len(), Ordering::Relaxed);
    thread::spawn(move || {
        let sess = shared_sess;
        let mut bpaths = initial_bpaths;
        let mut known_in_proc: HashSet<(String, String)> = HashSet::new();
        for msg in signals {
            let hdr = msg.header();
            let iface = hdr.interface().map(|i| i.as_str()).unwrap_or("");
            let member = hdr.member().map(|m| m.as_str()).unwrap_or("");

            // Re-subscribe automatically when avahi-daemon restarts
            if iface == "org.freedesktop.DBus" && member == "NameOwnerChanged" {
                if let Ok((name, _old, new_owner)) =
                    msg.body().deserialize::<(String, String, String)>()
                {
                    if name == AVAHI_DEST && !new_owner.is_empty() {
                        thread::sleep(Duration::from_millis(500));
                        bpaths = start_avahi_browsers(&conn_avahi);
                        st_avahi
                            .browsers_active
                            .store(bpaths.len(), Ordering::Relaxed);
                    }
                }
                continue;
            }

            if iface != AVAHI_BROWSER || member != "ItemNew" {
                continue;
            }
            let path = hdr.path().map(|p| p.as_str().to_string()).unwrap_or_default();
            if !bpaths.is_empty() && !bpaths.contains(&path) {
                continue;
            }
            if let Ok((iface_i, proto, sname, stype, domain, _flags)) =
                msg.body().deserialize::<(i32, i32, String, String, String, u32)>()
            {
                let key = (sname.clone(), stype.clone());
                if !known_in_proc.insert(key.clone()) {
                    continue;
                }
                match resolve_service(&conn_avahi, iface_i, proto, &sname, &stype, &domain) {
                    Some(entry) => {
                        st_avahi.printers_seen.fetch_add(1, Ordering::Relaxed);
                        let fresh = mark_first_time(&[entry]);
                        for p in fresh {
                            *st_avahi
                                .last_printer
                                .lock()
                                .unwrap_or_else(|e| e.into_inner()) = Some(p.name.clone());
                            let nid = notify_printer(&p, sess.as_ref(), &st_avahi.sent_ids);
                            if nid > 0 {
                                st_avahi.notifications_sent.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                    None => {
                        // Allow retry if mDNS resolution temporarily failed
                        known_in_proc.remove(&key);
                    }
                }
            }
        }
    });

    let sock_path = control_socket_path();
    let mut server = LineServer::bind(&sock_path).ok().flatten();

    let mut quit = false;
    while !quit && !sig_pipe.terminated() {
        let mut pfds = vec![libc::pollfd {
            fd: sig_pipe.raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
        if let Some(ref s) = server {
            push_server_fds(&mut pfds, s);
        }

        // SAFETY: Valid `pollfd` slice.
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, -1) };
        if rc < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if pfds[0].revents & libc::POLLIN != 0 {
            sig_pipe.drain();
            if sig_pipe.terminated() {
                break;
            }
        }
        if let Some(ref mut srv) = server {
            srv.poll_once(|line, _pid| match line {
                "PING" => None,
                "QUIT" => {
                    quit = true;
                    Some("OK".into())
                }
                "STATUS" => {
                    let st = json!({
                        "app": format!("{APP}-watch"),
                        "running": true,
                        "pid": std::process::id(),
                        "browsers_active": state.browsers_active.load(Ordering::Relaxed),
                        "printers_seen": state.printers_seen.load(Ordering::Relaxed),
                        "notifications_sent": state.notifications_sent.load(Ordering::Relaxed),
                        "last_printer": state.last_printer.lock().unwrap_or_else(|e| e.into_inner()).clone(),
                        "uptime_s": state.started.elapsed().as_secs(),
                    });
                    Some(st.to_string())
                }
                _ => Some("ERR unknown command".into()),
            });
        }
    }

    drop(server);
    0
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    __nfua_orig_main();
    std::process::ExitCode::SUCCESS
}

fn __nfua_orig_main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let has_once = args.iter().any(|a| a == "--once");
    let rc = match args.first().map(String::as_str) {
        None => run_watch(),
        Some("--help" | "-h") => {
            println!("{HELP}");
            0
        }
        Some("--keys") => {
            if args.iter().any(|a| a == "--json") {
                println!("{{}}");
            } else {
                println!("| key | values | default | what it does |\n|---|---|---|---|");
            }
            0
        }
        Some("--watch") => {
            if has_once {
                run_once()
            } else {
                run_watch()
            }
        }
        Some("--once") => run_once(),
        Some("--quit") => {
            let _ = ipc::ask(&control_socket_path(), "QUIT", Duration::from_secs(2));
            0
        }
        Some("--status") => {
            match ipc::ask(&control_socket_path(), "STATUS", Duration::from_secs(2)) {
                AskResult::Reply(s) => {
                    if let Ok(v) = serde_json::from_str::<Value>(&s) {
                        println!("{}", serde_json::to_string_pretty(&v).unwrap_or(s));
                    } else {
                        println!("{s}");
                    }
                    0
                }
                _ => {
                    let mut m = Map::new();
                    m.insert("app".into(), json!(format!("{APP}-watch")));
                    m.insert("running".into(), json!(false));
                    m.insert("pid".into(), json!(0));
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&Value::Object(m))
                            .unwrap_or_else(|_| "{}".into())
                    );
                    0
                }
            }
        }
        Some(other) => {
            eprintln!("{APP}: unknown argument {other} (see --help)");
            2
        }
    };
    std::process::exit(rc);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_printer_entry_dnssd_encoding_and_usb() {
        let net = build_printer_entry(
            "Office Laser",
            "_ipps._tcp",
            "192.0.2.50",
            631,
            &[b"rp=ipp/print".to_vec(), b"uuid=ABC-123".to_vec()],
        );
        assert!(!net.usb);
        assert!(net.secure);
        assert_eq!(net.id, "abc-123");
        assert_eq!(
            net.uri,
            "dnssd://Office%20Laser._ipps._tcp.local/?uuid=abc-123"
        );

        let usb = build_printer_entry(
            "Desk Inkjet USB",
            "_ipp._tcp",
            "127.0.0.1",
            60000,
            &[b"rp=/ipp/print/".to_vec()],
        );
        assert!(usb.usb);
        assert!(!usb.secure);
        assert_eq!(usb.uri, "ipp://localhost:60000/ipp/print");
    }

    #[test]
    fn test_merge_prefers_ipps() {
        let ipp = build_printer_entry(
            "Office",
            "_ipp._tcp",
            "192.0.2.10",
            631,
            &[b"uuid=u-1".to_vec()],
        );
        let ipps = build_printer_entry(
            "Office",
            "_ipps._tcp",
            "192.0.2.10",
            631,
            &[b"uuid=u-1".to_vec()],
        );
        let merged = merge_printers(vec![ipp, ipps]);
        assert_eq!(merged.len(), 1);
        assert!(merged[0].secure);
    }

    #[test]
    fn test_mark_first_time_locked_dedup() {
        let dir = PathBuf::from(format!("/tmp/nfua-rust-lab-dev-unit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let seen = dir.join("printers-seen.json");
        let p = build_printer_entry("P1", "_ipps._tcp", "192.0.2.1", 631, &[b"uuid=id1".to_vec()]);
        assert_eq!(mark_first_time_at(&seen, std::slice::from_ref(&p)).len(), 1);
        assert_eq!(mark_first_time_at(&seen, std::slice::from_ref(&p)).len(), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_malformed_avahi_input_never_panics() {
        let txt = parse_txt_records(&[
            Vec::new(),
            b"=novalue".to_vec(),
            b"noequals".to_vec(),
            vec![0xff, 0xfe, b'=', 0x80],
            b"RP=".to_vec(),
            b"UUID=MiXeD".to_vec(),
        ]);
        assert_eq!(txt.get("uuid").map(String::as_str), Some("MiXeD"));
        assert_eq!(txt.get("rp").map(String::as_str), Some(""));
        // Empty name, empty rp, odd characters: still a valid entry with a safe URI
        let e = build_printer_entry("", "_ipp._tcp", "", 0, &[b"rp=///".to_vec()]);
        assert_eq!(e.uri, "dnssd://._ipp._tcp.local/");
        let e = build_printer_entry("a/b?c#d e", "_ipps._tcp", "::1", 631, &[]);
        assert!(e.usb);
        assert_eq!(e.uri, "ipp://localhost:631/ipp/print");
        let e = build_printer_entry("a/b?c", "_ipps._tcp", "192.0.2.9", 631, &[]);
        assert_eq!(e.uri, "dnssd://a%2Fb%3Fc._ipps._tcp.local/");
        assert!(merge_printers(Vec::new()).is_empty());
    }

    #[test]
    fn test_mark_first_time_corrupt_seen_file() {
        let dir = PathBuf::from(format!("/tmp/nfua-rust-lab-dev-chaos-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let seen = dir.join("printers-seen.json");
        let p = build_printer_entry("P1", "_ipps._tcp", "192.0.2.1", 631, &[b"uuid=id1".to_vec()]);
        for junk in [&b"{trunc"[..], &b"[1,2,3]"[..], &[0xff, 0x00][..], &b""[..]] {
            fs::write(&seen, junk).unwrap();
            assert_eq!(mark_first_time_at(&seen, std::slice::from_ref(&p)).len(), 1);
            // The rewritten file is valid again
            assert_eq!(mark_first_time_at(&seen, std::slice::from_ref(&p)).len(), 0);
        }
        // Missing parent folder is created
        let nested = dir.join("a/b/printers-seen.json");
        assert_eq!(mark_first_time_at(&nested, &[p]).len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }
}
