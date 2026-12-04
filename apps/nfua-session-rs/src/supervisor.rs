//! Session supervisor: `environment.d`, ordered core services with crash back-off, the XDG
//! autostart scanner and an orderly shutdown.

use std::collections::{BTreeMap, HashSet};
use std::env;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use nfua_common_rs::paths;
use serde_json::{json, Value};

use crate::config::{Restart, SessionConfig};
use crate::hotkeys::split_command;

// ------------------------------------------------------------------------------ environment.d

/// Variables that belong to this login and are never taken from a file.
const PROTECTED_ENV: &[&str] = &[
    "DISPLAY",
    "XAUTHORITY",
    "XDG_RUNTIME_DIR",
    "XDG_SESSION_ID",
    "XDG_SEAT",
    "XDG_VTNR",
    "DBUS_SESSION_BUS_ADDRESS",
    "HOME",
    "USER",
    "LOGNAME",
];

fn is_env_name(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with(|c: char| c.is_ascii_digit())
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn unquote(raw: &str) -> String {
    let mut out = String::new();
    let mut quote = None;
    let mut chars = raw.trim().chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (None, '"' | '\'') => quote = Some(c),
            (None | Some('"'), '\\') => out.extend(chars.next()),
            (_, c) => out.push(c),
        }
    }
    out
}

/// `$NAME`, `${NAME}`, `${NAME:-default}`, `${NAME:+alternative}` and `$$`. Nothing else is
/// special, so no command can ever run.
fn expand(text: &str, look: &dyn Fn(&str) -> Option<String>) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(pos) = rest.find('$') {
        out.push_str(&rest[..pos]);
        rest = &rest[pos + 1..];
        if let Some(after) = rest.strip_prefix('$') {
            out.push('$');
            rest = after;
            continue;
        }
        if let Some(body) = rest.strip_prefix('{') {
            // Find the matching brace: the default may hold a nested ${...}.
            let mut depth = 1;
            let end = body.char_indices().find(|(_, c)| {
                match c {
                    '{' => depth += 1,
                    '}' => depth -= 1,
                    _ => {}
                }
                depth == 0
            });
            if let Some((end, _)) = end {
                let inner = &body[..end];
                let cut = inner
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .unwrap_or(inner.len());
                let (name, op) = inner.split_at(cut);
                let value = look(name).filter(|v| !v.is_empty());
                let replaced = if !is_env_name(name) {
                    None
                } else if op.is_empty() {
                    Some(value.unwrap_or_default())
                } else if let Some(d) = op.strip_prefix(":-") {
                    Some(value.unwrap_or_else(|| expand(d, look)))
                } else {
                    op.strip_prefix(":+")
                        .map(|a| if value.is_some() { expand(a, look) } else { String::new() })
                };
                if let Some(r) = replaced {
                    out.push_str(&r);
                    rest = &body[end + 1..];
                    continue;
                }
            }
            out.push('$');
            continue;
        }
        let len = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(rest.len());
        if is_env_name(&rest[..len]) {
            out.push_str(&look(&rest[..len]).unwrap_or_default());
            rest = &rest[len..];
        } else {
            out.push('$');
        }
    }
    out.push_str(rest);
    out
}

/// Read every `*.conf` of `dir` in name order. Later files see the values of earlier ones;
/// `base` answers for everything else.
pub fn read_environment_d(
    dir: &Path,
    base: &dyn Fn(&str) -> Option<String>,
) -> BTreeMap<String, String> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .map(|d| d.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    files.retain(|p| p.extension().is_some_and(|e| e == "conf"));
    files.sort();
    let mut out: BTreeMap<String, String> = BTreeMap::new();
    for file in files {
        let Ok(text) = fs::read_to_string(&file) else { continue };
        let joined = text.replace("\\\n", "");
        for line in joined.lines().map(str::trim) {
            if line.starts_with(['#', ';']) {
                continue;
            }
            let Some((name, raw)) = line.split_once('=') else { continue };
            let name = name.trim();
            if !is_env_name(name) || PROTECTED_ENV.contains(&name) {
                continue;
            }
            let value = expand(&unquote(raw), &|n| out.get(n).cloned().or_else(|| base(n)));
            if !value.contains('\0') {
                out.insert(name.to_string(), value);
            }
        }
    }
    out
}

// ------------------------------------------------------------------------------ programs

fn is_executable(p: &Path) -> bool {
    fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// Folders programs are looked up in: `~/.local/bin`, then `$PATH`.
pub fn program_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![paths::home_dir().join(".local/bin")];
    if let Some(p) = env::var_os("PATH") {
        dirs.extend(env::split_paths(&p).filter(|d| d.is_absolute()));
    }
    dirs
}

/// Absolute path of `program`, or `None` when it is not installed.
pub fn find_program(program: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    if program.contains('/') {
        return Some(PathBuf::from(program)).filter(|p| is_executable(p));
    }
    dirs.iter().map(|d| d.join(program)).find(|p| is_executable(p))
}

/// Start `argv` in its own process group without waiting. The pid is reaped by the main loop.
pub fn spawn(argv: &[String], dirs: &[PathBuf], cwd: Option<&Path>) -> io::Result<i32> {
    let Some(program) = argv.first().map(String::as_str).filter(|p| !p.is_empty()) else {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty command"));
    };
    let path = find_program(program, dirs)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("{program}: not found")))?;
    let mut cmd = Command::new(path);
    // Multi-call binaries look at argv[0], so it stays what the command says.
    cmd.arg0(program)
        .args(&argv[1..])
        .stdin(Stdio::null())
        .process_group(0)
        .env_remove("NFUA_SHELL_APPLET")
        .env_remove("NFUA_SHELL_APPLET_PID");
    if let Some(dir) = cwd.filter(|d| d.is_dir()) {
        cmd.current_dir(dir);
    }
    // Dropping the handle neither kills nor waits.
    cmd.spawn().map(|child| child.id() as i32)
}

// ------------------------------------------------------------------------------ XDG autostart

/// What happens with an autostart entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Run,
    Skip(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutostartEntry {
    /// File name, the key user files override system files by.
    pub id: String,
    pub name: String,
    pub argv: Vec<String>,
    pub cwd: Option<PathBuf>,
    /// Only hides the entry from menus; it still starts (most system helpers set it).
    pub no_display: bool,
    pub decision: Decision,
}

/// `~/.config/autostart`, then `autostart` below every `$XDG_CONFIG_DIRS` folder.
pub fn autostart_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![paths::xdg_base(paths::XdgKind::Config).join("autostart")];
    let system = env::var("XDG_CONFIG_DIRS")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "/etc/xdg".into());
    dirs.extend(
        env::split_paths(&system)
            .filter(|d| d.is_absolute())
            .map(|d| d.join("autostart")),
    );
    dirs
}

fn desktop_group(text: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut inside = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            inside = line == "[Desktop Entry]";
        } else if inside && !line.starts_with('#') {
            if let Some((k, v)) = line.split_once('=') {
                out.entry(k.trim().to_string()).or_insert_with(|| v.trim().to_string());
            }
        }
    }
    out
}

fn unescape_value(s: &str) -> String {
    let mut out = String::new();
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('s') => out.push(' '),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            Some(other) => out.extend(['\\', other]),
            None => out.push('\\'),
        }
    }
    out
}

/// Split an `Exec` value and drop its field codes (`%f %F %u %U` and the deprecated ones);
/// `%c` is the name, `%k` the file and `%%` a percent sign.
pub fn parse_exec(exec: &str, name: &str, file: &Path) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for arg in split_command(&unescape_value(exec))? {
        let mut word = String::new();
        let mut had_code = false;
        let mut chars = arg.chars();
        while let Some(c) = chars.next() {
            if c != '%' {
                word.push(c);
                continue;
            }
            match chars.next() {
                Some('%') => word.push('%'),
                Some('c') => word.push_str(name),
                Some('k') => word.push_str(&file.to_string_lossy()),
                Some(c) if "fFuUdDnNvmi".contains(c) => had_code = true,
                Some(other) => word.extend(['%', other]),
                None => word.push('%'),
            }
        }
        if !(had_code && word.is_empty()) {
            out.push(word);
        }
    }
    match out.first() {
        Some(p) if !p.is_empty() => Ok(out),
        _ => Err("empty Exec".into()),
    }
}

fn evaluate(id: &str, file: &Path, desktops: &[String], dirs: &[PathBuf]) -> AutostartEntry {
    // An unreadable user file (or a link to /dev/null) still masks the system one.
    let keys = desktop_group(&fs::read_to_string(file).unwrap_or_default());
    let text = |k: &str| keys.get(k).map(String::as_str).unwrap_or("");
    let truthy = |k: &str| matches!(text(k), "true" | "1");
    let lists_us = |k: &str| {
        text(k)
            .split(';')
            .map(str::trim)
            .any(|d| !d.is_empty() && desktops.iter().any(|o| o == d))
    };
    let name = unescape_value(text("Name"));
    let mut entry = AutostartEntry {
        id: id.to_string(),
        argv: Vec::new(),
        cwd: Some(text("Path")).filter(|p| !p.is_empty()).map(PathBuf::from),
        no_display: truthy("NoDisplay"),
        decision: Decision::Run,
        name,
    };
    let exec = parse_exec(text("Exec"), &entry.name, file);
    let skip = if keys.is_empty() {
        Some("empty file")
    } else if truthy("Hidden") {
        Some("hidden")
    } else if matches!(text("Type"), t if !t.is_empty() && t != "Application") {
        Some("not an application")
    } else if text("X-GNOME-Autostart-enabled") == "false" {
        Some("switched off")
    } else if !matches!(text("RunHook"), "" | "0") {
        Some("not a sign-in entry")
    } else if keys.contains_key("OnlyShowIn") && !lists_us("OnlyShowIn") {
        Some("for other desktops")
    } else if lists_us("NotShowIn") {
        Some("not for this desktop")
    } else if !text("TryExec").is_empty()
        && find_program(&unescape_value(text("TryExec")), dirs).is_none()
    {
        Some("TryExec not found")
    } else {
        match &exec {
            Err(_) => Some("bad Exec"),
            Ok(argv) if find_program(&argv[0], dirs).is_none() => Some("program not found"),
            Ok(_) => None,
        }
    };
    entry.argv = exec.unwrap_or_default();
    if let Some(why) = skip {
        entry.decision = Decision::Skip(why);
    }
    entry
}

/// Scan `folders` (most important first). The first file of a name wins, even when it only says
/// `Hidden=true`. Entries come back sorted by file name.
pub fn scan_autostart(
    folders: &[PathBuf],
    desktops: &[String],
    program_dirs: &[PathBuf],
) -> Vec<AutostartEntry> {
    let mut chosen: BTreeMap<String, PathBuf> = BTreeMap::new();
    for folder in folders {
        for e in fs::read_dir(folder).into_iter().flatten().flatten() {
            if let Some(id) = e.file_name().to_str().filter(|n| n.ends_with(".desktop")) {
                chosen.entry(id.to_string()).or_insert_with(|| e.path());
            }
        }
    }
    chosen
        .iter()
        .map(|(id, file)| evaluate(id, file, desktops, program_dirs))
        .collect()
}

// ------------------------------------------------------------------------------ core services

/// Shell services in start order (the window manager comes first and is added separately).
const CORE: &[(&str, &str)] = &[
    ("nfua-desktop", "nfua-desktop"),
    ("nfua-taskbar", "nfua-taskbar --daemon"),
    ("nfua-actioncenter", "nfua-actioncenter --daemon"),
    ("nfua-startmenu", "nfua-startmenu --daemon"),
    ("nfua-searchd", "nfua-searchd"),
    ("nfua-clipboard", "nfua-clipboard --daemon"),
    ("nfua-alttab", "nfua-alttab --daemon"),
    ("nfua-osd", "nfua-osd --daemon"),
    ("nfua-cad", "nfua-cad --daemon"),
    ("nfua-lockscreen", "nfua-lockscreen --daemon"),
    // Hands over to its own guarded unit and returns.
    ("nfua-power", "nfua-power --start"),
    ("nfua-polkit-agent", "nfua-polkit-agent --daemon"),
];
/// Window managers tried in order when none is configured.
const WINDOW_MANAGERS: &[&str] = &["nfua-wm", "xfwm4"];
/// Pause between SIGKILL rounds while children are still not reaped after the stop timeout.
const KILL_STEP: Duration = Duration::from_millis(250);
/// Name of the window manager service.
pub const WM: &str = "window-manager";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Waiting,
    Running,
    /// Crashed; starts again at the given time.
    Backoff(Instant),
    /// Ended by itself without an error, or was told to stop.
    Stopped,
    /// Crashed too often.
    Failed,
    Missing,
}

impl State {
    fn name(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Running => "running",
            Self::Backoff(_) => "backoff",
            Self::Stopped => "stopped",
            Self::Failed => "failed",
            Self::Missing => "missing",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Service {
    pub name: String,
    pub argv: Vec<String>,
    pub restart: Restart,
    pub state: State,
    pub pid: i32,
    /// Crashes in a row.
    pub crashes: u32,
    pub restarts: u32,
    pub last_exit: Option<String>,
    started: Option<Instant>,
}

impl Service {
    fn new(name: &str, argv: Vec<String>, restart: Restart) -> Self {
        Self {
            name: name.into(),
            argv,
            restart,
            state: State::Waiting,
            pid: 0,
            crashes: 0,
            restarts: 0,
            last_exit: None,
            started: None,
        }
    }
}

/// The ordered service list for these settings. Not installed services are kept as `Missing`.
pub fn build_services(cfg: &SessionConfig, dirs: &[PathBuf]) -> Vec<Service> {
    let wm_argv = match cfg.text("window_manager").trim() {
        "" => WINDOW_MANAGERS
            .iter()
            .find(|w| find_program(w, dirs).is_some())
            .or(WINDOW_MANAGERS.first())
            .map(|w| vec![(*w).to_string()])
            .unwrap_or_default(),
        own => split_command(own).unwrap_or_default(),
    };
    let mut list = vec![Service::new(WM, wm_argv, Restart::OnFailure)];
    for (name, command) in CORE {
        let argv = command.split(' ').map(str::to_string).collect();
        list.push(Service::new(name, argv, Restart::OnFailure));
    }
    for o in &cfg.services {
        let argv = o.command.as_deref().and_then(|c| split_command(c).ok());
        match list.iter_mut().find(|s| s.name == o.name) {
            Some(s) => {
                s.argv = argv.unwrap_or_else(|| std::mem::take(&mut s.argv));
                s.restart = o.restart.unwrap_or(s.restart);
            }
            None => {
                if let Some(argv) = argv {
                    list.push(Service::new(&o.name, argv, o.restart.unwrap_or(Restart::OnFailure)));
                }
            }
        }
    }
    list.retain(|s| !cfg.services.iter().any(|o| o.name == s.name && !o.enabled));
    for s in &mut list {
        if s.argv.first().and_then(|p| find_program(p, dirs)).is_none() {
            s.state = State::Missing;
        }
    }
    list
}

/// Pause before start number `crashes` (1 = first crash): doubles every time up to `cap`.
pub fn backoff_delay(crashes: u32, base: Duration, cap: Duration) -> Duration {
    base.saturating_mul(1u32.checked_shl(crashes.saturating_sub(1)).unwrap_or(u32::MAX))
        .min(cap)
}

/// How a process ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Code(i32),
    Signal(i32),
}

impl Exit {
    fn from_wait(status: i32) -> Self {
        if libc::WIFSIGNALED(status) {
            Self::Signal(libc::WTERMSIG(status))
        } else {
            Self::Code(libc::WEXITSTATUS(status))
        }
    }

    /// Exit code 0 or a polite signal: somebody stopped it on purpose.
    fn is_clean(self) -> bool {
        matches!(
            self,
            Self::Code(0) | Self::Signal(libc::SIGTERM | libc::SIGINT | libc::SIGHUP)
        )
    }

    fn text(self) -> String {
        match self {
            Self::Code(c) => format!("exit code {c}"),
            Self::Signal(s) => format!("signal {s}"),
        }
    }
}

/// Collect every finished child (never blocks).
pub fn reap_children() -> Vec<(i32, Exit)> {
    let mut out = Vec::new();
    loop {
        let mut status = 0;
        // SAFETY: plain waitpid with a valid status pointer.
        let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
        if pid <= 0 {
            return out;
        }
        out.push((pid, Exit::from_wait(status)));
    }
}

/// Signal the whole process group of a child that was not reaped yet.
fn signal_group(pid: i32, sig: i32) {
    if pid > 1 {
        // SAFETY: the group leader is our own unreaped child, so its id cannot be reused.
        unsafe { libc::kill(-pid, sig) };
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Idle,
    /// The window manager runs; the rest starts when it is ready or at the deadline.
    WaitWm(Instant),
    /// Services run; autostart follows at the given time.
    WaitAutostart(Instant),
    Up,
    Stopping { kill_at: Instant, wm_signalled: bool },
}

/// All children of the session.
pub struct Supervisor {
    pub services: Vec<Service>,
    pub autostart: Vec<AutostartEntry>,
    /// Autostart and hotkey programs still running: pid and what it is.
    apps: BTreeMap<i32, String>,
    dirs: Vec<PathBuf>,
    phase: Phase,
    base: Duration,
    cap: Duration,
    limit: u32,
    stable: Duration,
    wm_wait: Duration,
    autostart_delay: Duration,
    stop_wait: Duration,
    /// The D-Bus / systemd activation environment is still being updated: the shell services
    /// (which may start D-Bus services on demand) wait for it, the window manager does not.
    env_pending: bool,
}

/// How often the window manager's readiness is looked up when no X event wakes the loop first.
pub const WM_POLL_STEP: Duration = Duration::from_millis(50);

/// The shell services start once the window manager is ready (or its wait is over) and the
/// activation environment is in place, whichever comes last.
pub fn services_due(now: Instant, wm_deadline: Instant, wm_ready: bool, env_pending: bool) -> bool {
    !env_pending && (wm_ready || now >= wm_deadline)
}

impl Supervisor {
    /// Supervisor without services (hotkey programs only).
    pub fn new(cfg: &SessionConfig) -> Self {
        Self {
            services: Vec::new(),
            autostart: Vec::new(),
            apps: BTreeMap::new(),
            dirs: program_dirs(),
            phase: Phase::Idle,
            base: cfg.millis("restart_base_ms"),
            cap: cfg.millis("restart_cap_ms"),
            limit: cfg.int("restart_limit") as u32,
            stable: cfg.millis("stable_after_ms"),
            wm_wait: cfg.millis("wm_wait_ms"),
            autostart_delay: cfg.millis("autostart_delay_ms"),
            stop_wait: cfg.millis("shutdown_timeout_ms"),
            env_pending: false,
        }
    }

    /// Load services and autostart entries and start the window manager.
    pub fn start(&mut self, cfg: &SessionConfig, desktops: &[String], now: Instant) {
        self.services = build_services(cfg, &self.dirs);
        if cfg.flag("autostart") {
            self.autostart = scan_autostart(&autostart_dirs(), desktops, &self.dirs);
            // The shell's own services have autostart files for other sessions, too.
            let core: HashSet<String> = self
                .services
                .iter()
                .filter(|s| s.state != State::Missing)
                .filter_map(|s| base_name(&s.argv))
                .collect();
            for e in &mut self.autostart {
                if e.decision == Decision::Run && base_name(&e.argv).is_some_and(|b| core.contains(&b)) {
                    e.decision = Decision::Skip("core service");
                }
            }
        }
        self.launch(0, now);
        let wait = if self.services.first().is_some_and(|s| s.state == State::Running) {
            self.wm_wait
        } else {
            Duration::ZERO
        };
        self.phase = Phase::WaitWm(now + wait);
    }

    /// Start a program for a hotkey.
    pub fn run_app(&mut self, argv: &[String]) -> io::Result<i32> {
        let pid = spawn(argv, &self.dirs, None)?;
        self.apps.insert(pid, argv.first().cloned().unwrap_or_default());
        Ok(pid)
    }

    fn launch(&mut self, i: usize, now: Instant) {
        let Some(s) = self.services.get_mut(i) else { return };
        if !matches!(s.state, State::Waiting | State::Backoff(_)) {
            return;
        }
        match spawn(&s.argv, &self.dirs, None) {
            Ok(pid) => {
                s.pid = pid;
                s.state = State::Running;
                s.started = Some(now);
            }
            Err(e) => {
                crate::log(&format!("{}: {e}", s.name));
                s.last_exit = Some(e.to_string());
                self.crashed(i, now);
            }
        }
    }

    fn crashed(&mut self, i: usize, now: Instant) {
        let s = &mut self.services[i];
        s.crashes += 1;
        if self.limit != 0 && s.crashes > self.limit {
            s.state = State::Failed;
            crate::log(&format!("{}: gave up after {} crashes in a row", s.name, s.crashes));
        } else {
            s.state = State::Backoff(now + backoff_delay(s.crashes, self.base, self.cap));
        }
    }

    /// Book a finished child.
    pub fn on_exit(&mut self, pid: i32, exit: Exit, now: Instant) {
        if self.apps.remove(&pid).is_some() {
            return;
        }
        let Some(i) = self.services.iter().position(|s| s.pid == pid) else { return };
        let s = &mut self.services[i];
        s.pid = 0;
        s.last_exit = Some(exit.text());
        if s.started.take().is_some_and(|t| now.duration_since(t) >= self.stable) {
            s.crashes = 0;
        }
        let again = match s.restart {
            Restart::Always => true,
            Restart::OnFailure => !exit.is_clean(),
            Restart::Never => false,
        };
        if matches!(self.phase, Phase::Stopping { .. }) || !again {
            s.state = State::Stopped;
            return;
        }
        crate::log(&format!("{}: ended with {}", s.name, exit.text()));
        self.crashed(i, now);
    }

    /// Hold (or release) the shell services until the activation environment is updated.
    pub fn set_env_pending(&mut self, pending: bool) {
        self.env_pending = pending;
    }

    pub fn waiting_for_wm(&self) -> bool {
        matches!(self.phase, Phase::WaitWm(_))
    }

    /// Do whatever is due. `wm_ready` ends the wait for the window manager early.
    pub fn tick(&mut self, now: Instant, wm_ready: bool) {
        for i in 0..self.services.len() {
            if matches!(self.services[i].state, State::Backoff(at) if at <= now) && !self.stopping() {
                self.services[i].restarts += 1;
                self.launch(i, now);
            }
        }
        match self.phase {
            Phase::WaitWm(deadline) if services_due(now, deadline, wm_ready, self.env_pending) => {
                // Independent daemons: all are spawned back to back in start order, none waits
                // for another (each finds its own peers over D-Bus / X11 when it needs them).
                for i in 1..self.services.len() {
                    self.launch(i, now);
                }
                self.phase = Phase::WaitAutostart(now + self.autostart_delay);
            }
            Phase::WaitAutostart(at) if now >= at => {
                let due: Vec<AutostartEntry> = self
                    .autostart
                    .iter()
                    .filter(|e| e.decision == Decision::Run)
                    .cloned()
                    .collect();
                for e in due {
                    match spawn(&e.argv, &self.dirs, e.cwd.as_deref()) {
                        Ok(pid) => {
                            self.apps.insert(pid, e.id);
                        }
                        Err(err) => crate::log(&format!("autostart {}: {err}", e.id)),
                    }
                }
                self.phase = Phase::Up;
            }
            Phase::Stopping { kill_at, wm_signalled } => {
                let others_left = !self.apps.is_empty()
                    || self.services.iter().any(|s| s.pid != 0 && s.name != WM);
                if now >= kill_at {
                    self.signal_all(libc::SIGKILL, |_| true);
                } else if !wm_signalled && !others_left {
                    self.signal_all(libc::SIGTERM, |name| name == WM);
                    self.phase = Phase::Stopping { kill_at, wm_signalled: true };
                }
            }
            _ => {}
        }
    }

    /// When [`Self::tick`] has to run next.
    pub fn next_deadline(&self, now: Instant) -> Option<Instant> {
        let phase = match self.phase {
            // The readiness of the window manager is looked up in short steps.
            // An X PropertyNotify on the root window usually wakes the loop much earlier.
            Phase::WaitWm(at) => Some(at.max(now).min(now + WM_POLL_STEP)),
            Phase::WaitAutostart(at) => Some(at),
            // After SIGKILL only SIGCHLD is left (it comes through the signal pipe); the slow step
            // only repeats the SIGKILL for a child stuck in the kernel, without spinning.
            Phase::Stopping { kill_at, .. } => Some(kill_at.max(now + KILL_STEP)),
            Phase::Idle | Phase::Up => None,
        };
        self.services
            .iter()
            .filter_map(|s| match s.state {
                State::Backoff(at) if !self.stopping() => Some(at),
                _ => None,
            })
            .chain(phase)
            .min()
    }

    fn signal_all(&self, sig: i32, pick: impl Fn(&str) -> bool) {
        for s in self.services.iter().rev() {
            if s.pid != 0 && pick(&s.name) {
                signal_group(s.pid, sig);
            }
        }
        if sig == libc::SIGKILL {
            self.apps.keys().for_each(|&pid| signal_group(pid, sig));
        }
    }

    /// Ask everything to end: programs and services first, the window manager last.
    pub fn begin_stop(&mut self, now: Instant) {
        if self.stopping() {
            return;
        }
        self.phase = Phase::Stopping {
            kill_at: now + self.stop_wait,
            wm_signalled: false,
        };
        self.apps.keys().for_each(|&pid| signal_group(pid, libc::SIGTERM));
        self.signal_all(libc::SIGTERM, |name| name != WM);
    }

    pub fn stopping(&self) -> bool {
        matches!(self.phase, Phase::Stopping { .. })
    }

    /// Nothing of ours runs any more.
    pub fn all_gone(&self) -> bool {
        self.apps.is_empty() && self.services.iter().all(|s| s.pid == 0)
    }

    /// `--status` section.
    pub fn status(&self) -> Value {
        let phase = match self.phase {
            Phase::Idle => "idle",
            Phase::WaitWm(_) => "waiting for the window manager",
            Phase::WaitAutostart(_) => "starting",
            Phase::Up => "up",
            Phase::Stopping { .. } => "stopping",
        };
        let services: Vec<Value> = self
            .services
            .iter()
            .map(|s| {
                json!({
                    "name": s.name, "command": s.argv.join(" "), "state": s.state.name(),
                    "pid": s.pid, "restarts": s.restarts, "last_exit": s.last_exit,
                })
            })
            .collect();
        let autostart: Vec<Value> = self
            .autostart
            .iter()
            .map(|e| {
                let (run, why) = match e.decision {
                    Decision::Run => (true, ""),
                    Decision::Skip(why) => (false, why),
                };
                json!({"id": e.id, "name": e.name, "run": run, "why": why, "no_display": e.no_display})
            })
            .collect();
        json!({"phase": phase, "services": services, "autostart": autostart, "apps": self.apps.len()})
    }
}

fn base_name(argv: &[String]) -> Option<String> {
    Some(argv.first()?.rsplit('/').next()?.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Map;

    struct Tmp(PathBuf);

    impl Tmp {
        fn new(tag: &str) -> Self {
            let dir = env::temp_dir().join(format!("nfua-session-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn file(&self, rel: &str, text: &str) -> PathBuf {
            let p = self.0.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, text).unwrap();
            p
        }
        fn program(&self, name: &str) -> PathBuf {
            let p = self.file(&format!("bin/{name}"), "#!/bin/sh\n");
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
            p
        }
    }

    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn cfg(v: Value) -> SessionConfig {
        SessionConfig::from_map(v.as_object().unwrap_or(&Map::new()))
    }

    #[test]
    fn environment_files_are_read_without_a_shell() {
        let t = Tmp::new("env");
        t.file("10-a.conf", "# note\nA=one\nB = \"two words\"\nBAD-NAME=x\nDISPLAY=:0\nHOME=/x\n");
        t.file("20-b.conf", "C=$A/${B}:${NOPE:-d ${A}}:${A:+set}:${NOPE:+x}\nD='$(touch x)`y`'\nE=$$5 $ ${A\nP=/q:$PATH\nL=a\\\nb\n");
        t.file("ignored.txt", "Z=1\n");
        let env = read_environment_d(&t.0, &|n| (n == "PATH").then(|| "/bin".to_string()));
        assert_eq!(env["A"], "one");
        assert_eq!(env["B"], "two words");
        assert_eq!(env["C"], "one/two words:d one:set:");
        assert_eq!(env["D"], "$(touch x)`y`");
        assert_eq!(env["E"], "$5 $ ${A");
        assert_eq!(env["P"], "/q:/bin");
        assert_eq!(env["L"], "ab");
        assert_eq!(env.len(), 7);
    }

    #[test]
    fn exec_field_codes() {
        let f = Path::new("/x/a.desktop");
        let p = |s: &str| parse_exec(s, "My App", f).unwrap();
        assert_eq!(p("app %u --x %F %U %f"), ["app", "--x"]);
        assert_eq!(p("app --name=%c 100%% %k %i --file=%f"), ["app", "--name=My App", "100%", "/x/a.desktop", "--file="]);
        assert_eq!(p(r#""/opt/my app/run" "a\\$b" ''"#), ["/opt/my app/run", "a$b", ""]);
        assert!(parse_exec("%U", "", f).is_err());
        assert!(parse_exec("", "", f).is_err());
    }

    #[test]
    fn autostart_precedence_and_filters() {
        let t = Tmp::new("autostart");
        t.program("app");
        let bins = vec![t.0.join("bin")];
        let entry = |extra: &str| format!("[Desktop Entry]\nType=Application\nName=N\nExec=app %U\n{extra}\n[Other]\nHidden=true\n");
        for (name, extra) in [
            ("plain", ""),
            ("nodisplay", "NoDisplay=true"),
            ("only-us", "OnlyShowIn=GNOME;NFUA;"),
            ("only-other", "OnlyShowIn=GNOME;"),
            ("not-us", "NotShowIn=NFUA;"),
            ("not-other", "NotShowIn=GNOME;"),
            ("try-ok", "TryExec=app"),
            ("try-bad", "TryExec=missing-program"),
            ("off", "X-GNOME-Autostart-enabled=false"),
            ("hook", "RunHook=1"),
            ("masked", ""),
            ("revived", "Hidden=true"),
            ("nulled", ""),
        ] {
            t.file(&format!("sys/{name}.desktop"), &entry(extra));
        }
        t.file("sys/noprog.desktop", "[Desktop Entry]\nExec=missing-program\n");
        t.file("sys/readme.txt", &entry(""));
        t.file("user/masked.desktop", "[Desktop Entry]\nHidden=true\n");
        t.file("user/revived.desktop", &entry("").replace("app %U", "app --user"));
        std::os::unix::fs::symlink("/dev/null", t.0.join("user/nulled.desktop")).unwrap();

        let list = scan_autostart(&[t.0.join("user"), t.0.join("sys")], &["NFUA".to_string()], &bins);
        let run: Vec<&str> = list
            .iter()
            .filter(|e| e.decision == Decision::Run)
            .map(|e| e.id.trim_end_matches(".desktop"))
            .collect();
        assert_eq!(run, ["nodisplay", "not-other", "only-us", "plain", "revived", "try-ok"]);
        let find = |id: &str| list.iter().find(|e| e.id == format!("{id}.desktop")).unwrap();
        assert_eq!(find("revived").argv, ["app", "--user"]);
        assert!(find("nodisplay").no_display);
        assert_eq!(find("masked").decision, Decision::Skip("hidden"));
        assert_eq!(find("nulled").decision, Decision::Skip("empty file"));
        assert_eq!(find("hook").decision, Decision::Skip("not a sign-in entry"));
        assert_eq!(list.len(), 14);
    }

    #[test]
    fn service_list_order_fallback_and_overrides() {
        let t = Tmp::new("services");
        let bins = vec![t.0.join("bin")];
        t.program("xfwm4");
        t.program("nfua-taskbar");
        t.program("extra");
        let list = build_services(&cfg(json!({})), &bins);
        assert_eq!((list[0].name.as_str(), list[0].argv[0].as_str()), (WM, "xfwm4"));
        assert_eq!(list.len(), 13);
        assert_eq!(list[1].state, State::Missing);
        assert_eq!((list[2].name.as_str(), list[2].state), ("nfua-taskbar", State::Waiting));

        t.program("nfua-wm");
        let c = cfg(json!({"services": [
            {"name": "nfua-taskbar", "command": "extra --bar", "restart": "always"},
            {"name": "nfua-osd", "enabled": false},
            {"name": "own", "command": "extra"}
        ]}));
        let list = build_services(&c, &bins);
        assert_eq!(list[0].argv[0], "nfua-wm");
        assert_eq!((list[2].argv.join(" ").as_str(), list[2].restart), ("extra --bar", Restart::Always));
        assert!(!list.iter().any(|s| s.name == "nfua-osd"));
        assert_eq!(list.last().unwrap().name, "own");
    }

    #[test]
    fn empty_or_odd_commands_never_panic() {
        let dirs = [PathBuf::from("/nonexistent-nfua-bin")];
        for argv in [vec![], vec![String::new()], vec![String::new(), "x".into()], vec!["no-such-program-xyz".into()]] {
            assert!(spawn(&argv, &dirs, None).is_err(), "{argv:?}");
        }
        let mut sup = Supervisor::new(&cfg(json!({})));
        assert!(sup.run_app(&[]).is_err());
        assert!(sup.all_gone());
        // Stopping without children: a deadline that never spins.
        let now = Instant::now();
        sup.begin_stop(now);
        let at = sup.next_deadline(now + Duration::from_secs(60)).unwrap();
        assert!(at >= now + Duration::from_secs(60) + KILL_STEP);
    }

    #[test]
    fn hostile_environment_and_desktop_files() {
        let t = Tmp::new("hostile");
        t.file("a.conf", "=x\n=\nX=${\nY=${A:-${B:-${C\nZ=$\nW=\"\\\nV=${A:?boom}\n\u{0}=1\n");
        let env = read_environment_d(&t.0, &|_| None);
        assert_eq!(env.get("X").map(String::as_str), Some("${"));
        assert!(env.contains_key("Y") && env.contains_key("Z"));
        // A trailing backslash joins the next line, as in a shell.
        assert!(!env.contains_key("V") && env["W"].contains("V="));
        // Garbage desktop files are skipped, not fatal.
        t.file("auto/bin.desktop", "\u{0}\u{ff}[Desktop Entry]\nExec=\"unclosed\n");
        t.file("auto/empty-exec.desktop", "[Desktop Entry]\nExec=%U %f\n");
        t.file("auto/backslash.desktop", "[Desktop Entry]\nExec=a\\\n");
        let list = scan_autostart(&[t.0.join("auto")], &[], &[]);
        assert_eq!(list.len(), 3);
        assert!(list.iter().all(|e| e.decision != Decision::Run));
    }

    #[test]
    fn backoff_doubles_up_to_the_cap() {
        let ms = Duration::from_millis;
        let d = |n| backoff_delay(n, ms(500), ms(30_000));
        assert_eq!((d(1), d(2), d(3), d(7)), (ms(500), ms(1000), ms(2000), ms(30_000)));
        assert_eq!(d(u32::MAX), ms(30_000));
    }

    #[test]
    fn crash_policy() {
        let c = cfg(json!({"restart_limit": 2, "restart_base_ms": 100, "stable_after_ms": 1000}));
        let mut sup = Supervisor::new(&c);
        let now = Instant::now();
        let arm = |sup: &mut Supervisor, at| {
            sup.services[0].pid = 4_000_000;
            sup.services[0].state = State::Running;
            sup.services[0].started = Some(at);
        };
        sup.services = vec![Service::new("x", vec!["x".into()], Restart::OnFailure)];
        sup.phase = Phase::Up;

        arm(&mut sup, now);
        sup.on_exit(4_000_000, Exit::Signal(libc::SIGSEGV), now);
        assert_eq!(sup.services[0].state, State::Backoff(now + Duration::from_millis(100)));
        assert_eq!(sup.next_deadline(now), Some(now + Duration::from_millis(100)));
        arm(&mut sup, now);
        sup.on_exit(4_000_000, Exit::Code(1), now);
        assert_eq!(sup.services[0].state, State::Backoff(now + Duration::from_millis(200)));
        arm(&mut sup, now);
        sup.on_exit(4_000_000, Exit::Code(1), now);
        assert_eq!(sup.services[0].state, State::Failed);

        // A long run clears the count.
        arm(&mut sup, now);
        sup.on_exit(4_000_000, Exit::Code(1), now + Duration::from_secs(2));
        assert_eq!(sup.services[0].crashes, 1);
        // A polite end is not a crash.
        for exit in [Exit::Code(0), Exit::Signal(libc::SIGTERM)] {
            arm(&mut sup, now);
            sup.on_exit(4_000_000, exit, now);
            assert_eq!(sup.services[0].state, State::Stopped);
        }
        sup.services[0].restart = Restart::Always;
        arm(&mut sup, now);
        sup.on_exit(4_000_000, Exit::Code(0), now);
        assert!(matches!(sup.services[0].state, State::Backoff(_)));
    }

    fn missing(name: &str) -> Service {
        let mut s = Service::new(name, vec![name.into()], Restart::OnFailure);
        s.state = State::Missing;
        s
    }

    #[test]
    fn services_gate_waits_for_the_wm_or_its_deadline_and_the_environment() {
        let now = Instant::now();
        let later = now + Duration::from_secs(2);
        assert!(!services_due(now, later, false, false), "nothing ready yet");
        assert!(services_due(now, later, true, false), "the wm is ready: no blind wait");
        assert!(services_due(later, later, false, false), "deadline reached without a wm");
        assert!(!services_due(later, later, true, true), "environment still being updated");
    }

    #[test]
    fn startup_order_keeps_the_wm_first_and_the_core_order() {
        let tmp = Tmp::new("order");
        tmp.program("nfua-wm");
        let list = build_services(&cfg(json!({})), &[tmp.0.join("bin")]);
        assert_eq!(list[0].name, WM);
        assert_eq!(list[0].argv, vec!["nfua-wm".to_string()]);
        assert_eq!(list[0].state, State::Waiting);
        let names: Vec<&str> = list[1..].iter().map(|s| s.name.as_str()).collect();
        let core: Vec<&str> = CORE.iter().map(|(n, _)| *n).collect();
        assert_eq!(names, core);
        assert!(list[1..].iter().all(|s| s.state == State::Missing));
    }

    #[test]
    fn wm_readiness_releases_the_services_at_once() {
        let mut sup = Supervisor::new(&cfg(json!({"wm_wait_ms": 2000, "autostart_delay_ms": 500})));
        sup.services = vec![missing(WM), missing("nfua-taskbar")];
        let now = Instant::now();
        sup.phase = Phase::WaitWm(now + Duration::from_secs(2));
        // Short poll steps while waiting, never the whole blind wait.
        assert_eq!(sup.next_deadline(now), Some(now + WM_POLL_STEP));
        sup.tick(now, false);
        assert!(sup.waiting_for_wm());
        sup.tick(now + Duration::from_millis(5), true);
        assert_eq!(sup.phase, Phase::WaitAutostart(now + Duration::from_millis(505)));
    }

    #[test]
    fn pending_environment_holds_the_services_until_it_is_done() {
        let mut sup = Supervisor::new(&cfg(json!({"autostart_delay_ms": 0})));
        sup.services = vec![missing(WM), missing("nfua-desktop")];
        let now = Instant::now();
        sup.phase = Phase::WaitWm(now);
        sup.set_env_pending(true);
        sup.tick(now + Duration::from_secs(1), true);
        assert!(sup.waiting_for_wm(), "the wm is up, but the environment is not");
        sup.set_env_pending(false);
        let t = now + Duration::from_secs(1);
        sup.tick(t, true);
        assert_eq!(sup.phase, Phase::WaitAutostart(t));
        sup.tick(t, false);
        assert_eq!(sup.phase, Phase::Up, "zero autostart delay: straight on");
    }

    #[test]
    fn wm_wait_deadline_in_the_past_never_spins() {
        let mut sup = Supervisor::new(&cfg(json!({})));
        let now = Instant::now();
        sup.phase = Phase::WaitWm(now - Duration::from_secs(1));
        assert_eq!(sup.next_deadline(now), Some(now));
    }
}
