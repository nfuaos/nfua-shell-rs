//! Sound playback (exact Child PID tracking + instant kill) and D-Bus
//! `org.freedesktop.Notifications` integration (Notify with exact actions,
//! CloseNotification, and `gdbus monitor` listener for ActionInvoked / NotificationClosed).

use crate::durations;
use crate::engine::{self, DueEvent, Engine, FocusPhase, FocusRunState, Settings, APP, DISPLAY_NAME};
use nfua_common_rs::i18n;
use nfua_common_rs::paths::{self, XdgKind};
use std::collections::{HashMap, VecDeque};
use std::env;
use std::io::{BufRead, BufReader};
use std::os::fd::RawFd;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const REPEAT_GAP: Duration = Duration::from_millis(1200);
const HARNESS_VARS: [&str; 4] = [
    "NFUA_HIDDEN_DISPLAY",
    "NFUA_COMMON_RESTART_TEST",
    "NFUA_CLOCK_TEST",
    "NFUA_HARNESS",
];

pub fn in_harness() -> bool {
    HARNESS_VARS
        .iter()
        .any(|k| env::var_os(k).is_some_and(|v| !v.is_empty()))
}

pub fn which_in_path(name: &str) -> Option<PathBuf> {
    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            let cand = dir.join(name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    // Fallback for .desktop launches where ~/.local/bin is not in $PATH.
    for dir in [
        paths::home_dir().join(".local").join("bin"),
        PathBuf::from("/usr/local/bin"),
        PathBuf::from("/usr/bin"),
    ] {
        let cand = dir.join(name);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

pub fn find_sound_file(name: &str) -> Option<PathBuf> {
    if name.is_empty() || name.eq_ignore_ascii_case("off") {
        return None;
    }
    let p = Path::new(name);
    if p.is_absolute() && p.is_file() {
        return Some(p.to_path_buf());
    }
    if let Some(rest) = name.strip_prefix("~/") {
        let cand = paths::home_dir().join(rest);
        if cand.is_file() {
            return Some(cand);
        }
    }
    let mut dirs = vec![paths::xdg_base(XdgKind::Data)];
    let data_dirs =
        env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
    for d in data_dirs.split(':') {
        if !d.is_empty() {
            dirs.push(PathBuf::from(d));
        }
    }
    for base in dirs {
        for sub in ["stereo", ""] {
            for ext in [".oga", ".ogg", ".wav"] {
                let cand = if sub.is_empty() {
                    base.join("sounds/freedesktop").join(format!("{name}{ext}"))
                } else {
                    base.join("sounds/freedesktop")
                        .join(sub)
                        .join(format!("{name}{ext}"))
                };
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
    }
    None
}

fn split_simple_cmd(raw: &str) -> Vec<String> {
    raw.split_whitespace().map(str::to_string).collect()
}

pub fn player_argv(sound_path: &Path) -> Option<Vec<String>> {
    if in_harness() {
        if let Ok(custom) = env::var("NFUA_CLOCK_PLAYER") {
            let mut parts = split_simple_cmd(&custom);
            if !parts.is_empty() {
                parts.push(sound_path.to_string_lossy().into_owned());
                return Some(parts);
            }
        }
    }
    for prog in ["pw-play", "paplay", "aplay"] {
        if let Some(p) = which_in_path(prog) {
            return Some(vec![
                p.to_string_lossy().into_owned(),
                sound_path.to_string_lossy().into_owned(),
            ]);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// SoundPlayer — exact Child PID tracking + instant kill & reap on stop / Drop
// ---------------------------------------------------------------------------

struct SoundInner {
    child: Option<Child>,
    sound_path: Option<PathBuf>,
    remaining_repeats: i64,
    next_play_at: Option<Instant>,
}

pub struct SoundPlayer {
    inner: Arc<Mutex<SoundInner>>,
}

impl Default for SoundPlayer {
    fn default() -> Self {
        Self::new()
    }
}

impl SoundPlayer {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(SoundInner {
                child: None,
                sound_path: None,
                remaining_repeats: 0,
                next_play_at: None,
            })),
        }
    }

    pub fn start(&self, settings: &Settings) {
        let path = find_sound_file(&settings.sound).or_else(|| {
            // In test harness with NFUA_CLOCK_PLAYER, allow an explicit sound name even if file is virtual
            if in_harness()
                && env::var_os("NFUA_CLOCK_PLAYER").is_some_and(|v| !v.is_empty())
                && !settings.sound.is_empty()
                && !settings.sound.eq_ignore_ascii_case("off")
            {
                Some(PathBuf::from(&settings.sound))
            } else {
                None
            }
        });
        let Some(path) = path else { return };
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.sound_path = Some(path);
        g.remaining_repeats = settings.sound_repeat.clamp(1, 20);
        g.next_play_at = None;
        let still_alive = match g.child.as_mut() {
            Some(c) => matches!(c.try_wait(), Ok(None)),
            None => false,
        };
        if !still_alive {
            g.child = None;
            Self::spawn_once_locked(&mut g);
        }
    }

    fn spawn_once_locked(g: &mut SoundInner) {
        if g.remaining_repeats <= 0 {
            return;
        }
        let Some(ref path) = g.sound_path else {
            g.remaining_repeats = 0;
            return;
        };
        let Some(argv) = player_argv(path) else {
            g.remaining_repeats = 0;
            return;
        };
        g.remaining_repeats -= 1;
        g.next_play_at = None;
        match Command::new(&argv[0])
            .args(&argv[1..])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => {
                g.child = Some(child);
            }
            Err(_) => {
                g.remaining_repeats = 0;
            }
        }
    }

    /// Non-blocking poll: reap finished child and trigger next repeat after gap.
    pub fn poll(&self) -> bool {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref mut c) = g.child {
            match c.try_wait() {
                Ok(None) => return true,
                Ok(Some(_)) | Err(_) => {
                    g.child = None;
                    if g.remaining_repeats > 0 {
                        g.next_play_at = Some(Instant::now() + REPEAT_GAP);
                    }
                }
            }
        }
        if let Some(at) = g.next_play_at {
            if Instant::now() >= at {
                g.next_play_at = None;
                Self::spawn_once_locked(&mut g);
            }
        }
        g.child.is_some() || g.remaining_repeats > 0 || g.next_play_at.is_some()
    }

    /// Immediately kill & reap the spawned audio player child PID (<5 ms).
    pub fn stop_now(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.remaining_repeats = 0;
        g.next_play_at = None;
        if let Some(mut c) = g.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    pub fn is_playing(&self) -> bool {
        self.poll()
    }

    #[cfg(test)]
    pub fn active_pid(&self) -> Option<u32> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref mut c) = g.child {
            if matches!(c.try_wait(), Ok(None)) {
                return Some(c.id());
            }
            g.child = None;
        }
        None
    }
}

impl Drop for SoundPlayer {
    fn drop(&mut self) {
        self.stop_now();
    }
}

// ---------------------------------------------------------------------------
// D-Bus Notifications (exact 1:1 with outputs.py + service.py)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum NoteKey {
    Timer(String),
    Alarm(String),
    Focus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DbusSignal {
    ActionInvoked { id: u32, action: String },
    NotificationClosed { id: u32, reason: u32 },
}

/// Build the exact `gdbus call` argv for `org.freedesktop.Notifications.Notify`,
/// 1:1 matching Python `nfua_clock/outputs.py::notify_argv`.
pub fn build_notify_argv(
    summary: &str,
    body: &str,
    actions: &[(&str, String)],
    urgency: u8,
    replaces: u32,
    icon: &str,
) -> Vec<String> {
    let mut flat_actions: Vec<String> = Vec::with_capacity(actions.len() * 2);
    for (k, label) in actions {
        flat_actions.push((*k).to_string());
        flat_actions.push(label.clone());
    }
    let actions_gv = serde_json::to_string(&flat_actions).unwrap_or_else(|_| "[]".into());
    let app_gv = serde_json::to_string(APP).unwrap_or_else(|_| "\"nfua-clock\"".into());
    let hints = format!(
        "{{\"urgency\": <byte {urgency}>, \"category\": <\"x-nfua.clock\">, \"desktop-entry\": <{app_gv}>, \"suppress-sound\": <true>, \"resident\": <true>}}"
    );
    vec![
        "gdbus".into(),
        "call".into(),
        "--session".into(),
        "--dest".into(),
        "org.freedesktop.Notifications".into(),
        "--object-path".into(),
        "/org/freedesktop/Notifications".into(),
        "--timeout".into(),
        "4".into(),
        "--method".into(),
        "org.freedesktop.Notifications.Notify".into(),
        i18n::tr(DISPLAY_NAME).to_owned(),
        format!("uint32 {replaces}"),
        icon.into(),
        summary.into(),
        body.into(),
        actions_gv,
        hints,
        "int32 0".into(),
    ]
}

/// Build the exact `(summary, body, actions, urgency, key)` payload for one `DueEvent`.
pub fn build_event_notification(
    ev: &DueEvent,
    settings: &Settings,
) -> (String, String, Vec<(&'static str, String)>, u8, NoteKey) {
    let is_en = i18n::current_locale() == "en";
    let snz_lbl = if is_en {
        format!("Snooze {} min", settings.snooze_minutes)
    } else {
        format!("+{} {}", settings.snooze_minutes, durations::min_unit())
    };
    let stop_lbl = i18n::tr("Stop").to_owned();
    let open_lbl = i18n::tr("Open").to_owned();
    let restart_lbl = i18n::tr("Restart").to_owned();
    match ev {
        DueEvent::Timer {
            id,
            label,
            at,
            missed,
            total,
        } => {
            let disp_lbl: &str = if label == "Alarm (snoozed)" {
                i18n::tr("Alarm (snoozed)")
            } else {
                label.as_str()
            };
            let summary = if is_en {
                format!("{disp_lbl} is done")
            } else {
                format!("{disp_lbl} — {}", i18n::tr("Done"))
            };
            let body = if *missed {
                if is_en {
                    format!(
                        "Ended at {} while Clock was not running.",
                        engine::fmt_time_local(*at, false)
                    )
                } else {
                    format!(
                        "{} {} ({})",
                        i18n::tr("Ended"),
                        engine::fmt_time_local(*at, false),
                        i18n::tr(" (missed)").trim()
                    )
                }
            } else if is_en {
                format!("{} is up.", durations::human(*total))
            } else {
                format!("{} — {}", durations::human_display(*total), i18n::tr("Done"))
            };
            let actions = vec![
                ("stop", stop_lbl),
                ("snooze", snz_lbl),
                ("restart", restart_lbl),
                ("default", open_lbl),
            ];
            (summary, body, actions, 2, NoteKey::Timer(id.clone()))
        }
        DueEvent::Focus {
            phase_name,
            next_name,
            at,
            missed,
            waiting,
        } => {
            let pn = i18n::tr_dyn(phase_name);
            let nn = i18n::tr_dyn(next_name);
            let summary = if is_en {
                format!("{pn} is over")
            } else {
                format!("{pn} — {}", i18n::tr("Ended"))
            };
            let body = if *missed {
                if is_en {
                    format!(
                        "Ended at {} while Clock was not running. Next: {nn}.",
                        engine::fmt_time_local(*at, false)
                    )
                } else {
                    format!(
                        "{} {} ({}). {}: {nn}.",
                        i18n::tr("Ended"),
                        engine::fmt_time_local(*at, false),
                        i18n::tr(" (missed)").trim(),
                        i18n::tr("Next")
                    )
                }
            } else if is_en {
                format!("Next: {nn}.")
            } else {
                format!("{}: {nn}.", i18n::tr("Next"))
            };
            let mut actions = vec![("stop", stop_lbl)];
            if *waiting {
                let start_act = if is_en {
                    format!("Start {}", nn.to_ascii_lowercase())
                } else {
                    format!("{} — {nn}", i18n::tr("Start"))
                };
                actions.push(("start", start_act));
            }
            actions.push(("default", open_lbl));
            (summary, body, actions, 1, NoteKey::Focus)
        }
        DueEvent::Alarm {
            id,
            label,
            at,
            missed,
        } => {
            let t = engine::fmt_time_local(*at, false);
            let disp_lbl = if label == "Alarm" {
                i18n::tr("Alarm").to_owned()
            } else {
                label.clone()
            };
            let body = if is_en {
                if *missed {
                    format!("Alarm at {t} (missed while Clock was not running).")
                } else {
                    format!("Alarm at {t}.")
                }
            } else {
                format!(
                    "{} {t}{}",
                    i18n::tr("Alarm"),
                    if *missed {
                        i18n::tr(" (missed)")
                    } else {
                        ""
                    }
                )
            };
            let actions = vec![
                ("stop", stop_lbl),
                ("snooze", snz_lbl),
                ("default", open_lbl),
            ];
            (disp_lbl, body, actions, 2, NoteKey::Alarm(id.clone()))
        }
    }
}

/// Parse `(uint32 42,)` from `gdbus call ... Notify` stdout.
pub fn parse_notify_id(stdout: &str) -> u32 {
    if let Some(pos) = stdout.find("uint32 ") {
        let rest = &stdout[pos + 7..];
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(v) = digits.parse::<u32>() {
            return v;
        }
    }
    // Fallback: first unsigned integer inside parentheses
    let digits: String = stdout
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse::<u32>().unwrap_or(0)
}

fn parse_u32_token(tok: &str) -> Option<u32> {
    let t = tok.trim().trim_start_matches("uint32 ").trim();
    t.parse::<u32>().ok()
}

fn parse_str_token(tok: &str) -> Option<String> {
    let t = tok.trim();
    if t.len() >= 2
        && ((t.starts_with('\'') && t.ends_with('\''))
            || (t.starts_with('"') && t.ends_with('"')))
    {
        return Some(t[1..t.len() - 1].to_string());
    }
    None
}

/// Parse one stdout line from `gdbus monitor --session --dest org.freedesktop.Notifications
/// --object-path /org/freedesktop/Notifications`.
pub fn parse_monitor_line(line: &str) -> Option<DbusSignal> {
    if let Some(pos) = line.find("ActionInvoked") {
        let rest = &line[pos + "ActionInvoked".len()..];
        let open = rest.find('(')?;
        let close = rest.rfind(')')?;
        let inside = &rest[open + 1..close];
        let (a, b) = inside.split_once(',')?;
        let id = parse_u32_token(a)?;
        let action = parse_str_token(b)?;
        return Some(DbusSignal::ActionInvoked { id, action });
    }
    if let Some(pos) = line.find("NotificationClosed") {
        let rest = &line[pos + "NotificationClosed".len()..];
        let open = rest.find('(')?;
        let close = rest.rfind(')')?;
        let inside = &rest[open + 1..close];
        let (a, b) = inside.split_once(',')?;
        let id = parse_u32_token(a)?;
        let reason = parse_u32_token(b)?;
        return Some(DbusSignal::NotificationClosed { id, reason });
    }
    None
}

pub fn send_close_notification(nid: u32) {
    if nid == 0 || which_in_path("gdbus").is_none() {
        return;
    }
    // Spawn detached worker thread to avoid stalling UI while cleanly reaping child
    thread::spawn(move || {
        let _ = Command::new("gdbus")
            .args([
                "call",
                "--session",
                "--dest",
                "org.freedesktop.Notifications",
                "--object-path",
                "/org/freedesktop/Notifications",
                "--timeout",
                "3",
                "--method",
                "org.freedesktop.Notifications.CloseNotification",
                &format!("uint32 {nid}"),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    });
}

// ---------------------------------------------------------------------------
// AlertManager — SoundPlayer + Notification ID registry + gdbus monitor
// ---------------------------------------------------------------------------

struct WakePipe {
    rx: RawFd,
    tx: RawFd,
}

impl WakePipe {
    fn new() -> Option<Self> {
        let mut fds = [0 as libc::c_int; 2];
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return None;
        }
        unsafe {
            for fd in fds {
                let flags = libc::fcntl(fd, libc::F_GETFL);
                libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
                let fd_flags = libc::fcntl(fd, libc::F_GETFD);
                libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC);
            }
        }
        Some(Self {
            rx: fds[0],
            tx: fds[1],
        })
    }

    fn signal(&self) {
        let b = [1u8];
        unsafe {
            let _ = libc::write(self.tx, b.as_ptr() as *const libc::c_void, 1);
        }
    }

    fn drain(&self) {
        let mut buf = [0u8; 64];
        loop {
            let n = unsafe { libc::read(self.rx, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
            if n <= 0 {
                break;
            }
        }
    }
}

impl Drop for WakePipe {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.rx);
            libc::close(self.tx);
        }
    }
}

struct NoteRegistry {
    notes: HashMap<u32, NoteKey>,
    note_of: HashMap<NoteKey, u32>,
}

pub struct AlertManager {
    pub sound: SoundPlayer,
    registry: Arc<Mutex<NoteRegistry>>,
    signals: Arc<Mutex<VecDeque<DbusSignal>>>,
    wake: Option<Arc<WakePipe>>,
    monitor_child: Arc<Mutex<Option<Child>>>,
    _monitor_thread: Option<JoinHandle<()>>,
}

impl AlertManager {
    pub fn new(start_monitor: bool) -> Self {
        let sound = SoundPlayer::new();
        let registry = Arc::new(Mutex::new(NoteRegistry {
            notes: HashMap::new(),
            note_of: HashMap::new(),
        }));
        let signals = Arc::new(Mutex::new(VecDeque::new()));
        let wake = WakePipe::new().map(Arc::new);
        let monitor_child: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));
        let mut monitor_thread = None;

        if start_monitor && which_in_path("gdbus").is_some() {
            let child_res = Command::new("gdbus")
                .args([
                    "monitor",
                    "--session",
                    "--dest",
                    "org.freedesktop.Notifications",
                    "--object-path",
                    "/org/freedesktop/Notifications",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn();
            if let Ok(mut child) = child_res {
                let stdout = child.stdout.take();
                *monitor_child.lock().unwrap_or_else(|e| e.into_inner()) = Some(child);
                if let Some(out) = stdout {
                    let sigs_cl = Arc::clone(&signals);
                    let wake_cl = wake.clone();
                    let reg_cl = Arc::clone(&registry);
                    let sound_inner_cl = Arc::clone(&sound.inner);
                    monitor_thread = Some(thread::spawn(move || {
                        let reader = BufReader::new(out);
                        for line in reader.lines().map_while(Result::ok) {
                            if let Some(sig) = parse_monitor_line(&line) {
                                // Instant audio cutoff right on the monitor thread (<1 ms!)
                                // if this notification belongs to Clock.
                                let nid = match &sig {
                                    DbusSignal::ActionInvoked { id, .. } => *id,
                                    DbusSignal::NotificationClosed { id, .. } => *id,
                                };
                                let is_ours = reg_cl
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .notes
                                    .contains_key(&nid);
                                if is_ours {
                                    let mut sg =
                                        sound_inner_cl.lock().unwrap_or_else(|e| e.into_inner());
                                    sg.remaining_repeats = 0;
                                    sg.next_play_at = None;
                                    if let Some(mut c) = sg.child.take() {
                                        let _ = c.kill();
                                        let _ = c.wait();
                                    }
                                }
                                sigs_cl.lock().unwrap_or_else(|e| e.into_inner()).push_back(sig);
                                if let Some(ref w) = wake_cl {
                                    w.signal();
                                }
                            }
                        }
                    }));
                }
            }
        }

        Self {
            sound,
            registry,
            signals,
            wake,
            monitor_child,
            _monitor_thread: monitor_thread,
        }
    }

    pub fn wake_fd(&self) -> RawFd {
        self.wake.as_ref().map(|w| w.rx).unwrap_or(-1)
    }

    /// Write end of the wake pipe (for the signal handler), or `-1`.
    pub fn wake_tx_fd(&self) -> RawFd {
        self.wake.as_ref().map(|w| w.tx).unwrap_or(-1)
    }

    pub fn drain_wake(&self) {
        if let Some(ref w) = self.wake {
            w.drain();
        }
    }

    pub fn drain_signals(&self) -> Vec<DbusSignal> {
        let mut q = self.signals.lock().unwrap_or_else(|e| e.into_inner());
        q.drain(..).collect()
    }

    pub fn lookup_note(&self, nid: u32) -> Option<NoteKey> {
        self.registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .notes
            .get(&nid)
            .cloned()
    }

    pub fn forget_note(&self, nid: u32) -> Option<NoteKey> {
        let mut reg = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        let key = reg.notes.remove(&nid)?;
        if reg.note_of.get(&key) == Some(&nid) {
            reg.note_of.remove(&key);
        }
        Some(key)
    }

    pub fn has_active_notes(&self) -> bool {
        !self
            .registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .note_of
            .is_empty()
    }

    #[cfg(test)]
    pub fn register_note(&self, nid: u32, key: NoteKey) {
        let mut reg = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        reg.note_of.insert(key.clone(), nid);
        reg.notes.insert(nid, key);
    }

    pub fn alert_events(&self, events: &[DueEvent], settings: &Settings, gated: bool) {
        if gated || events.is_empty() {
            return;
        }
        for ev in events {
            let should_ring = match ev {
                DueEvent::Timer { missed, .. } => !*missed,
                DueEvent::Focus { missed, .. } => !*missed,
                DueEvent::Alarm { .. } => true,
            };
            if should_ring {
                self.sound.start(settings);
            }
            if settings.notify && which_in_path("gdbus").is_some() {
                let (summary, body, actions, urgency, key) = build_event_notification(ev, settings);
                let replaces = self
                    .registry
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .note_of
                    .get(&key)
                    .copied()
                    .unwrap_or(0);
                let argv = build_notify_argv(&summary, &body, &actions, urgency, replaces, "");
                let reg_cl = Arc::clone(&self.registry);
                let wake_cl = self.wake.clone();
                thread::spawn(move || {
                    if let Ok(out) = Command::new(&argv[0])
                        .args(&argv[1..])
                        .stdin(Stdio::null())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::null())
                        .output()
                    {
                        if out.status.success() {
                            let stdout = String::from_utf8_lossy(&out.stdout);
                            let nid = parse_notify_id(&stdout);
                            if nid > 0 {
                                let mut reg = reg_cl.lock().unwrap_or_else(|e| e.into_inner());
                                if let Some(old_id) = reg.note_of.insert(key.clone(), nid) {
                                    if old_id != nid {
                                        reg.notes.remove(&old_id);
                                    }
                                }
                                reg.notes.insert(nid, key);
                                if let Some(ref w) = wake_cl {
                                    w.signal();
                                }
                            }
                        }
                    }
                });
            }
        }
    }

    /// Stop sound immediately AND close tracked notification(s) for `key` (or all if `None`).
    pub fn silence(&self, key: Option<&NoteKey>) {
        self.sound.stop_now();
        let to_close: Vec<u32> = {
            let mut reg = self.registry.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(k) = key {
                if let Some(nid) = reg.note_of.remove(k) {
                    reg.notes.remove(&nid);
                    vec![nid]
                } else {
                    Vec::new()
                }
            } else {
                let ids: Vec<u32> = reg.note_of.values().copied().collect();
                reg.note_of.clear();
                reg.notes.clear();
                ids
            }
        };
        for nid in to_close {
            send_close_notification(nid);
        }
    }
}

impl Drop for AlertManager {
    fn drop(&mut self) {
        self.sound.stop_now();
        if let Some(mut child) = self
            .monitor_child
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

// ---------------------------------------------------------------------------
// FocusHold — Do not disturb while focusing (1:1 with service.py + outputs.py)
// ---------------------------------------------------------------------------

/// Build the exact `nfua-actioncenter --set focus_assist=...` argv matching `outputs.py::dnd_argv`.
pub fn build_dnd_argv(cmd: &str, minutes: Option<u32>) -> Vec<String> {
    let val = match minutes {
        None => "focus_assist=off".to_string(),
        Some(m) => format!("focus_assist=+{}", m.max(1)),
    };
    vec![cmd.to_string(), "--set".into(), val]
}

/// Resolve `nfua-actioncenter` on PATH and build its focus_assist command.
pub fn dnd_argv(minutes: Option<u32>) -> Option<Vec<String>> {
    let cmd = which_in_path("nfua-actioncenter")?;
    Some(build_dnd_argv(&cmd.to_string_lossy(), minutes))
}

fn dnd_blocked_by_env() -> bool {
    if env::var_os("NFUA_CLOCK_READONLY").is_some_and(|v| !v.is_empty()) {
        return true;
    }
    if in_harness() || paths::in_test() || paths::in_automation() {
        return true;
    }
    nfua_common_rs::agent_gate::current_env_is_agent()
}

fn default_dnd_runner(argv: &[String]) -> bool {
    if argv.is_empty() || dnd_blocked_by_env() {
        return false;
    }
    // Spawn asynchronously on a detached thread with child reap? No, `--set` is < 5 ms,
    // wait with a bounded timeout via spawn + poll so it never blocks UI long.
    let Ok(mut child) = Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(st)) => return st.success(),
            Ok(None) => thread::sleep(Duration::from_millis(10)),
            Err(_) => return false,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    false
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusHoldMode {
    Set,
}

impl FocusHoldMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Set => "set",
        }
    }
}

type DndRunner = Box<dyn FnMut(&[String]) -> bool + Send>;

/// Manages Notification Center Do Not Disturb (`focus_assist`) while a Focus work round is running.
/// Automatically releases the hold on pause, stop, skip, break transition, toggle-off, or Drop.
pub struct FocusHold {
    how: Option<FocusHoldMode>,
    cmd_override: Option<String>,
    runner: DndRunner,
}

impl Default for FocusHold {
    fn default() -> Self {
        Self::new()
    }
}

impl FocusHold {
    pub fn new() -> Self {
        Self {
            how: None,
            cmd_override: None,
            runner: Box::new(default_dnd_runner),
        }
    }

    #[cfg(test)]
    pub fn with_mock<F>(cmd: &str, runner: F) -> Self
    where
        F: FnMut(&[String]) -> bool + Send + 'static,
    {
        Self {
            how: None,
            cmd_override: Some(cmd.to_string()),
            runner: Box::new(runner),
        }
    }

    pub fn is_on(&self) -> bool {
        self.how.is_some()
    }

    pub fn how_str(&self) -> Option<&'static str> {
        self.how.map(FocusHoldMode::as_str)
    }

    fn resolve_argv(&self, minutes: Option<u32>) -> Option<Vec<String>> {
        if let Some(ref cmd) = self.cmd_override {
            Some(build_dnd_argv(cmd, minutes))
        } else {
            dnd_argv(minutes)
        }
    }

    /// Turn Focus Assist on for `minutes` (idempotent when already held).
    pub fn hold(&mut self, minutes: u32) -> Option<FocusHoldMode> {
        if let Some(m) = self.how {
            return Some(m);
        }
        let argv = self.resolve_argv(Some(minutes.max(1)))?;
        if (self.runner)(&argv) {
            self.how = Some(FocusHoldMode::Set);
            return self.how;
        }
        None
    }

    /// Turn Focus Assist back off if currently held.
    pub fn release(&mut self) -> Option<FocusHoldMode> {
        let prev = self.how.take()?;
        if let Some(argv) = self.resolve_argv(None) {
            let _ = (self.runner)(&argv);
        }
        Some(prev)
    }

    /// Synchronize DND state with the current Focus engine & settings (1:1 with `Holder.sync_dnd`).
    pub fn sync(&mut self, eng: &Engine, settings: &Settings, now: f64, gated: bool) {
        let want = settings.focus_dnd
            && eng.focus.phase == FocusPhase::Focus
            && eng.focus.state == FocusRunState::Running
            && !gated;
        if want && !self.is_on() {
            let rem_secs = (eng.focus.ends_at.unwrap_or(now + 60.0) - now).max(60.0);
            let mins = (rem_secs / 60.0).ceil().max(1.0) as u32;
            self.hold(mins);
        } else if !want && self.is_on() {
            self.release();
        }
    }
}

impl Drop for FocusHold {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_notify_payload_timer_alarm_focus_actions() {
        let _guard = crate::tests::test_locale_guard("en");
        let settings = Settings::default();
        let t0 = 1_800_000_000.0;

        // Timer done
        let ev_t = DueEvent::Timer {
            id: "t1".into(),
            label: "1 min timer".into(),
            at: t0,
            missed: false,
            total: 60.0,
        };
        let (sum, body, acts, urg, key) = build_event_notification(&ev_t, &settings);
        assert_eq!(sum, "1 min timer is done");
        assert_eq!(body, "1 min is up.");
        assert_eq!(urg, 2);
        assert_eq!(key, NoteKey::Timer("t1".into()));
        let argv = build_notify_argv(&sum, &body, &acts, urg, 0, "");
        let acts_arg = &argv[argv.len() - 3];
        let parsed: Vec<String> = serde_json::from_str(acts_arg).unwrap();
        assert_eq!(
            parsed,
            vec![
                "stop",
                "Stop",
                "snooze",
                "Snooze 5 min",
                "restart",
                "Restart",
                "default",
                "Open"
            ]
        );
        let hints = &argv[argv.len() - 2];
        assert!(hints.contains("\"desktop-entry\": <\"nfua-clock\">"));
        assert!(hints.contains("\"resident\": <true>"));
        assert!(hints.contains("\"suppress-sound\": <true>"));
        assert!(hints.contains("\"urgency\": <byte 2>"));

        // Alarm ringing
        let ev_a = DueEvent::Alarm {
            id: "a1".into(),
            label: "Wake up".into(),
            at: t0,
            missed: false,
        };
        let (sum_a, _body_a, acts_a, urg_a, key_a) = build_event_notification(&ev_a, &settings);
        assert_eq!(sum_a, "Wake up");
        assert_eq!(urg_a, 2);
        assert_eq!(key_a, NoteKey::Alarm("a1".into()));
        let argv_a = build_notify_argv(&sum_a, "Alarm at 07:00.", &acts_a, urg_a, 0, "");
        let parsed_a: Vec<String> = serde_json::from_str(&argv_a[argv_a.len() - 3]).unwrap();
        assert_eq!(
            parsed_a,
            vec!["stop", "Stop", "snooze", "Snooze 5 min", "default", "Open"]
        );

        // Focus round done (waiting)
        let ev_f = DueEvent::Focus {
            phase_name: "Focus".into(),
            next_name: "Short break".into(),
            at: t0,
            missed: false,
            waiting: true,
        };
        let (sum_f, body_f, acts_f, urg_f, key_f) = build_event_notification(&ev_f, &settings);
        assert_eq!(sum_f, "Focus is over");
        assert_eq!(body_f, "Next: Short break.");
        assert_eq!(urg_f, 1);
        assert_eq!(key_f, NoteKey::Focus);
        let argv_f = build_notify_argv(&sum_f, &body_f, &acts_f, urg_f, 0, "");
        let parsed_f: Vec<String> = serde_json::from_str(&argv_f[argv_f.len() - 3]).unwrap();
        assert_eq!(
            parsed_f,
            vec![
                "stop",
                "Stop",
                "start",
                "Start short break",
                "default",
                "Open"
            ]
        );
    }

    #[test]
    fn test_parse_notify_id_and_monitor_signals() {
        assert_eq!(parse_notify_id("(uint32 42,)\n"), 42);
        assert_eq!(parse_notify_id("(uint32 7,)"), 7);
        assert_eq!(parse_notify_id(""), 0);

        let l1 = "/org/freedesktop/Notifications: org.freedesktop.Notifications.ActionInvoked (uint32 42, 'stop')";
        assert_eq!(
            parse_monitor_line(l1),
            Some(DbusSignal::ActionInvoked {
                id: 42,
                action: "stop".into()
            })
        );
        let l2 = "/org/freedesktop/Notifications: org.freedesktop.Notifications.ActionInvoked (uint32 9, \"snooze\")";
        assert_eq!(
            parse_monitor_line(l2),
            Some(DbusSignal::ActionInvoked {
                id: 9,
                action: "snooze".into()
            })
        );
        let l3 = "/org/freedesktop/Notifications: org.freedesktop.Notifications.NotificationClosed (uint32 42, uint32 2)";
        assert_eq!(
            parse_monitor_line(l3),
            Some(DbusSignal::NotificationClosed { id: 42, reason: 2 })
        );
    }

    #[test]
    fn test_sound_player_immediate_kill_and_reap() {
        // Use `/bin/sleep 30` via harness override to prove exact PID kill in < 100 ms!
        env::set_var("NFUA_CLOCK_TEST", "1");
        env::set_var("NFUA_CLOCK_PLAYER", "/bin/sh -c sleep\\ 30\\ #");
        // Simpler: use `sleep` with a numeric sound name "30"
        env::set_var("NFUA_CLOCK_PLAYER", "sleep");
        let settings = Settings {
            sound: "30".into(),
            sound_repeat: 3,
            ..Default::default()
        };

        let player = SoundPlayer::new();
        player.start(&settings);
        let pid = player.active_pid().expect("sound child should be running");
        assert!(player.is_playing());
        assert!(Path::new(&format!("/proc/{pid}")).exists());

        let t0 = Instant::now();
        player.stop_now();
        let elapsed = t0.elapsed();
        assert!(!player.is_playing(), "sound_playing must be false immediately");
        assert!(player.active_pid().is_none());
        assert!(
            elapsed < Duration::from_millis(100),
            "sound kill took too long: {elapsed:?}"
        );
        assert!(
            !Path::new(&format!("/proc/{pid}")).exists(),
            "sound child PID {pid} must be killed and reaped!"
        );
        env::remove_var("NFUA_CLOCK_PLAYER");
        env::remove_var("NFUA_CLOCK_TEST");
    }

    #[test]
    fn test_focus_hold_commands_and_lifecycle() {
        assert_eq!(
            build_dnd_argv("nfua-actioncenter", Some(25)),
            vec!["nfua-actioncenter", "--set", "focus_assist=+25"]
        );
        assert_eq!(
            build_dnd_argv("nfua-actioncenter", Some(0)),
            vec!["nfua-actioncenter", "--set", "focus_assist=+1"]
        );
        assert_eq!(
            build_dnd_argv("nfua-actioncenter", None),
            vec!["nfua-actioncenter", "--set", "focus_assist=off"]
        );

        let log: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
        let log_cl = Arc::clone(&log);

        let settings = Settings {
            focus_minutes: 25,
            short_break_minutes: 5,
            focus_dnd: true,
            ..Default::default()
        };

        let mut eng = Engine::default();
        let mut now = 1_800_000_000.0;

        {
            let mut dnd = FocusHold::with_mock("nfua-actioncenter", move |argv| {
                log_cl.lock().unwrap().push(argv.to_vec());
                true
            });

            // Idle -> no command
            dnd.sync(&eng, &settings, now, false);
            assert!(!dnd.is_on());
            assert!(log.lock().unwrap().is_empty());

            // Gated while running -> no command
            let _ = eng.focus_start(now, &settings);
            dnd.sync(&eng, &settings, now, true);
            assert!(!dnd.is_on());
            assert!(log.lock().unwrap().is_empty());

            // Start ungated -> enables DND for +25m
            dnd.sync(&eng, &settings, now, false);
            assert!(dnd.is_on());
            assert_eq!(dnd.how_str(), Some("set"));
            assert_eq!(log.lock().unwrap().len(), 1);
            assert_eq!(
                log.lock().unwrap()[0],
                vec!["nfua-actioncenter", "--set", "focus_assist=+25"]
            );

            // Idempotent repeat sync while running
            dnd.sync(&eng, &settings, now + 10.0, false);
            assert_eq!(log.lock().unwrap().len(), 1);

            // Pause -> releases DND (focus_assist=off)
            now += 300.0; // 5 min elapsed, 20 min left
            let _ = eng.focus_pause(now, &settings);
            dnd.sync(&eng, &settings, now, false);
            assert!(!dnd.is_on());
            assert_eq!(log.lock().unwrap().len(), 2);
            assert_eq!(
                log.lock().unwrap()[1],
                vec!["nfua-actioncenter", "--set", "focus_assist=off"]
            );

            // Resume -> re-enables DND for remaining +20m
            now += 60.0;
            let _ = eng.focus_resume(now, &settings);
            dnd.sync(&eng, &settings, now, false);
            assert!(dnd.is_on());
            assert_eq!(log.lock().unwrap().len(), 3);
            assert_eq!(
                log.lock().unwrap()[2],
                vec!["nfua-actioncenter", "--set", "focus_assist=+20"]
            );

            // Skip to short break -> releases DND
            let _ = eng.focus_skip(now, &settings);
            dnd.sync(&eng, &settings, now, false);
            assert!(!dnd.is_on());
            assert_eq!(log.lock().unwrap().len(), 4);
            assert_eq!(
                log.lock().unwrap()[3],
                vec!["nfua-actioncenter", "--set", "focus_assist=off"]
            );

            // Stop from break -> already off, no duplicate command
            eng.focus_stop();
            dnd.sync(&eng, &settings, now, false);
            assert_eq!(log.lock().unwrap().len(), 4);

            // Restart focus, then drop FocusHold -> Drop must cleanly release!
            let _ = eng.focus_start(now, &settings);
            dnd.sync(&eng, &settings, now, false);
            assert!(dnd.is_on());
            assert_eq!(log.lock().unwrap().len(), 5);
        }

        // After drop, 6th call is focus_assist=off
        let entries = log.lock().unwrap();
        assert_eq!(entries.len(), 6);
        assert_eq!(
            entries[5],
            vec!["nfua-actioncenter", "--set", "focus_assist=off"]
        );
    }
}
