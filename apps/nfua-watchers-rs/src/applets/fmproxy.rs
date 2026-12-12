//! `nfua-fmproxy-rs`: Drop-in Rust D-Bus FileManager1 & Xfce FileManager proxy
//! replacing `nfua-explorer/fmproxy.py` with zero PyGObject/GLib overhead.
//!
//! 1:1 parity with `nfua-explorer/fmproxy.py`:
//! - Owns `org.freedesktop.FileManager1` (`/org/freedesktop/FileManager1`) and
//!   `org.xfce.FileManager` + `org.xfce.Trash` (`/org/xfce/FileManager`) on the
//!   session D-Bus.
//! - Implements ALL 3 `FileManager1` methods, ALL 16 Thunar 4.20 `org.xfce.FileManager`
//!   methods, and ALL 4 `org.xfce.Trash` methods + `TrashChanged` signal forwarding
//!   from `org.xfce.Thunar`.
//! - Translates local folder/select/properties/trash requests to the Explorer Unix
//!   socket wire protocol (`OPEN\t...`, `OPEN\tselect:...`, `OPEN\ttrash:`, `PROPS\t...`)
//!   with auto-start fallback (`nfua-explorer --background`) when Explorer is not yet up.
//! - Exits cleanly on log-off (`Session.PropertiesChanged(State="closing")` or
//!   `Manager.SessionRemoved`) and when replaced by a newer `fmproxy` (`NameLost`).

use nfua_common_rs::ipc::{self, AskResult, LineServer};
use nfua_common_rs::paths;
use crate::{
    clean_wire_field, connect_system_safe, ensure_parent, format_local_datetime, in_hidden_test,
    local_path_from_uri, proc_argv_basename_is, push_server_fds, signal_rule, spawn_signal_fanin,
    which_exe, SignalPipe,
};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use zbus::blocking::Connection;
use zbus::interface;
use zbus::zvariant::{OwnedObjectPath, OwnedValue};

const APP: &str = "nfua-fmproxy";
const FM1_NAME: &str = "org.freedesktop.FileManager1";
const FM1_PATH: &str = "/org/freedesktop/FileManager1";
const XFCE_NAME: &str = "org.xfce.FileManager";
const XFCE_PATH: &str = "/org/xfce/FileManager";
const TRASH_IFACE: &str = "org.xfce.Trash";
const THUNAR_NAME: &str = "org.xfce.Thunar";
const LOGIN_NAME: &str = "org.freedesktop.login1";
const LOGIN_PATH: &str = "/org/freedesktop/login1";

const HELP: &str = "\
nfua-fmproxy-rs: drop-in Rust FileManager1 / Xfce FileManager D-Bus proxy.

    nfua-fmproxy-rs [--daemon]  run the D-Bus proxy service
    nfua-fmproxy-rs --status    print JSON daemon status (read-only)
    nfua-fmproxy-rs --keys      list settings (none; JSON with --json)
    nfua-fmproxy-rs --quit      stop the running proxy cleanly
    nfua-fmproxy-rs --help      show this help";

fn log_path() -> PathBuf {
    paths::xdg_base(paths::XdgKind::Cache)
        .join("nfua")
        .join("explorer")
        .join("fmproxy.log")
}

fn log_line(msg: &str) {
    let p = log_path();
    ensure_parent(&p);
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&p) {
        let _ = writeln!(f, "{} {msg}", format_local_datetime());
    }
}

fn control_socket_path() -> PathBuf {
    if let Ok(p) = env::var("NFUA_FMPROXY_SOCKET") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    ipc::socket_path(APP, false)
}

fn explorer_socket_path() -> PathBuf {
    let base = paths::runtime_dir();
    if let Ok(name) = env::var("NFUA_EXPLORER_SERVER") {
        if !name.is_empty() {
            return if name.starts_with('/') {
                PathBuf::from(name)
            } else {
                base.join(format!("{name}.sock"))
            };
        }
    }
    // SAFETY: `getuid` is always safe.
    let uid = unsafe { libc::getuid() };
    base.join(format!("nfua-explorer-{uid}.sock"))
}

enum DeliverOutcome {
    Ok,
    ErrReply,
    Unreachable,
}

fn try_deliver_once(path: &Path, message: &str) -> DeliverOutcome {
    let Ok(mut stream) = UnixStream::connect(path) else {
        return DeliverOutcome::Unreachable;
    };
    let _ = stream.set_write_timeout(Some(Duration::from_millis(1500)));
    let _ = stream.set_read_timeout(Some(Duration::from_millis(2500)));
    if stream.write_all(message.as_bytes()).is_err() {
        return DeliverOutcome::ErrReply;
    }
    let mut buf = [0u8; 64];
    match stream.read(&mut buf) {
        Ok(n) if n > 0 => {
            let reply = String::from_utf8_lossy(&buf[..n]);
            if reply.starts_with("ERR") {
                DeliverOutcome::ErrReply
            } else {
                DeliverOutcome::Ok
            }
        }
        _ => DeliverOutcome::Ok,
    }
}

fn send_to_explorer(message: &str) -> bool {
    let path = explorer_socket_path();
    match try_deliver_once(&path, message) {
        DeliverOutcome::Ok => return true,
        DeliverOutcome::ErrReply => return false,
        DeliverOutcome::Unreachable => {}
    }

    // If Explorer holds its instance lock but hasn't bound socket yet, wait briefly.
    if ipc::lock_pid("nfua-explorer").is_some() {
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            thread::sleep(Duration::from_millis(50));
            match try_deliver_once(&path, message) {
                DeliverOutcome::Ok => return true,
                DeliverOutcome::ErrReply => return false,
                DeliverOutcome::Unreachable => {}
            }
        }
        return false;
    }

    // Optional auto-launch of Explorer when unreachable (injectable in tests; never touches live
    // system in hidden test mode unless explicitly configured via NFUA_FMPROXY_EXPLORER_CMD).
    let test_override = if paths::in_test() {
        env::var("NFUA_FMPROXY_EXPLORER_CMD").ok()
    } else {
        None
    };
    let started = if let Some(cmd_str) = test_override {
        if !cmd_str.trim().is_empty() {
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", &cmd_str])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            paths::spawn_reaped(&mut cmd).is_ok()
        } else {
            false
        }
    } else if !in_hidden_test() && env::var("NFUA_EXPLORER_SERVER").is_err() {
        which_exe("nfua-explorer")
            .and_then(|exe| {
                let mut cmd = Command::new(exe);
                cmd.arg("--background")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                paths::spawn_reaped(&mut cmd).ok()
            })
            .is_some()
    } else {
        false
    };

    if !started {
        log_line(&format!("explorer socket unreachable at {}", path.display()));
        return false;
    }

    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        thread::sleep(Duration::from_millis(80));
        match try_deliver_once(&path, message) {
            DeliverOutcome::Ok => return true,
            DeliverOutcome::ErrReply => return false,
            DeliverOutcome::Unreachable => {}
        }
    }
    log_line(&format!("explorer did not answer: {}", message.trim()));
    false
}

#[derive(Default)]
struct ProxyMetrics {
    started: Option<Instant>,
    calls_total: AtomicU64,
    calls_explorer: AtomicU64,
    calls_forwarded: AtomicU64,
    trash_signals: AtomicU64,
    last_method: Mutex<String>,
}

impl ProxyMetrics {
    fn record(&self, method: &str, handled_locally: bool) {
        self.calls_total.fetch_add(1, Ordering::Relaxed);
        if handled_locally {
            self.calls_explorer.fetch_add(1, Ordering::Relaxed);
        } else {
            self.calls_forwarded.fetch_add(1, Ordering::Relaxed);
        }
        *self
            .last_method
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = method.to_string();
    }
}

const MAX_FM1_OPEN_URIS: usize = 8;
const MAX_FM1_PROPS_URIS: usize = 32;

fn is_single_normal_filename(name: &str) -> bool {
    if name.is_empty() || name.contains('\0') {
        return false;
    }
    let mut comps = Path::new(name).components();
    matches!((comps.next(), comps.next()), (Some(Component::Normal(_)), None))
}

/// Detect whether a D-Bus sender belongs to a sandboxed application (Flatpak / Snap / AppArmor
/// confinement) or cannot be resolved to a live host PID (fail-closed).
fn is_pid_sandboxed(pid: u32, proc_root: &Path) -> bool {
    let pdir = proc_root.join(pid.to_string());
    if !pdir.exists() {
        return true;
    }
    // Flatpak mounts `/.flatpak-info` inside the container's mount namespace.
    if pdir.join("root").join(".flatpak-info").exists() {
        return true;
    }
    if let Ok(cgroup) = std::fs::read_to_string(pdir.join("cgroup")) {
        if cgroup.contains("app-flatpak-") || cgroup.contains("snap.") {
            return true;
        }
    }
    if let Ok(attr) = std::fs::read_to_string(pdir.join("attr/current")) {
        let trimmed = attr.trim();
        if trimmed.starts_with("snap.") || trimmed.contains("flatpak") {
            return true;
        }
    }
    false
}

fn sender_pid(bus: &Connection, hdr: &zbus::message::Header<'_>) -> Option<u32> {
    let sender = hdr.sender()?.as_str();
    bus.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "GetConnectionUnixProcessID",
        &(sender,),
    )
    .ok()?
    .body()
    .deserialize()
    .ok()
}

fn require_unsandboxed_caller(
    bus: &Connection,
    hdr: &zbus::message::Header<'_>,
    method: &str,
) -> zbus::fdo::Result<()> {
    match sender_pid(bus, hdr) {
        Some(pid) if !is_pid_sandboxed(pid, Path::new("/proc")) => Ok(()),
        other => {
            log_line(&format!(
                "refused {method} from sandboxed or unresolved caller ({other:?})"
            ));
            Err(zbus::fdo::Error::AccessDenied(format!(
                "{method} is not permitted from sandboxed applications"
            )))
        }
    }
}

struct FileManager1 {
    metrics: Arc<ProxyMetrics>,
}

#[interface(name = "org.freedesktop.FileManager1")]
impl FileManager1 {
    fn show_folders(&self, uris: Vec<String>, _startup_id: String) {
        for u in uris.into_iter().take(MAX_FM1_OPEN_URIS) {
            if u.starts_with("trash:") {
                send_to_explorer("OPEN\ttrash:\n");
            } else if let Some(p) = local_path_from_uri(&u) {
                if Path::new(&p).is_dir() {
                    send_to_explorer(&format!("OPEN\t{}\n", clean_wire_field(&p)));
                } else {
                    // Never open non-directory targets (e.g. archives) as folders; select instead.
                    send_to_explorer(&format!("OPEN\tselect:{}\n", clean_wire_field(&p)));
                }
            }
        }
        self.metrics.record("ShowFolders", true);
    }

    fn show_items(&self, uris: Vec<String>, _startup_id: String) {
        let mut seen_dirs: HashSet<String> = HashSet::new();
        for u in uris.into_iter().take(MAX_FM1_OPEN_URIS) {
            if let Some(p) = local_path_from_uri(&u) {
                let parent = Path::new(&p)
                    .parent()
                    .map(|d| d.to_string_lossy().into_owned())
                    .unwrap_or_default();
                if seen_dirs.insert(parent) {
                    send_to_explorer(&format!("OPEN\tselect:{}\n", clean_wire_field(&p)));
                }
            }
        }
        self.metrics.record("ShowItems", true);
    }

    fn show_item_properties(&self, uris: Vec<String>, _startup_id: String) {
        let paths: Vec<String> = uris
            .iter()
            .take(MAX_FM1_PROPS_URIS)
            .filter_map(|u| local_path_from_uri(u))
            .map(|p| clean_wire_field(&p))
            .collect();
        if !paths.is_empty() {
            send_to_explorer(&format!("PROPS\t{}\n", paths.join("\x1f")));
        }
        self.metrics.record("ShowItemProperties", true);
    }
}

struct XfceFileManager {
    metrics: Arc<ProxyMetrics>,
    fwd_bus: Connection,
}

#[interface(name = "org.xfce.FileManager")]
impl XfceFileManager {
    fn display_application_chooser_dialog(
        &self,
        uri: String,
        open: bool,
        preselect_default_checkbox: bool,
        display: String,
        startup_id: String,
    ) {
        forward_thunar(
            &self.fwd_bus,
            "DisplayApplicationChooserDialog",
            &(uri, open, preselect_default_checkbox, display, startup_id),
        );
        self.metrics.record("DisplayApplicationChooserDialog", false);
    }

    fn display_folder(&self, uri: String, display: String, startup_id: String) {
        let handled = if uri.starts_with("trash:") {
            send_to_explorer("OPEN\ttrash:\n")
        } else if let Some(p) = local_path_from_uri(&uri) {
            Path::new(&p).is_dir() && send_to_explorer(&format!("OPEN\t{}\n", clean_wire_field(&p)))
        } else {
            false
        };
        if !handled {
            forward_thunar(&self.fwd_bus, "DisplayFolder", &(uri, display, startup_id));
        }
        self.metrics.record("DisplayFolder", handled);
    }

    fn display_folder_and_select(
        &self,
        uri: String,
        filename: String,
        display: String,
        startup_id: String,
    ) -> zbus::fdo::Result<()> {
        if !filename.is_empty() && !is_single_normal_filename(&filename) {
            log_line("refused DisplayFolderAndSelect with non-normal filename");
            return Err(zbus::fdo::Error::InvalidArgs(
                "filename must be a single path component".into(),
            ));
        }
        let handled = if let Some(p) = local_path_from_uri(&uri) {
            if Path::new(&p).is_dir() {
                if filename.is_empty() {
                    send_to_explorer(&format!("OPEN\t{}\n", clean_wire_field(&p)))
                } else {
                    let target = Path::new(&p).join(&filename);
                    send_to_explorer(&format!(
                        "OPEN\tselect:{}\n",
                        clean_wire_field(&target.to_string_lossy())
                    ))
                }
            } else {
                false
            }
        } else {
            false
        };
        if !handled {
            forward_thunar(
                &self.fwd_bus,
                "DisplayFolderAndSelect",
                &(uri, filename, display, startup_id),
            );
        }
        self.metrics.record("DisplayFolderAndSelect", handled);
        Ok(())
    }

    fn display_file_properties(&self, uri: String, display: String, startup_id: String) {
        let handled = if let Some(p) = local_path_from_uri(&uri) {
            Path::new(&p).symlink_metadata().is_ok()
                && send_to_explorer(&format!("PROPS\t{}\n", clean_wire_field(&p)))
        } else {
            false
        };
        if !handled {
            forward_thunar(
                &self.fwd_bus,
                "DisplayFileProperties",
                &(uri, display, startup_id),
            );
        }
        self.metrics.record("DisplayFileProperties", handled);
    }

    fn launch(
        &self,
        _uri: String,
        _display: String,
        _startup_id: String,
    ) -> zbus::fdo::Result<()> {
        log_line("refused Launch over org.xfce.FileManager proxy");
        self.metrics.record("Launch", true);
        Err(zbus::fdo::Error::AccessDenied(
            "Launch forwarding is disabled for security".into(),
        ))
    }

    fn execute(
        &self,
        _working_directory: String,
        _filename: String,
        _files: Vec<String>,
        _display: String,
        _startup_id: String,
    ) -> zbus::fdo::Result<()> {
        log_line("refused Execute over org.xfce.FileManager proxy");
        self.metrics.record("Execute", true);
        Err(zbus::fdo::Error::AccessDenied(
            "Execute forwarding is disabled for security".into(),
        ))
    }

    fn display_preferences_dialog(&self, display: String, startup_id: String) {
        forward_thunar(
            &self.fwd_bus,
            "DisplayPreferencesDialog",
            &(display, startup_id),
        );
        self.metrics.record("DisplayPreferencesDialog", false);
    }

    fn copy_to(
        &self,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        working_directory: String,
        source_filenames: Vec<String>,
        target_filenames: Vec<String>,
        display: String,
        startup_id: String,
    ) -> zbus::fdo::Result<()> {
        require_unsandboxed_caller(&self.fwd_bus, &hdr, "CopyTo")?;
        forward_thunar(
            &self.fwd_bus,
            "CopyTo",
            &(
                working_directory,
                source_filenames,
                target_filenames,
                display,
                startup_id,
            ),
        );
        self.metrics.record("CopyTo", false);
        Ok(())
    }

    fn copy_into(
        &self,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        working_directory: String,
        source_filenames: Vec<String>,
        target_filename: String,
        display: String,
        startup_id: String,
    ) -> zbus::fdo::Result<()> {
        require_unsandboxed_caller(&self.fwd_bus, &hdr, "CopyInto")?;
        forward_thunar(
            &self.fwd_bus,
            "CopyInto",
            &(
                working_directory,
                source_filenames,
                target_filename,
                display,
                startup_id,
            ),
        );
        self.metrics.record("CopyInto", false);
        Ok(())
    }

    fn move_into(
        &self,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        working_directory: String,
        source_filenames: Vec<String>,
        target_filename: String,
        display: String,
        startup_id: String,
    ) -> zbus::fdo::Result<()> {
        require_unsandboxed_caller(&self.fwd_bus, &hdr, "MoveInto")?;
        forward_thunar(
            &self.fwd_bus,
            "MoveInto",
            &(
                working_directory,
                source_filenames,
                target_filename,
                display,
                startup_id,
            ),
        );
        self.metrics.record("MoveInto", false);
        Ok(())
    }

    fn link_into(
        &self,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        working_directory: String,
        source_filenames: Vec<String>,
        target_filename: String,
        display: String,
        startup_id: String,
    ) -> zbus::fdo::Result<()> {
        require_unsandboxed_caller(&self.fwd_bus, &hdr, "LinkInto")?;
        forward_thunar(
            &self.fwd_bus,
            "LinkInto",
            &(
                working_directory,
                source_filenames,
                target_filename,
                display,
                startup_id,
            ),
        );
        self.metrics.record("LinkInto", false);
        Ok(())
    }

    fn unlink_files(
        &self,
        _working_directory: String,
        _filenames: Vec<String>,
        _display: String,
        _startup_id: String,
    ) -> zbus::fdo::Result<()> {
        log_line("refused UnlinkFiles over org.xfce.FileManager proxy");
        self.metrics.record("UnlinkFiles", true);
        Err(zbus::fdo::Error::AccessDenied(
            "UnlinkFiles forwarding is disabled for security".into(),
        ))
    }

    fn launch_files(
        &self,
        _working_directory: String,
        _filenames: Vec<String>,
        _display: String,
        _startup_id: String,
    ) -> zbus::fdo::Result<()> {
        log_line("refused LaunchFiles over org.xfce.FileManager proxy");
        self.metrics.record("LaunchFiles", true);
        Err(zbus::fdo::Error::AccessDenied(
            "LaunchFiles forwarding is disabled for security".into(),
        ))
    }

    fn rename_file(
        &self,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        filename: String,
        display: String,
        startup_id: String,
    ) -> zbus::fdo::Result<()> {
        require_unsandboxed_caller(&self.fwd_bus, &hdr, "RenameFile")?;
        forward_thunar(&self.fwd_bus, "RenameFile", &(filename, display, startup_id));
        self.metrics.record("RenameFile", false);
        Ok(())
    }

    fn create_file(
        &self,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        parent_directory: String,
        content_type: String,
        display: String,
        startup_id: String,
    ) -> zbus::fdo::Result<()> {
        require_unsandboxed_caller(&self.fwd_bus, &hdr, "CreateFile")?;
        forward_thunar(
            &self.fwd_bus,
            "CreateFile",
            &(parent_directory, content_type, display, startup_id),
        );
        self.metrics.record("CreateFile", false);
        Ok(())
    }

    fn create_file_from_template(
        &self,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        parent_directory: String,
        template_uri: String,
        display: String,
        startup_id: String,
    ) -> zbus::fdo::Result<()> {
        require_unsandboxed_caller(&self.fwd_bus, &hdr, "CreateFileFromTemplate")?;
        forward_thunar(
            &self.fwd_bus,
            "CreateFileFromTemplate",
            &(parent_directory, template_uri, display, startup_id),
        );
        self.metrics.record("CreateFileFromTemplate", false);
        Ok(())
    }
}

struct XfceTrash {
    metrics: Arc<ProxyMetrics>,
    fwd_bus: Connection,
}

#[interface(name = "org.xfce.Trash")]
impl XfceTrash {
    fn display_trash(&self, _display: String, _startup_id: String) {
        let ok = send_to_explorer("OPEN\ttrash:\n");
        self.metrics.record("DisplayTrash", ok);
    }

    fn empty_trash(
        &self,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        display: String,
        startup_id: String,
    ) -> zbus::fdo::Result<()> {
        require_unsandboxed_caller(&self.fwd_bus, &hdr, "EmptyTrash")?;
        forward_thunar_iface(
            &self.fwd_bus,
            TRASH_IFACE,
            "EmptyTrash",
            &(display, startup_id),
        );
        self.metrics.record("EmptyTrash", false);
        Ok(())
    }

    fn move_to_trash(
        &self,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        filenames: Vec<String>,
        display: String,
        startup_id: String,
    ) -> zbus::fdo::Result<()> {
        require_unsandboxed_caller(&self.fwd_bus, &hdr, "MoveToTrash")?;
        forward_thunar_iface(
            &self.fwd_bus,
            TRASH_IFACE,
            "MoveToTrash",
            &(filenames, display, startup_id),
        );
        self.metrics.record("MoveToTrash", false);
        Ok(())
    }

    fn query_trash(&self) -> bool {
        let res = self
            .fwd_bus
            .call_method(
                Some(THUNAR_NAME),
                XFCE_PATH,
                Some(TRASH_IFACE),
                "QueryTrash",
                &(),
            )
            .ok()
            .and_then(|m| m.body().deserialize::<bool>().ok());
        self.metrics.record("QueryTrash", false);
        res.unwrap_or(false)
    }

    #[zbus(signal)]
    async fn trash_changed(ctx: &zbus::object_server::SignalEmitter<'_>) -> zbus::Result<()>;
}

fn forward_thunar<B: serde::Serialize + zbus::zvariant::DynamicType>(
    conn: &Connection,
    method: &str,
    body: &B,
) {
    forward_thunar_iface(conn, XFCE_NAME, method, body);
}

fn forward_thunar_iface<B: serde::Serialize + zbus::zvariant::DynamicType>(
    conn: &Connection,
    iface: &str,
    method: &str,
    body: &B,
) {
    if let Err(e) = conn.call_method(Some(THUNAR_NAME), XFCE_PATH, Some(iface), method, body) {
        log_line(&format!("Thunar {method}: {e}"));
    }
}

fn owner_pid_on(bus: &Connection, name: &str) -> Option<u32> {
    let owner: String = bus
        .call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "GetNameOwner",
            &(name,),
        )
        .ok()?
        .body()
        .deserialize()
        .ok()?;
    bus.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "GetConnectionUnixProcessID",
        &(owner,),
    )
    .ok()?
    .body()
    .deserialize()
    .ok()
}

fn is_other_fmproxy(pid: u32) -> bool {
    pid != std::process::id()
        && (proc_argv_basename_is(pid, "nfua-fmproxy-rs", 2)
            || proc_argv_basename_is(pid, "fmproxy.py", 3))
}

fn session_state_is_closing(bus: &Connection, session_path: &str) -> bool {
    let Ok(rep) = bus.call_method(
        Some(LOGIN_NAME),
        session_path,
        Some("org.freedesktop.DBus.Properties"),
        "Get",
        &("org.freedesktop.login1.Session", "State"),
    ) else {
        return false;
    };
    rep.body()
        .deserialize::<OwnedValue>()
        .ok()
        .and_then(|v| String::try_from(v).ok())
        .map(|s| s == "closing")
        .unwrap_or(false)
}

fn spawn_name_lost_monitor(conn: Connection, watched_name: &'static str) {
    let rules = vec![signal_rule(
        Some("org.freedesktop.DBus"),
        "org.freedesktop.DBus",
        "NameLost",
        None,
        None,
    )];
    let Some(signals) = spawn_signal_fanin(&conn, rules, "nfua-fmproxy-fm1") else {
        log_line("FM1 NameLost signal subscription failed");
        return;
    };
    thread::spawn(move || {
        for msg in signals {
            let hdr = msg.header();
            let iface = hdr.interface().map(|i| i.as_str()).unwrap_or("");
            let member = hdr.member().map(|m| m.as_str()).unwrap_or("");
            if iface == "org.freedesktop.DBus" && member == "NameLost" {
                if let Ok(lost_name) = msg.body().deserialize::<String>() {
                    if lost_name == watched_name {
                        if let Some(pid) = owner_pid_on(&conn, &lost_name) {
                            if is_other_fmproxy(pid) {
                                log_line(&format!(
                                    "{lost_name} taken by another fmproxy (pid {pid}); exiting"
                                ));
                                SignalPipe::trigger_quit();
                                break;
                            }
                        }
                    }
                }
            }
        }
    });
}

fn spawn_session_bus_monitors(
    fm1_conn: Connection,
    xfce_conn: Connection,
    metrics: Arc<ProxyMetrics>,
) {
    spawn_name_lost_monitor(fm1_conn, FM1_NAME);

    // Forward org.xfce.Trash.TrashChanged from org.xfce.Thunar + detect NameLost on xfce_conn.
    let sub_conn = xfce_conn;
    // Only these two signals: a bare `type='signal'` rule would wake the proxy for every
    // broadcast on the session bus (media players, notifications, settings daemons, ...).
    let rules = vec![
        signal_rule(None, TRASH_IFACE, "TrashChanged", Some(XFCE_PATH), None),
        signal_rule(
            Some("org.freedesktop.DBus"),
            "org.freedesktop.DBus",
            "NameLost",
            None,
            None,
        ),
    ];
    let Some(signals) = spawn_signal_fanin(&sub_conn, rules, "nfua-fmproxy") else {
        log_line("session bus signal subscription failed");
        return;
    };
    thread::spawn(move || {
        let my_unique = sub_conn.unique_name().map(|u| u.to_string()).unwrap_or_default();
        for msg in signals {
            let hdr = msg.header();
            let iface = hdr.interface().map(|i| i.as_str()).unwrap_or("");
            let member = hdr.member().map(|m| m.as_str()).unwrap_or("");
            let sender = hdr.sender().map(|s| s.as_str()).unwrap_or("");

            if iface == TRASH_IFACE && member == "TrashChanged" && sender != my_unique {
                // Re-emit TrashChanged from our proxy connection for the desktop Trash icon
                if sub_conn
                    .emit_signal(
                        None::<zbus::names::BusName<'_>>,
                        XFCE_PATH,
                        TRASH_IFACE,
                        "TrashChanged",
                        &(),
                    )
                    .is_ok()
                {
                    metrics.trash_signals.fetch_add(1, Ordering::Relaxed);
                }
            } else if iface == "org.freedesktop.DBus" && member == "NameLost" {
                if let Ok(lost_name) = msg.body().deserialize::<String>() {
                    if lost_name == FM1_NAME || lost_name == XFCE_NAME {
                        if let Some(pid) = owner_pid_on(&sub_conn, &lost_name) {
                            if is_other_fmproxy(pid) {
                                log_line(&format!(
                                    "{lost_name} taken by another fmproxy (pid {pid}); exiting"
                                ));
                                SignalPipe::trigger_quit();
                                break;
                            }
                        }
                    }
                }
            }
        }
    });
}

fn spawn_logind_session_watcher() {
    let login_bus_env = env::var("NFUA_EXPLORER_FMPROXY_LOGIN_BUS").ok();
    let lbus = if login_bus_env.as_deref() == Some("session") {
        crate::session_bus().ok()
    } else if in_hidden_test() {
        None
    } else {
        connect_system_safe(Some("NFUA_EXPLORER_FMPROXY_LOGIN_BUS")).ok()
    };
    let Some(lbus) = lbus else {
        return;
    };

    thread::spawn(move || {
        let Ok(msg) = lbus.call_method(
            Some(LOGIN_NAME),
            LOGIN_PATH,
            Some("org.freedesktop.login1.Manager"),
            "GetSessionByPID",
            &(std::process::id(),),
        ) else {
            return;
        };
        let Ok(path) = msg.body().deserialize::<OwnedObjectPath>() else {
            return;
        };
        let path_str = path.to_string();
        if session_state_is_closing(&lbus, &path_str) {
            log_line("login session is already closing; exiting");
            SignalPipe::trigger_quit();
            return;
        }
        // Only our own session's property changes and SessionRemoved (logind broadcasts
        // PropertiesChanged for every session, seat and user otherwise).
        let rules = vec![
            signal_rule(
                Some(LOGIN_NAME),
                "org.freedesktop.login1.Manager",
                "SessionRemoved",
                Some(LOGIN_PATH),
                None,
            ),
            signal_rule(
                Some(LOGIN_NAME),
                "org.freedesktop.DBus.Properties",
                "PropertiesChanged",
                Some(path_str.as_str()),
                Some("org.freedesktop.login1.Session"),
            ),
        ];
        let Some(signals) = spawn_signal_fanin(&lbus, rules, "nfua-fmproxy-login") else {
            return;
        };
        for m in signals {
            let hdr = m.header();
            let iface = hdr.interface().map(|i| i.as_str()).unwrap_or("");
            let member = hdr.member().map(|m| m.as_str()).unwrap_or("");
            let mpath = hdr.path().map(|p| p.as_str()).unwrap_or("");

            if iface == "org.freedesktop.login1.Manager" && member == "SessionRemoved" {
                if let Ok((_, removed)) = m.body().deserialize::<(String, OwnedObjectPath)>() {
                    if removed == path {
                        log_line("login session removed; exiting");
                        SignalPipe::trigger_quit();
                        break;
                    }
                }
            } else if iface == "org.freedesktop.DBus.Properties"
                && member == "PropertiesChanged"
                && mpath == path_str
            {
                if let Ok((prop_iface, changed, invalidated)) = m
                    .body()
                    .deserialize::<(String, HashMap<String, OwnedValue>, Vec<String>)>()
                {
                    if prop_iface == "org.freedesktop.login1.Session" {
                        let closing_direct = changed
                            .get("State")
                            .and_then(|v| <&str>::try_from(v).ok())
                            .map(|s| s == "closing")
                            .unwrap_or(false);
                        let closing_inv = invalidated.iter().any(|k| k == "State")
                            && session_state_is_closing(&lbus, &path_str);
                        if closing_direct || closing_inv {
                            log_line("login session entered closing state; exiting");
                            SignalPipe::trigger_quit();
                            break;
                        }
                    }
                }
            }
        }
    });
}

fn run_daemon() -> i32 {
    let sig_pipe = match SignalPipe::install(false) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{APP}: signal pipe failed: {e}");
            return 1;
        }
    };

    let fwd_bus = match crate::session_bus() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{APP}: session bus unavailable: {e}");
            return 1;
        }
    };

    let metrics = Arc::new(ProxyMetrics {
        started: Some(Instant::now()),
        ..Default::default()
    });

    // Isolate org.freedesktop.FileManager1 on its own dedicated bus connection so Flatpak
    // sandboxes granted --talk-name=org.freedesktop.FileManager1 cannot reach /org/xfce/FileManager.
    let fm1_conn = match crate::session_bus_builder()
        .and_then(|b| b.name(FM1_NAME))
        .map(|b| b.allow_name_replacements(false).replace_existing_names(false))
        .and_then(|b| {
            b.serve_at(
                FM1_PATH,
                FileManager1 {
                    metrics: Arc::clone(&metrics),
                },
            )
        })
        .and_then(|b| b.build())
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{APP}: FileManager1 D-Bus registration failed: {e}");
            return 1;
        }
    };

    let xfce_conn = match crate::session_bus_builder()
        .and_then(|b| b.name(XFCE_NAME))
        .map(|b| b.allow_name_replacements(false).replace_existing_names(false))
        .and_then(|b| {
            b.serve_at(
                XFCE_PATH,
                XfceFileManager {
                    metrics: Arc::clone(&metrics),
                    fwd_bus: fwd_bus.clone(),
                },
            )
        })
        .and_then(|b| {
            b.serve_at(
                XFCE_PATH,
                XfceTrash {
                    metrics: Arc::clone(&metrics),
                    fwd_bus,
                },
            )
        })
        .and_then(|b| b.build())
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{APP}: Xfce FileManager D-Bus registration failed: {e}");
            drop(fm1_conn);
            return 1;
        }
    };

    log_line(&format!(
        "owns {FM1_NAME} and {XFCE_NAME} on separate D-Bus connections"
    ));

    spawn_session_bus_monitors(fm1_conn.clone(), xfce_conn.clone(), Arc::clone(&metrics));
    spawn_logind_session_watcher();

    let sock_path = control_socket_path();
    let mut server = LineServer::bind(&sock_path).ok().flatten();

    let mut quit = false;
    while !quit && !sig_pipe.terminated() {
        let mut pfds = vec![libc::pollfd {
            fd: sig_pipe.raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
        if let Some(ref srv) = server {
            push_server_fds(&mut pfds, srv);
        }

        // Zero-wakeup blocking poll(2)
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
                    Some("OK".to_string())
                }
                "STATUS" => {
                    let st = json!({
                        "app": APP,
                        "running": true,
                        "pid": std::process::id(),
                        "owned": [FM1_NAME, XFCE_NAME],
                        "explorer_socket": explorer_socket_path().to_string_lossy(),
                        "calls_total": metrics.calls_total.load(Ordering::Relaxed),
                        "calls_explorer": metrics.calls_explorer.load(Ordering::Relaxed),
                        "calls_forwarded": metrics.calls_forwarded.load(Ordering::Relaxed),
                        "trash_signals": metrics.trash_signals.load(Ordering::Relaxed),
                        "last_method": metrics.last_method.lock().unwrap_or_else(|e| e.into_inner()).clone(),
                        "uptime_s": metrics.started.map(|t| t.elapsed().as_secs()).unwrap_or(0),
                    });
                    Some(st.to_string())
                }
                _ => Some("ERR unknown command".to_string()),
            });
        }
    }

    drop(server);
    drop(xfce_conn);
    drop(fm1_conn);
    log_line("stopped");
    0
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    __nfua_orig_main();
    std::process::ExitCode::SUCCESS
}

fn __nfua_orig_main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let rc = match args.first().map(String::as_str) {
        None | Some("--daemon") => run_daemon(),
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
        Some("--quit") => {
            let _ = ipc::ask(&control_socket_path(), "QUIT", Duration::from_secs(2));
            0
        }
        Some("--status") => {
            match ipc::ask(&control_socket_path(), "STATUS", Duration::from_secs(2)) {
                AskResult::Reply(s) => {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&s) {
                        println!("{}", serde_json::to_string_pretty(&v).unwrap_or(s));
                    } else {
                        println!("{s}");
                    }
                    0
                }
                _ => {
                    let st = json!({
                        "app": APP,
                        "running": false,
                        "pid": 0,
                        "owned": [],
                        "explorer_socket": explorer_socket_path().to_string_lossy(),
                    });
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&st).unwrap_or_else(|_| "{}".into())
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
    fn test_self_is_never_another_fmproxy() {
        assert!(!is_other_fmproxy(std::process::id()));
        assert!(!is_other_fmproxy(0));
        assert!(!is_other_fmproxy(999_999_999));
    }

    #[test]
    fn test_wire_paths_from_hostile_uris() {
        // Tabs / newlines in a URI can never inject a second wire command
        let p = local_path_from_uri("file:///tmp/a%0AOPEN%09/etc").unwrap();
        assert_eq!(clean_wire_field(&p), "/tmp/a OPEN /etc");
        assert_eq!(local_path_from_uri("trash:///"), None);
        assert_eq!(local_path_from_uri("sftp://host/x"), None);
    }

    #[test]
    fn test_single_normal_filename_validation() {
        assert!(is_single_normal_filename("readme.txt"));
        assert!(is_single_normal_filename("hello world.zip"));
        assert!(!is_single_normal_filename(""));
        assert!(!is_single_normal_filename("."));
        assert!(!is_single_normal_filename(".."));
        assert!(!is_single_normal_filename("../etc/passwd"));
        assert!(!is_single_normal_filename("/etc/passwd"));
        assert!(!is_single_normal_filename("sub/file.txt"));
        assert!(!is_single_normal_filename("a\0b"));
    }

    #[test]
    fn test_sandbox_detection_flatpak_and_missing_pid() {
        let tmp = std::env::temp_dir().join(format!(
            "nfua-fmproxy-sb-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        // Non-existent PID fails closed as sandboxed
        assert!(is_pid_sandboxed(999999, &tmp));
        // Normal PID dir with clean cgroup is unsandboxed
        let clean = tmp.join("100");
        std::fs::create_dir_all(clean.join("root")).unwrap();
        std::fs::write(clean.join("cgroup"), "0::/user.slice/app.scope\n").unwrap();
        assert!(!is_pid_sandboxed(100, &tmp));
        // Flatpak PID dir with /.flatpak-info is sandboxed
        let fp = tmp.join("200");
        std::fs::create_dir_all(fp.join("root")).unwrap();
        std::fs::write(fp.join("root/.flatpak-info"), "[Application]\n").unwrap();
        assert!(is_pid_sandboxed(200, &tmp));
        // Snap cgroup is sandboxed
        let sn = tmp.join("300");
        std::fs::create_dir_all(sn.join("root")).unwrap();
        std::fs::write(sn.join("cgroup"), "0::/user.slice/snap.foo.bar.scope\n").unwrap();
        assert!(is_pid_sandboxed(300, &tmp));
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
