//! Memory page tools: "Free RAM" (the root helper's `Memory1.ReclaimMemory`), its button state and the
//! app's own EN + Ukrainian strings (the Memory page, and the dialogs whose text is built here
//! rather than taken from the shared catalog).
//!
//! Everything here is testable without X or a real system bus: the helper call takes any
//! connection, and the worker wakes the main loop through an eventfd.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::mpsc;

use nfua_common_rs::i18n;

// ---------------------------------------------------------------------------------------------
// Strings (this app's own EN + Ukrainian table)
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Str {
    FreeRam,
    Freeing,
    FreeRamTip,
    TrimApps,
    TrimTitle,
    TrimHeading,
    TrimEmpty,
    TrimDone,
    Close,
    Closing,
    CloseBody,
    Skipped,
    SkippedBody,
    CompactSkipped,
    NotAuthorized,
    TooSoon,
    Running,
    NotInstalled,
    Automation,
    FailedPrefix,
    EndHeading,
    EndBody,
    EndTreeHeading,
    EndTreeBody,
    ForceKillHeading,
    ForceKillBody,
    EndGroupBody,
    CannotOpen,
    PkexecFailed,
    AdminBlockedBody,
    VerbStart,
    VerbStop,
    VerbRestart,
    ServiceFailed,
    ServiceBlocked,
    ServiceAuthFailed,
    ServiceCallFailed,
    SessionBusFailed,
    SystemBusFailed,
    SignOutBlocked,
    SignOutBlockedBody,
    UsageSince,
    AffinityPrompt,
    ScopeUser,
    ScopeSystem,
    ServiceHost,
}

/// `(key, English, Ukrainian)`.
const STRINGS: &[(Str, &str, &str)] = &[
    (Str::FreeRam, "Free RAM", "Звільнити RAM"),
    (Str::Freeing, "Freeing…", "Звільнення…"),
    (
        Str::FreeRamTip,
        "Drops clean file caches and compacts memory. It does not make the system faster in the long run: the kernel refills the caches as needed, and disk reads may be slower for a short while.",
        "Очищує чисті файлові кеші та ущільнює пам'ять. Систему це надовго не пришвидшить: ядро знову заповнить кеші, коли знадобиться, а читання з диска може ненадовго сповільнитися.",
    ),
    (Str::TrimApps, "Trim Idle Apps...", "Закрити неактивні програми…"),
    (Str::TrimTitle, "Trim Idle Apps", "Закрити неактивні програми"),
    (Str::TrimHeading, "Apps using the most memory", "Програми, що займають найбільше пам'яті"),
    (
        Str::TrimEmpty,
        "No apps to close: only system processes are using memory.",
        "Немає програм для закриття: пам'ять займають лише системні процеси.",
    ),
    (Str::TrimDone, "Done", "Готово"),
    (Str::Close, "Close", "Закрити"),
    (Str::Closing, "Closing…", "Закривається…"),
    (
        Str::CloseBody,
        "\"{name}\" will be asked to close, as if you clicked its X button. If it has unsaved work, it may ask you to save it first.",
        "Програму «{name}» буде попрошено закритися, ніби ви натиснули її кнопку X. Якщо є незбережена робота, вона може запропонувати її зберегти.",
    ),
    (Str::Skipped, "Skipped", "Пропущено"),
    (
        Str::SkippedBody,
        "\"{name}\" was not closed: it has changed or became a game since this list was made, or it cannot be asked to close safely.",
        "Програму «{name}» не закрито: після складання списку вона змінилася чи стала грою, або її не можна безпечно попросити закритися.",
    ),
    (
        Str::CompactSkipped,
        "not compacted: a game is running",
        "без ущільнення: працює гра",
    ),
    (Str::NotAuthorized, "Not authorized to free memory", "Немає дозволу звільнити пам'ять"),
    (
        Str::TooSoon,
        "Memory was freed a moment ago; try again in a few seconds",
        "Пам'ять щойно звільнено; спробуйте ще раз за кілька секунд",
    ),
    (
        Str::Running,
        "Memory is already being freed; wait for it to finish",
        "Пам'ять уже звільняється; дочекайтеся завершення",
    ),
    (
        Str::NotInstalled,
        "The memory service is not installed",
        "Службу пам'яті не встановлено",
    ),
    (
        Str::Automation,
        "Blocked in an automation or test session",
        "Заблоковано в автоматизованому чи тестовому сеансі",
    ),
    (Str::FailedPrefix, "Could not free memory", "Не вдалося звільнити пам'ять"),
    // End task / end process tree / force kill confirmations.
    (Str::EndHeading, "Do you want to end \"{name}\"?", "Завершити «{name}»?"),
    (
        Str::EndBody,
        "If an open program is associated with \"{name}\" (PID {pid}), it will close and you will lose any unsaved data.",
        "Якщо з «{name}» (PID {pid}) пов'язана відкрита програма, її буде закрито, а всі незбережені дані буде втрачено.",
    ),
    (Str::EndTreeHeading, "End process tree for \"{name}\"?", "Завершити дерево процесів «{name}»?"),
    (
        Str::EndTreeBody,
        "Ending the process tree of \"{name}\" (PID {pid}) will terminate it and all of its child processes. Unsaved data will be lost.",
        "Завершення дерева процесів «{name}» (PID {pid}) зупинить цей процес і всі його дочірні процеси. Незбережені дані буде втрачено.",
    ),
    (Str::ForceKillHeading, "Force kill \"{name}\" (SIGKILL)?", "Примусово завершити «{name}» (SIGKILL)?"),
    (
        Str::ForceKillBody,
        "Force killing \"{name}\" (PID {pid}) immediately terminates the process without saving data.",
        "Примусове завершення «{name}» (PID {pid}) негайно зупиняє процес без збереження даних.",
    ),
    (
        Str::EndGroupBody,
        "This will end {count} process(es) belonging to \"{name}\". Any unsaved data will be lost.",
        "Буде завершено процеси «{name}» (кількість: {count}). Усі незбережені дані буде втрачено.",
    ),
    // Run new task.
    (Str::CannotOpen, "Cannot find or open \"{name}\": {error}", "Не вдалося знайти або відкрити «{name}»: {error}"),
    (Str::PkexecFailed, "\"{name}\" could not be started via pkexec: {error}", "Не вдалося запустити «{name}» через pkexec: {error}"),
    (
        Str::AdminBlockedBody,
        "Tasks with administrative privileges are not started from an automation session ({marker} is set). Start them from your own desktop session.",
        "Завдання з правами адміністратора не запускаються з автоматизованого сеансу (задано {marker}). Запустіть їх із власного сеансу стільниці.",
    ),
    // Services: the verb goes into the templates below.
    (Str::VerbStart, "start", "запустити"),
    (Str::VerbStop, "stop", "зупинити"),
    (Str::VerbRestart, "restart", "перезапустити"),
    (Str::ServiceFailed, "Could not {verb} {name}", "Не вдалося {verb} {name}"),
    (
        Str::ServiceBlocked,
        "System service changes are blocked in an automation/test session ({marker}). Open Task Manager directly in your desktop session.",
        "Зміни системних служб заблоковано в автоматизованому чи тестовому сеансі ({marker}). Відкрийте Диспетчер завдань безпосередньо у своєму сеансі стільниці.",
    ),
    (
        Str::ServiceAuthFailed,
        "Authentication failed or was cancelled while trying to {verb} {name}.",
        "Автентифікація не вдалася або її скасовано під час спроби {verb} {name}.",
    ),
    (Str::ServiceCallFailed, "Failed to {verb} {name} via systemd1 D-Bus: {error}", "Не вдалося {verb} {name} через systemd1 D-Bus: {error}"),
    (Str::SessionBusFailed, "Session D-Bus connection failed: {error}", "Не вдалося під'єднатися до сеансової шини D-Bus: {error}"),
    (Str::SystemBusFailed, "System D-Bus connection failed: {error}", "Не вдалося під'єднатися до системної шини D-Bus: {error}"),
    // Users page.
    (Str::SignOutBlocked, "Sign out blocked in automation session", "Вихід заблоковано в автоматизованому сеансі"),
    (
        Str::SignOutBlockedBody,
        "Cannot sign out from an automation/test session ({marker}).",
        "Не можна вийти з автоматизованого чи тестового сеансу ({marker}).",
    ),
    // App history, affinity, startup details.
    (
        Str::UsageSince,
        "Resource usage since {date} for the current user account and the system.",
        "Споживання ресурсів від {date} для поточного облікового запису та системи.",
    ),
    (Str::AffinityPrompt, "Which processors are allowed to run \"{name}\"?", "Яким процесорам дозволено виконувати «{name}»?"),
    (Str::ScopeUser, "Current user (~/.config/autostart)", "Поточний користувач (~/.config/autostart)"),
    (Str::ScopeSystem, "System-wide (/etc/xdg/autostart)", "Уся система (/etc/xdg/autostart)"),
    // Processes page: a system service's group.
    (Str::ServiceHost, "Service Host: {name}", "Вузол служби: {name}"),
];

/// `(English, Ukrainian)` templates of the "Analyze wait chain" texts the telemetry builds in
/// English (`{x}` / `{y}` = kernel names, fds, paths that stay as they are). First match wins,
/// so a longer fixed text comes before a template that would also match it.
const WAIT_CHAIN: &[(&str, &str)] = &[
    ("Waiting on a lock / synchronization object (futex)", "Очікує на блокування / об'єкт синхронізації (futex)"),
    ("Waiting on pipe I/O", "Очікує на введення-виведення каналу"),
    ("Waiting on network / IPC socket", "Очікує на мережевий або IPC-сокет"),
    ("Waiting on file lock", "Очікує на блокування файлу"),
    ("Waiting for child process to exit (wait)", "Очікує завершення дочірнього процесу (wait)"),
    ("Waiting on another process", "Очікує на інший процес"),
    ("One or more threads blocked", "Один або кілька потоків заблоковано"),
    ("Running / idle normally", "Працює або простоює як зазвичай"),
    ("Waiting on pipe ({x})", "Очікує на канал ({x})"),
    ("Waiting on socket ({x})", "Очікує на сокет ({x})"),
    ("Waiting on file lock ({x})", "Очікує на блокування файлу ({x})"),
    ("Uninterruptible disk / I/O wait ({x})", "Непереривне очікування диска / введення-виведення ({x})"),
    ("Idle — waiting for events ({x})", "Простій — очікує подій ({x})"),
    ("Sleeping ({x})", "Сон ({x})"),
    ("Holds other end of {x} (running)", "Утримує інший кінець {x} (виконується)"),
    ("Holds other end of {x} (waiting in {y})", "Утримує інший кінець {x} (очікує в {y})"),
    ("Waiting in {x}() on {y}", "Очікує в {x}() на {y}"),
    ("Waiting in {x}", "Очікує в {x}"),
    ("Waiting ({x})", "Очікує ({x})"),
    (
        "\"{x}\" is waiting for another process. The processes below it in the tree hold the resource it waits on.",
        "«{x}» очікує на інший процес. Процеси під ним у дереві утримують ресурс, на який він чекає.",
    ),
    (
        "\"{x}\" has threads waiting on locks or I/O, not blocked by another readable process.",
        "«{x}» має потоки, що очікують на блокування або введення-виведення, але їх не блокує інший доступний процес.",
    ),
    (
        "\"{x}\" is running normally and is not waiting for another process.",
        "«{x}» працює нормально й не очікує на інший процес.",
    ),
];

/// The parts of `s` that fill the `{x}` / `{y}` holes of `tpl`, if `s` has its shape.
fn match_template<'a>(tpl: &str, s: &'a str) -> Option<Vec<&'a str>> {
    let mut lits: Vec<&str> = Vec::new();
    let mut rest = tpl;
    while let Some(i) = rest.find('{') {
        let j = rest[i..].find('}')? + i;
        lits.push(&rest[..i]);
        rest = &rest[j + 1..];
    }
    lits.push(rest);
    let (first, last) = (lits[0], lits[lits.len() - 1]);
    if lits.len() == 1 {
        return (s == tpl).then(Vec::new);
    }
    let mut body = s.strip_prefix(first)?.strip_suffix(last)?;
    let mut holes = Vec::new();
    for lit in &lits[1..lits.len() - 1] {
        let at = body.find(lit)?;
        holes.push(&body[..at]);
        body = &body[at + lit.len()..];
    }
    holes.push(body);
    holes.iter().all(|h| !h.is_empty()).then_some(holes)
}

/// A wait chain text (row or summary) in the active language.
pub fn wait_chain_text(s: &str) -> String {
    wait_chain_text_in(s, is_uk())
}

pub fn wait_chain_text_in(s: &str, uk: bool) -> String {
    if !uk {
        return s.to_string();
    }
    if let Some(inner) = s.strip_prefix("Child process (").and_then(|r| r.strip_suffix(')')) {
        return format!("Дочірній процес ({})", i18n::tr_dyn_locale("uk", inner));
    }
    for (en, ua) in WAIT_CHAIN {
        if let Some(h) = match_template(en, s) {
            let mut out = ua.replace("{x}", h.first().copied().unwrap_or(""));
            if let Some(y) = h.get(1) {
                out = out.replace("{y}", y);
            }
            return out;
        }
    }
    s.to_string()
}

/// `tr(key)` with each `{name}`-style placeholder replaced by its value.
pub fn tr_with(key: Str, args: &[(&str, &str)]) -> String {
    let mut out = tr(key).to_string();
    for (k, v) in args {
        out = out.replace(&format!("{{{k}}}"), v);
    }
    out
}

pub fn is_uk() -> bool {
    i18n::active_locale() == "uk"
}

pub fn tr_in(key: Str, uk: bool) -> &'static str {
    STRINGS
        .iter()
        .find(|(k, _, _)| *k == key)
        .map(|(_, en, ua)| if uk { *ua } else { *en })
        .unwrap_or("")
}

pub fn tr(key: Str) -> &'static str {
    tr_in(key, is_uk())
}

// ---------------------------------------------------------------------------------------------
// Free RAM: the helper call
// ---------------------------------------------------------------------------------------------

pub const MEMORY_DEST: &str = "io.github.nfuaos.Memory1";
pub const MEMORY_PATH: &str = "/io/github/nfuaos/Memory1";
pub const MEMORY_IFACE: &str = "io.github.nfuaos.Memory1";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reclaimed {
    pub before_kb: u64,
    pub after_kb: u64,
    pub freed_kb: u64,
    /// The helper dropped caches but left out compaction because a game is running.
    pub compact_skipped: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReclaimError {
    /// The user closed the password prompt: nothing to show.
    Dismissed,
    NotAuthorized,
    TooSoon,
    /// Another reclaim is still open (from this or another client).
    Running,
    NotInstalled,
    Automation,
    Failed(String),
}

impl ReclaimError {
    pub fn message(&self, uk: bool) -> String {
        match self {
            ReclaimError::Dismissed => String::new(),
            ReclaimError::NotAuthorized => tr_in(Str::NotAuthorized, uk).into(),
            ReclaimError::TooSoon => tr_in(Str::TooSoon, uk).into(),
            ReclaimError::Running => tr_in(Str::Running, uk).into(),
            ReclaimError::NotInstalled => tr_in(Str::NotInstalled, uk).into(),
            ReclaimError::Automation => tr_in(Str::Automation, uk).into(),
            ReclaimError::Failed(m) => {
                let m: String = m.chars().take(160).collect();
                format!("{}: {m}", tr_in(Str::FailedPrefix, uk))
            }
        }
    }
}

/// The helper's JSON answer.
pub fn parse_reclaim_reply(json: &str) -> Result<Reclaimed, String> {
    let v: serde_json::Value = serde_json::from_str(json).map_err(|e| format!("unreadable answer: {e}"))?;
    let n = |k: &str| v.get(k).and_then(serde_json::Value::as_u64).ok_or_else(|| format!("answer has no {k}"));
    let (before_kb, after_kb) = (n("before_kb")?, n("after_kb")?);
    // An older helper does not send it.
    let compact_skipped = v.get("compact_skipped").and_then(serde_json::Value::as_bool).unwrap_or(false);
    // Recomputed here, so a client never shows more than the two readings support.
    Ok(Reclaimed { before_kb, after_kb, freed_kb: after_kb.saturating_sub(before_kb), compact_skipped })
}

/// Start of the helper's `Busy` message while another reclaim is open; the cooldown `Busy` differs.
const RUNNING_PREFIX: &str = "Memory is being freed right now";

/// A D-Bus error name (`io.github.nfuaos.Memory1.Error.Busy`, `org.freedesktop.DBus.Error.*`) and
/// message, as the user should read it.
pub fn classify_error(name: &str, message: &str) -> ReclaimError {
    let kind = name.rsplit('.').next().unwrap_or("");
    let ours = name.starts_with(&format!("{MEMORY_IFACE}.Error."));
    match (ours, kind) {
        (true, "Dismissed") => ReclaimError::Dismissed,
        (true, "NotAuthorized") => ReclaimError::NotAuthorized,
        (true, "Busy") if message.starts_with(RUNNING_PREFIX) => ReclaimError::Running,
        (true, "Busy") => ReclaimError::TooSoon,
        (true, "AutomationSession") => ReclaimError::Automation,
        (false, "ServiceUnknown" | "NameHasNoOwner" | "UnknownObject" | "UnknownMethod" | "UnknownInterface") => {
            ReclaimError::NotInstalled
        }
        (false, "AccessDenied") => ReclaimError::NotAuthorized,
        _ => ReclaimError::Failed(if message.is_empty() { name.to_string() } else { message.to_string() }),
    }
}

/// `ReclaimMemory()` on `conn`. Blocks while the password prompt is open: call it off the UI thread.
pub fn reclaim_memory_on(conn: &zbus::blocking::Connection) -> Result<Reclaimed, ReclaimError> {
    let proxy = zbus::blocking::proxy::Builder::<zbus::blocking::Proxy>::new(conn)
        .destination(MEMORY_DEST)
        .and_then(|b| b.path(MEMORY_PATH))
        .and_then(|b| b.interface(MEMORY_IFACE))
        .map(|b| b.cache_properties(zbus::proxy::CacheProperties::No))
        .and_then(|b| b.build())
        .map_err(|e| ReclaimError::Failed(e.to_string()))?;
    let reply: Result<String, zbus::Error> = proxy
        .call_with_flags::<_, _, String>("ReclaimMemory", zbus::proxy::MethodFlags::AllowInteractiveAuth.into(), &())
        .map(|r| r.unwrap_or_default());
    match reply {
        Ok(json) => parse_reclaim_reply(&json).map_err(ReclaimError::Failed),
        Err(zbus::Error::MethodError(name, msg, _)) => Err(classify_error(name.as_str(), msg.as_deref().unwrap_or(""))),
        Err(zbus::Error::FDO(e)) => {
            let name = zbus::DBusError::name(&*e).to_string();
            let msg = zbus::DBusError::description(&*e).unwrap_or("").to_string();
            Err(classify_error(&name, &msg))
        }
        Err(e) => Err(ReclaimError::Failed(e.to_string())),
    }
}

/// `ReclaimMemory()` on the system bus; refused here already inside an automation session.
pub fn reclaim_memory() -> Result<Reclaimed, ReclaimError> {
    if crate::in_automation_session().is_some() || nfua_common_rs::agent_gate::current_env_is_agent() {
        return Err(ReclaimError::Automation);
    }
    let conn = crate::bus::system().map_err(|e| ReclaimError::Failed(e.to_string()))?;
    reclaim_memory_on(&conn)
}

// ---------------------------------------------------------------------------------------------
// Free RAM: the button
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum FreeRamState {
    #[default]
    Idle,
    Running,
    Done(Reclaimed),
    Failed(String),
}

impl FreeRamState {
    pub fn running(&self) -> bool {
        matches!(self, FreeRamState::Running)
    }

    /// `false` (and no change) while a request is already running.
    pub fn start(&mut self) -> bool {
        if self.running() {
            return false;
        }
        *self = FreeRamState::Running;
        true
    }

    pub fn finish(&mut self, result: Result<Reclaimed, ReclaimError>, uk: bool) {
        *self = match result {
            Ok(r) => FreeRamState::Done(r),
            // Closing the prompt is an answer, not an error: back to how it was.
            Err(ReclaimError::Dismissed) => FreeRamState::Idle,
            Err(e) => FreeRamState::Failed(e.message(uk)),
        };
    }

    pub fn button_label(&self, uk: bool) -> &'static str {
        tr_in(if self.running() { Str::Freeing } else { Str::FreeRam }, uk)
    }

    /// The line next to the button, and whether it is an error.
    pub fn status(&self, uk: bool) -> Option<(String, bool)> {
        match self {
            FreeRamState::Idle | FreeRamState::Running => None,
            FreeRamState::Done(r) if r.compact_skipped => {
                Some((format!("{}; {}", format_freed(r.freed_kb, uk), tr_in(Str::CompactSkipped, uk)), false))
            }
            FreeRamState::Done(r) => Some((format_freed(r.freed_kb, uk), false)),
            FreeRamState::Failed(m) => Some((m.clone(), true)),
        }
    }
}

/// `Freed 640 MB` (MB = kB / 1024, rounded); under half a megabyte says so honestly.
pub fn format_freed(freed_kb: u64, uk: bool) -> String {
    let mb = (freed_kb + 512) / 1024;
    match (mb, uk) {
        (0, false) => "Freed 0 MB — nothing to reclaim".into(),
        (0, true) => "Звільнено 0 МБ — нічого звільняти".into(),
        (n, false) => format!("Freed {n} MB"),
        (n, true) => format!("Звільнено {n} МБ"),
    }
}

/// One background call whose answer wakes the main loop's `poll()` through an eventfd: no timer,
/// no polling while it runs.
pub struct BgCall<T> {
    fd: OwnedFd,
    rx: mpsc::Receiver<T>,
}

impl<T: Send + 'static> BgCall<T> {
    pub fn spawn(name: &str, work: impl FnOnce() -> T + Send + 'static) -> std::io::Result<Self> {
        // SAFETY: plain syscall; the descriptor is owned right below.
        let raw = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if raw < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `raw` is a fresh descriptor nobody else owns.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let wake = fd.try_clone()?;
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new().name(name.into()).spawn(move || {
            let _ = tx.send(work());
            let one = 1u64.to_ne_bytes();
            // SAFETY: writes 8 bytes from a live buffer to an eventfd we own.
            unsafe { libc::write(wake.as_raw_fd(), one.as_ptr().cast(), one.len()) };
        })?;
        Ok(Self { fd, rx })
    }
}

impl<T> BgCall<T> {
    /// Add to the main loop's `poll()` set.
    pub fn fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    /// The answer once it is there. Never blocks.
    pub fn take(&self) -> Option<T> {
        let mut buf = [0u8; 8];
        // SAFETY: reads at most 8 bytes into a live buffer; non-blocking.
        unsafe { libc::read(self.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        self.rx.try_recv().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU32, Ordering};

    static N: AtomicU32 = AtomicU32::new(0);

    struct Tmp(std::path::PathBuf);
    impl Tmp {
        fn new(tag: &str) -> Self {
            let d = std::env::temp_dir().join(format!(
                "nfua-tm-mem-{tag}-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&d);
            fs::create_dir_all(&d).unwrap();
            Self(d)
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn freed_text_is_honest_and_rounded() {
        assert_eq!(format_freed(655_360, false), "Freed 640 MB");
        assert_eq!(format_freed(655_360, true), "Звільнено 640 МБ");
        assert_eq!(format_freed(1535, false), "Freed 1 MB");
        assert_eq!(format_freed(1536, false), "Freed 2 MB");
        assert_eq!(format_freed(511, false), "Freed 0 MB — nothing to reclaim");
        assert_eq!(format_freed(0, true), "Звільнено 0 МБ — нічого звільняти");
    }

    #[test]
    fn reply_and_errors_are_read_like_the_helper_sends_them() {
        let r = parse_reclaim_reply(r#"{"before_kb": 100, "after_kb": 2148, "freed_kb": 9999, "compacted": true}"#).unwrap();
        assert_eq!(r, Reclaimed { before_kb: 100, after_kb: 2148, freed_kb: 2048, compact_skipped: false });
        let r = parse_reclaim_reply(
            r#"{"before_kb": 100, "after_kb": 2148, "freed_kb": 2048, "compacted": false, "compact_skipped": true, "status": "x"}"#,
        )
        .unwrap();
        assert!(r.compact_skipped);
        assert_eq!(parse_reclaim_reply(r#"{"before_kb": 5000, "after_kb": 10}"#).unwrap().freed_kb, 0);
        assert!(parse_reclaim_reply("{}").is_err() && parse_reclaim_reply("x").is_err());
        let e = |n: &str| classify_error(n, "why");
        assert_eq!(e("io.github.nfuaos.Memory1.Error.Dismissed"), ReclaimError::Dismissed);
        assert_eq!(e("io.github.nfuaos.Memory1.Error.NotAuthorized"), ReclaimError::NotAuthorized);
        assert_eq!(e("io.github.nfuaos.Memory1.Error.Busy"), ReclaimError::TooSoon);
        assert_eq!(
            classify_error(
                "io.github.nfuaos.Memory1.Error.Busy",
                "Memory is being freed right now. Nothing else was started."
            ),
            ReclaimError::Running
        );
        assert_eq!(e("io.github.nfuaos.Memory1.Error.AutomationSession"), ReclaimError::Automation);
        assert_eq!(e("org.freedesktop.DBus.Error.ServiceUnknown"), ReclaimError::NotInstalled);
        assert_eq!(e("io.github.nfuaos.Memory1.Error.Failed"), ReclaimError::Failed("why".into()));
        // Another service's Dismissed is not ours.
        assert_eq!(e("io.example.Other.Error.Dismissed"), ReclaimError::Failed("why".into()));
    }

    #[test]
    fn button_state_machine() {
        let mut s = FreeRamState::default();
        assert_eq!((s.button_label(false), s.status(false)), ("Free RAM", None));
        assert!(s.start());
        assert!(!s.start(), "a second click while running does nothing");
        assert_eq!(s.button_label(false), "Freeing…");
        assert_eq!(s.button_label(true), "Звільнення…");
        s.finish(Ok(Reclaimed { before_kb: 1, after_kb: 655_361, freed_kb: 655_360, compact_skipped: false }), false);
        assert_eq!(s.status(false), Some(("Freed 640 MB".into(), false)));
        // A game was running: the line says compaction was left out, and it is not an error.
        let mut g = FreeRamState::default();
        g.finish(Ok(Reclaimed { before_kb: 1, after_kb: 655_361, freed_kb: 655_360, compact_skipped: true }), false);
        assert_eq!(
            g.status(false),
            Some(("Freed 640 MB; not compacted: a game is running".into(), false))
        );
        assert_eq!(g.status(true), Some(("Звільнено 640 МБ; без ущільнення: працює гра".into(), false)));
        assert_eq!(s.button_label(false), "Free RAM");
        // Dismissing the password prompt quietly goes back to idle.
        assert!(s.start());
        s.finish(Err(ReclaimError::Dismissed), false);
        assert_eq!(s, FreeRamState::Idle);
        assert!(s.start());
        s.finish(Err(ReclaimError::TooSoon), true);
        assert_eq!(s.status(true), Some((tr_in(Str::TooSoon, true).to_string(), true)));
        assert!(s.start());
        s.finish(Err(ReclaimError::Failed("disk on fire".into())), false);
        assert_eq!(s.status(false), Some(("Could not free memory: disk on fire".into(), true)));
    }

    #[test]
    fn every_string_has_both_languages() {
        for (k, en, uk) in STRINGS {
            assert!(!en.is_empty() && !uk.is_empty(), "{k:?}");
            assert_ne!(en, uk, "{k:?}");
            // Ukrainian letters only: none of the letters that exist only in Russian.
            assert!(!uk.chars().any(|c| "ыэёъЫЭЁЪ".contains(c)), "{k:?}: {uk}");
            let holes = |s: &str| {
                let mut v: Vec<String> = s.split('{').skip(1).filter_map(|p| p.split_once('}').map(|(h, _)| h.to_string())).collect();
                v.sort();
                v
            };
            assert_eq!(holes(en), holes(uk), "{k:?}: placeholders differ");
        }
        let mut keys = std::collections::HashSet::new();
        for (k, _, _) in STRINGS {
            assert!(keys.insert(format!("{k:?}")), "{k:?} is listed twice");
        }
        assert_eq!(tr_in(Str::FreeRam, true), "Звільнити RAM");
        assert_eq!(tr_in(Str::TrimApps, true), "Закрити неактивні програми…");
    }

    #[test]
    fn wait_chain_texts_read_in_ukrainian() {
        for (en, uk) in WAIT_CHAIN {
            assert!(!uk.chars().any(|c| "ыэёъЫЭЁЪ".contains(c)), "{uk}");
            assert_ne!(en, uk);
        }
        let cases = [
            ("Waiting on pipe I/O", "Очікує на введення-виведення каналу"),
            ("Waiting on pipe (fd 3, inode 1234)", "Очікує на канал (fd 3, inode 1234)"),
            ("Waiting on file lock (/tmp/x.lock)", "Очікує на блокування файлу (/tmp/x.lock)"),
            ("Waiting on file lock", "Очікує на блокування файлу"),
            ("Idle — waiting for events (ep_poll)", "Простій — очікує подій (ep_poll)"),
            ("Sleeping (hrtimer_nanosleep)", "Сон (hrtimer_nanosleep)"),
            ("Waiting in read() on pipe (fd 0)", "Очікує в read() на pipe (fd 0)"),
            ("Waiting in ppoll() (do_sys_poll)", "Очікує в ppoll() (do_sys_poll)"),
            ("Holds other end of socket (running)", "Утримує інший кінець socket (виконується)"),
            ("Holds other end of pipe (waiting in pipe_read)", "Утримує інший кінець pipe (очікує в pipe_read)"),
            ("Waiting (0)", "Очікує (0)"),
            (
                "\"game\" is running normally and is not waiting for another process.",
                "«game» працює нормально й не очікує на інший процес.",
            ),
        ];
        for (en, uk) in cases {
            assert_eq!(wait_chain_text_in(en, true), uk);
            assert_eq!(wait_chain_text_in(en, false), en);
        }
        // Something unknown stays as it came.
        assert_eq!(wait_chain_text_in("Thread 42", true), "Thread 42");
    }

    #[test]
    fn dialog_templates_keep_their_placeholders() {
        assert_eq!(
            tr_in(Str::EndHeading, true).replace("{name}", "game"),
            "Завершити «game»?"
        );
        for k in [Str::VerbStart, Str::VerbStop, Str::VerbRestart, Str::ScopeUser, Str::ScopeSystem, Str::SignOutBlocked] {
            assert!(!tr_in(k, true).is_empty() && !tr_in(k, false).is_empty(), "{k:?}");
        }
    }

    #[test]
    fn background_call_wakes_poll_and_hands_over_its_answer() {
        let call = BgCall::spawn("t-mem", || 42u32).unwrap();
        let mut pfd = libc::pollfd { fd: call.fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: one valid pollfd.
        let n = unsafe { libc::poll(&mut pfd, 1, 5000) };
        assert_eq!(n, 1, "the eventfd must wake poll");
        assert_eq!(call.take(), Some(42));
        // Drained: the next poll would sleep again.
        let mut pfd = libc::pollfd { fd: call.fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: one valid pollfd.
        assert_eq!(unsafe { libc::poll(&mut pfd, 1, 0) }, 0);
        assert_eq!(call.take(), None);
    }

    /// A private `dbus-daemon` and a stand-in `Memory1` object answer like the helper does.
    #[test]
    fn client_talks_to_a_stand_in_helper_on_a_private_bus() {
        use std::io::{BufRead, BufReader};
        use std::process::{Command, Stdio};

        struct Daemon(std::process::Child);
        impl Drop for Daemon {
            fn drop(&mut self) {
                // Our own child, by PID.
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        let t = Tmp::new("bus");
        let conf = t.0.join("bus.conf");
        fs::write(
            &conf,
            format!(
                "<busconfig><type>session</type><listen>unix:path={}</listen><auth>EXTERNAL</auth>\
                 <policy context=\"default\"><allow send_destination=\"*\" eavesdrop=\"true\"/>\
                 <allow eavesdrop=\"true\"/><allow own=\"*\"/></policy></busconfig>",
                t.0.join("bus").display()
            ),
        )
        .unwrap();
        let Ok(child) = Command::new("dbus-daemon")
            .arg(format!("--config-file={}", conf.display()))
            .args(["--nofork", "--print-address=1"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        else {
            eprintln!("dbus-daemon is not available; skipped");
            return;
        };
        let mut daemon = Daemon(child);
        let mut addr = String::new();
        BufReader::new(daemon.0.stdout.take().unwrap()).read_line(&mut addr).unwrap();
        let addr = addr.trim().to_string();

        #[derive(Debug, zbus::DBusError)]
        #[zbus(prefix = "io.github.nfuaos.Memory1.Error")]
        enum StandInError {
            #[zbus(error)]
            ZBus(zbus::Error),
            Dismissed(String),
            Busy(String),
        }

        struct StandIn {
            answers: std::sync::Mutex<Vec<Result<String, StandInError>>>,
        }

        #[zbus::interface(name = "io.github.nfuaos.Memory1")]
        impl StandIn {
            #[zbus(name = "ReclaimMemory")]
            fn reclaim_memory(&self) -> Result<String, StandInError> {
                self.answers.lock().unwrap().remove(0)
            }
        }

        let answers = vec![
            Ok(r#"{"before_kb": 1000, "after_kb": 656360, "freed_kb": 655360, "compacted": true}"#.to_string()),
            Err(StandInError::Dismissed("closed".into())),
            Err(StandInError::Busy("wait".into())),
        ];
        let server = crate::bus::builder_for_address(&addr)
            .unwrap()
            .name(MEMORY_DEST)
            .unwrap()
            .serve_at(MEMORY_PATH, StandIn { answers: std::sync::Mutex::new(answers) })
            .unwrap()
            .build()
            .unwrap();
        let client = crate::bus::builder_for_address(&addr).unwrap().build().unwrap();
        assert_eq!(
            reclaim_memory_on(&client),
            Ok(Reclaimed { before_kb: 1000, after_kb: 656360, freed_kb: 655360, compact_skipped: false })
        );
        assert_eq!(reclaim_memory_on(&client), Err(ReclaimError::Dismissed));
        assert_eq!(reclaim_memory_on(&client), Err(ReclaimError::TooSoon));
        drop(server);
        // The bus drops the name a moment after the owner's connection closes; a call sent in
        // between reaches the leaving owner. Wait until the name is really gone.
        let dbus = zbus::blocking::fdo::DBusProxy::new(&client).unwrap();
        let name = zbus::names::BusName::try_from(MEMORY_DEST).unwrap();
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while dbus.name_has_owner(name.clone()).unwrap_or(false) && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        // Nobody owns the name any more: the service is missing.
        assert_eq!(reclaim_memory_on(&client), Err(ReclaimError::NotInstalled));
    }
}
