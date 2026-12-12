//! Console tree definition, snap-in alias resolution, app discovery, hook probing,
//! and safety-gate-preserving child environment construction.

use std::collections::HashMap;
use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::Serialize;

pub const APP_NAME: &str = "nfua-compmgmt";
pub const FILES_APP: &str = "compmgmt";
pub const TITLE: &str = "Computer Management";
pub const ENV_PREFIX: &str = "NFUA_COMPMGMT_";
pub const SHARING_APP: &str = "nfua-sharing";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeKind {
    Folder,
    Hosted,
    Users,
    Shares,
    Perf,
}

impl NodeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Folder => "folder",
            Self::Hosted => "hosted",
            Self::Users => "users",
            Self::Shares => "shares",
            Self::Perf => "perf",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NodeSpec {
    pub id: &'static str,
    pub name: &'static str,
    pub parent: Option<&'static str>,
    pub kind: NodeKind,
    pub icon: &'static str,
    pub desc: &'static str,
}

pub const NODES: &[NodeSpec] = &[
    NodeSpec {
        id: "compmgmt",
        name: "Computer Management (Local)",
        parent: None,
        kind: NodeKind::Folder,
        icon: "computer",
        desc: "",
    },
    NodeSpec {
        id: "systemtools",
        name: "System Tools",
        parent: Some("compmgmt"),
        kind: NodeKind::Folder,
        icon: "tools",
        desc: "Tools for scheduling tasks, viewing events, shared folders, local users and groups, performance and devices",
    },
    NodeSpec {
        id: "taskschd",
        name: "Task Scheduler",
        parent: Some("systemtools"),
        kind: NodeKind::Hosted,
        icon: "taskschd",
        desc: "Create and manage tasks that the computer runs at given times",
    },
    NodeSpec {
        id: "eventvwr",
        name: "Event Viewer",
        parent: Some("systemtools"),
        kind: NodeKind::Hosted,
        icon: "eventvwr",
        desc: "Shows the system's and the programs' log messages",
    },
    NodeSpec {
        id: "fsmgmt",
        name: "Shared Folders",
        parent: Some("systemtools"),
        kind: NodeKind::Shares,
        icon: "fsmgmt",
        desc: "Shows the folders this computer shares on the network",
    },
    NodeSpec {
        id: "fsmgmt/shares",
        name: "Shares",
        parent: Some("fsmgmt"),
        kind: NodeKind::Shares,
        icon: "fsmgmt",
        desc: "The folders and printers shared on the network",
    },
    NodeSpec {
        id: "fsmgmt/sessions",
        name: "Sessions",
        parent: Some("fsmgmt"),
        kind: NodeKind::Shares,
        icon: "users",
        desc: "Who is connected to this computer's shares",
    },
    NodeSpec {
        id: "fsmgmt/openfiles",
        name: "Open Files",
        parent: Some("fsmgmt"),
        kind: NodeKind::Shares,
        icon: "eventvwr",
        desc: "Files opened over the network",
    },
    NodeSpec {
        id: "lusrmgr",
        name: "Local Users and Groups",
        parent: Some("systemtools"),
        kind: NodeKind::Users,
        icon: "lusrmgr",
        desc: "The local user accounts and groups (read-only)",
    },
    NodeSpec {
        id: "lusrmgr/users",
        name: "Users",
        parent: Some("lusrmgr"),
        kind: NodeKind::Users,
        icon: "users",
        desc: "The local user accounts",
    },
    NodeSpec {
        id: "lusrmgr/groups",
        name: "Groups",
        parent: Some("lusrmgr"),
        kind: NodeKind::Users,
        icon: "groups",
        desc: "The local groups",
    },
    NodeSpec {
        id: "perfmon",
        name: "Performance",
        parent: Some("systemtools"),
        kind: NodeKind::Perf,
        icon: "perfmon",
        desc: "A summary of the processor and memory; Task Manager shows the full picture",
    },
    NodeSpec {
        id: "devmgmt",
        name: "Device Manager",
        parent: Some("systemtools"),
        kind: NodeKind::Hosted,
        icon: "devmgmt",
        desc: "Shows the hardware of this computer and its drivers",
    },
    NodeSpec {
        id: "msinfo",
        name: "System Information",
        parent: Some("systemtools"),
        kind: NodeKind::Hosted,
        icon: "msinfo",
        desc: "A live summary of this computer's hardware, firmware, kernel and software environment",
    },
    NodeSpec {
        id: "storage",
        name: "Storage",
        parent: Some("compmgmt"),
        kind: NodeKind::Folder,
        icon: "storage",
        desc: "Disks and volumes",
    },
    NodeSpec {
        id: "diskmgmt",
        name: "Disk Management",
        parent: Some("storage"),
        kind: NodeKind::Hosted,
        icon: "diskmgmt",
        desc: "Shows the disks and volumes; mounts and unmounts data volumes",
    },
    NodeSpec {
        id: "servicesapps",
        name: "Services and Applications",
        parent: Some("compmgmt"),
        kind: NodeKind::Folder,
        icon: "servicesapps",
        desc: "The system's and this session's services",
    },
    NodeSpec {
        id: "services",
        name: "Services",
        parent: Some("servicesapps"),
        kind: NodeKind::Hosted,
        icon: "services",
        desc: "Starts, stops and configures the system's and this session's services",
    },
];

#[derive(Debug, Clone, Copy)]
pub struct HostedAppSpec {
    pub node_id: &'static str,
    pub app: &'static str,
    pub run_file: &'static str,
    pub args: &'static [&'static str],
    pub title: &'static str,
    /// The native app supports `--embed-into` hosting; otherwise it opens in its own window.
    pub embeddable: bool,
}

pub const HOSTED_APPS: &[HostedAppSpec] = &[
    HostedAppSpec {
        node_id: "taskschd",
        app: "nfua-tasksched",
        run_file: "run.py",
        args: &[],
        title: "Task Scheduler",
        embeddable: true,
    },
    HostedAppSpec {
        node_id: "eventvwr",
        app: "nfua-eventviewer",
        run_file: "eventviewer.py",
        args: &[],
        title: "Event Viewer",
        embeddable: true,
    },
    HostedAppSpec {
        node_id: "lusrmgr",
        app: "nfua-accounts",
        run_file: "run.py",
        args: &["--lusrmgr"],
        title: "Local Users and Groups",
        embeddable: true,
    },
    HostedAppSpec {
        node_id: "devmgmt",
        app: "nfua-devmgr",
        run_file: "run.py",
        args: &[],
        title: "Device Manager",
        embeddable: true,
    },
    HostedAppSpec {
        node_id: "diskmgmt",
        app: "nfua-diskmgmt",
        run_file: "run.py",
        args: &[],
        title: "Disk Management",
        embeddable: true,
    },
    HostedAppSpec {
        node_id: "services",
        app: "nfua-services",
        run_file: "run.py",
        args: &[],
        title: "Services",
        embeddable: true,
    },
    HostedAppSpec {
        node_id: "msinfo",
        app: "nfua-msinfo",
        run_file: "run.py",
        args: &[],
        title: "System Information",
        embeddable: false,
    },
];

const ALIASES: &[(&str, &str)] = &[
    ("compmgmt", "compmgmt"),
    ("systemtools", "systemtools"),
    ("storage", "storage"),
    ("servicesapps", "servicesapps"),
    ("taskschd", "taskschd"),
    ("tasks", "taskschd"),
    ("eventvwr", "eventvwr"),
    ("events", "eventvwr"),
    ("fsmgmt", "fsmgmt"),
    ("shares", "fsmgmt/shares"),
    ("sessions", "fsmgmt/sessions"),
    ("openfiles", "fsmgmt/openfiles"),
    ("lusrmgr", "lusrmgr"),
    ("users", "lusrmgr/users"),
    ("groups", "lusrmgr/groups"),
    ("perfmon", "perfmon"),
    ("performance", "perfmon"),
    ("devmgmt", "devmgmt"),
    ("devices", "devmgmt"),
    ("diskmgmt", "diskmgmt"),
    ("disks", "diskmgmt"),
    ("services", "services"),
    ("msinfo", "msinfo"),
    ("msinfo32", "msinfo"),
    ("sysinfo", "msinfo"),
    // Legacy `wmimgmt.msc` now opens the live System Information snap-in.
    ("wmimgmt", "msinfo"),
];

pub fn env_var(suffix: &str) -> Option<String> {
    env::var(format!("{ENV_PREFIX}{suffix}"))
        .ok()
        .filter(|v| !v.is_empty())
}

pub fn node_by_id(id: &str) -> Option<&'static NodeSpec> {
    NODES.iter().find(|n| n.id == id)
}

pub fn children_of(parent_id: &str) -> Vec<&'static NodeSpec> {
    NODES
        .iter()
        .filter(|n| n.parent == Some(parent_id))
        .collect()
}

pub fn hosted_spec(node_id: &str) -> Option<&'static HostedAppSpec> {
    HOSTED_APPS.iter().find(|a| a.node_id == node_id)
}

/// Resolve a command-line snap-in word (`devmgmt`, `devmgmt.msc`, `Device Manager`, etc.).
pub fn resolve(word: &str) -> Option<&'static str> {
    let mut w = word.trim().to_ascii_lowercase();
    if let Some(stripped) = w.strip_suffix(".msc") {
        w = stripped.to_string();
    }
    if w.is_empty() {
        return None;
    }
    for &(alias, id) in ALIASES {
        if alias == w {
            return Some(id);
        }
    }
    for n in NODES {
        if n.id == w || n.name.to_ascii_lowercase() == w {
            return Some(n.id);
        }
    }
    None
}

pub fn python_bin() -> String {
    env_var("PYTHON").unwrap_or_else(|| "/usr/bin/python3".to_string())
}

pub fn apps_search_dirs() -> Vec<PathBuf> {
    if let Some(explicit) = env_var("APPS") {
        return vec![PathBuf::from(explicit)];
    }
    let mut dirs = Vec::new();
    // 1. Explicit apps folder (source checkouts)
    if let Some(d) = env::var_os("NFUA_APPS_DIR").filter(|v| !v.is_empty()) {
        dirs.push(PathBuf::from(d));
    }
    // 2. Packaged locations
    for sys in ["/usr/lib/nfua", "/usr/share/nfua"] {
        let p = PathBuf::from(sys);
        if p.is_dir() {
            dirs.push(p);
        }
    }
    // 3. Sibling of executable directory (or parent workspace)
    if let Ok(exe) = env::current_exe() {
        if let Some(p) = exe.parent() {
            dirs.push(p.to_path_buf());
            if let Some(gp) = p.parent() {
                dirs.push(gp.to_path_buf());
            }
        }
    }
    // 4. Per-user install (last: these folders may hold only an app's assets)
    let user_data = nfua_common_rs::paths::xdg_base(nfua_common_rs::paths::XdgKind::Data)
        .join(nfua_common_rs::paths::ROOT);
    if user_data.is_dir() {
        dirs.push(user_data);
    }
    dirs
}

pub fn find_app_folder(app: &str) -> PathBuf {
    let dirs = apps_search_dirs();
    for d in &dirs {
        let cand = d.join(app);
        if cand.is_dir() {
            return cand;
        }
    }
    dirs.into_iter()
        .next()
        .unwrap_or_else(|| PathBuf::from("/usr/lib/nfua"))
        .join(app)
}

fn is_executable(path: &Path) -> bool {
    fs::metadata(path)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
        .unwrap_or(false)
}

/// Locate an executable command by name. Honors `$NFUA_COMPMGMT_BIN` exclusively when set.
pub fn find_command(name: &str) -> Option<PathBuf> {
    if let Some(bin_dir) = env_var("BIN") {
        let p = PathBuf::from(bin_dir).join(name);
        return is_executable(&p).then_some(p);
    }
    if let Ok(path_var) = env::var("PATH") {
        for dir in env::split_paths(&path_var) {
            let p = dir.join(name);
            if is_executable(&p) {
                return Some(p);
            }
        }
    }
    let local_bin = nfua_common_rs::paths::home_dir()
        .join(".local")
        .join("bin")
        .join(name);
    if is_executable(&local_bin) {
        return Some(local_bin);
    }
    None
}

/// Probe whether `folder` has the `--embed-into` hosting hook (read-only static source scan).
pub fn has_hook(folder: &Path) -> bool {
    let Ok(rd) = fs::read_dir(folder) else {
        return false;
    };
    let mut py_files = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("py") && path.is_file() {
            py_files.push(path);
        }
    }
    let mut saw_parse = false;
    let mut saw_attach = false;
    for path in &py_files {
        let Ok(text) = fs::read_to_string(path) else {
            continue;
        };
        let has_parse = text.contains("embed.parse(") || text.contains("--embed-into");
        let has_attach = text.contains("embed.attach(");
        if has_parse && has_attach {
            return true;
        }
        if text.contains("embed.parse(") {
            saw_parse = true;
        }
        if has_attach {
            saw_attach = true;
        }
    }
    saw_parse && saw_attach
}

#[derive(Debug, Clone)]
pub struct AppInfo {
    pub title: &'static str,
    pub folder: PathBuf,
    #[allow(dead_code)]
    pub run_path: PathBuf,
    pub state: &'static str, // "embed" | "window" | "not_installed" | "missing"
    pub command: Vec<String>,
}

pub fn app_info(node_id: &str) -> Option<AppInfo> {
    let spec = hosted_spec(node_id)?;
    let folder = find_app_folder(spec.app);
    let run_path = folder.join(spec.run_file);
    let launcher = find_command(spec.app);
    // Prefer native Rust `nfua-*` binary on PATH over legacy Python `run.py`!
    // Only use `run.py` when `$NFUA_COMPMGMT_APPS` is explicitly set (test fixtures) or no native launcher exists.
    // Native snap-ins flagged `embeddable` support `--embed-into`; the rest open their own window.
    let prefer_native = launcher.is_some() && env_var("APPS").is_none();
    let state = if prefer_native {
        if spec.embeddable {
            "embed"
        } else {
            "window"
        }
    } else if !run_path.is_file() {
        "missing"
    } else if spec.embeddable && has_hook(&folder) {
        "embed"
    } else {
        "window"
    };

    let mut command = if prefer_native {
        let mut c = vec![launcher.as_ref().unwrap().to_string_lossy().into_owned()];
        for &a in spec.args {
            c.push(a.to_string());
        }
        c
    } else {
        let mut c = vec![python_bin(), run_path.to_string_lossy().into_owned()];
        for &a in spec.args {
            c.push(a.to_string());
        }
        c
    };
    if command.is_empty() {
        command.push(spec.app.to_string());
    }

    Some(AppInfo {
        title: spec.title,
        folder,
        run_path,
        state,
        command,
    })
}

pub fn sharing_installed() -> bool {
    find_command(SHARING_APP).is_some()
}

pub fn accounts_hosted() -> bool {
    app_info("lusrmgr")
        .map(|i| i.state == "embed")
        .unwrap_or(false)
}

pub fn effective_kind(node_id: &str) -> Option<NodeKind> {
    if node_id == "lusrmgr" && accounts_hosted() {
        return Some(NodeKind::Hosted);
    }
    node_by_id(node_id).map(|n| n.kind)
}

pub fn node_state(node_id: &str) -> &'static str {
    let Some(n) = node_by_id(node_id) else {
        return "missing";
    };
    match n.kind {
        NodeKind::Hosted => app_info(node_id).map(|i| i.state).unwrap_or("missing"),
        NodeKind::Shares => {
            if sharing_installed() {
                "builtin"
            } else {
                "not_installed"
            }
        }
        NodeKind::Users => {
            if node_id == "lusrmgr" && accounts_hosted() {
                "embed"
            } else {
                "builtin"
            }
        }
        NodeKind::Perf => "builtin",
        NodeKind::Folder => "folder",
    }
}

pub fn is_node_greyed(node_id: &str) -> bool {
    matches!(node_state(node_id), "not_installed" | "missing")
}

#[derive(Debug, Clone, Serialize)]
pub struct ListingRow {
    pub id: String,
    pub name: String,
    pub parent: Option<String>,
    pub kind: String,
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,
}

pub fn listing() -> Vec<ListingRow> {
    let hosted_acc = accounts_hosted();
    let mut out = Vec::with_capacity(NODES.len());
    for n in NODES {
        if hosted_acc && n.parent == Some("lusrmgr") {
            continue;
        }
        let st = node_state(n.id);
        let info = if n.kind == NodeKind::Hosted || st == "embed" {
            app_info(n.id)
        } else {
            None
        };
        out.push(ListingRow {
            id: n.id.to_string(),
            name: n.name.to_string(),
            parent: n.parent.map(str::to_string),
            kind: n.kind.as_str().to_string(),
            state: st.to_string(),
            folder: info
                .as_ref()
                .map(|i| i.folder.to_string_lossy().into_owned()),
            command: info.map(|i| i.command),
        });
    }
    out
}

pub fn format_listing_text() -> String {
    let rows = listing();
    let mut depths: HashMap<String, usize> = HashMap::new();
    let mut lines = Vec::with_capacity(rows.len());
    for r in &rows {
        let d = match r.parent.as_deref() {
            Some(p) => depths.get(p).copied().unwrap_or(0) + 1,
            None => 0,
        };
        depths.insert(r.id.clone(), d);
        let extra = match r.kind.as_str() {
            "hosted" => match r.state.as_str() {
                "embed" => "shown inside",
                "window" => "opens its own window (no embedding hook yet)",
                "not_installed" => "greyed: not installed",
                "missing" => "greyed: not found",
                other => other,
            },
            "users" if r.state == "embed" => "shown inside (User Accounts)",
            "shares" => {
                if r.state == "builtin" {
                    "built in, read-only"
                } else {
                    "greyed: folder sharing isn't installed"
                }
            }
            "users" => "built in, read-only",
            "perf" => "built in",
            _ => "",
        };
        let indent = "  ".repeat(d);
        let width = 34usize.saturating_sub(2 * d);
        lines.push(format!("{indent}{:<width$} {extra}", r.name));
    }
    lines.join("\n")
}

/// Environment for a hosted child snap-in: preserves ALL automation/agent safety gate
/// variables (agent-session env, `NFUA_AUTOMATION*`), strips activation/systemd noise,
/// and marks `NFUA_COMPMGMT_HOSTED=1`.
pub fn hosted_env() -> HashMap<String, String> {
    let mut env_map: HashMap<String, String> = env::vars().collect();
    for k in [
        "DESKTOP_STARTUP_ID",
        "XDG_ACTIVATION_TOKEN",
        "INVOCATION_ID",
        "JOURNAL_STREAM",
        "MANAGERPID",
        "SYSTEMD_EXEC_PID",
        "NOTIFY_SOCKET",
    ] {
        env_map.remove(k);
    }
    env_map.insert(format!("{ENV_PREFIX}HOSTED"), "1".to_string());
    env_map
}

/// Launch an external app in its own detached session while keeping all safety-gate env vars.
pub fn start_detached(argv: &[String]) -> bool {
    let Some((prog, args)) = argv.split_first() else {
        return false;
    };
    let mut env_map = hosted_env();
    env_map.remove(&format!("{ENV_PREFIX}HOSTED"));

    let mut cmd = Command::new(prog);
    cmd.args(args)
        .env_clear()
        .envs(&env_map)
        .current_dir(nfua_common_rs::paths::home_dir())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    // SAFETY: `setsid()` is async-signal-safe and detaches the child into its own session.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    cmd.spawn().is_ok()
}

/// Probe Settings' accounts page name (`nfua-settings --list-pages --json`) off the UI thread.
pub fn probe_settings_accounts_page() -> String {
    let Some(exe) = find_command("nfua-settings") else {
        return String::new();
    };
    let mut env_map = hosted_env();
    env_map.insert("QT_QPA_PLATFORM".to_string(), "offscreen".to_string());
    let Ok(out) = Command::new(exe)
        .args(["--list-pages", "--json"])
        .env_clear()
        .envs(&env_map)
        .stdin(Stdio::null())
        .output()
    else {
        return String::new();
    };
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(&out.stdout) else {
        return String::new();
    };
    let Some(arr) = val.as_array() else {
        return String::new();
    };
    let mut names = std::collections::HashSet::new();
    for item in arr {
        if let Some(obj) = item.as_object() {
            if let Some(n) = obj.get("name").and_then(|v| v.as_str()) {
                names.insert(n.to_string());
            }
            if let Some(aliases) = obj.get("aliases").and_then(|v| v.as_array()) {
                for a in aliases {
                    if let Some(s) = a.as_str() {
                        names.insert(s.to_string());
                    }
                }
            }
        }
    }
    for cand in [
        "accounts",
        "yourinfo",
        "otherusers",
        "signinoptions",
        "sign-in-options",
    ] {
        if names.contains(cand) {
            return cand.to_string();
        }
    }
    String::new()
}
