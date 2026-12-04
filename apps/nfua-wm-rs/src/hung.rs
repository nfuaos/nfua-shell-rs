//! Detached `End Process / Wait` dialog for unresponsive clients (`--hung-dialog`).
//!
//! Spawns a separate helper invocation of `nfua-wm` so the single-threaded WM event loop
//! never blocks while waiting for user input.

use crate::refuse_real_display;
use nfua_common_rs::cli;
use nfua_common_rs::dialogs::{show_confirm_dialog, ConfirmOpts};
use nfua_common_rs::paths;
use nfua_common_rs::protected;
use nfua_common_rs::shm_surface;
use nfua_common_rs::text::TextEngine;
use nfua_common_rs::theme::{self, ThemeMode};
use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::MetadataExt as _;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use x11rb::connection::Connection as _;
use x11rb::protocol::xproto::{ConnectionExt as _, Window};

/// Parsed arguments for `nfua-wm --hung-dialog`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HungDialogArgs {
    pub window: Window,
    pub pid: u32,
    pub title: String,
}

impl HungDialogArgs {
    pub fn parse(args: &[String]) -> Result<Self, String> {
        let mut window: Option<Window> = None;
        let mut pid: u32 = 0;
        let mut title = String::new();

        let mut i = 0;
        while i < args.len() {
            match args[i].as_str() {
                "--window" => {
                    let val = args
                        .get(i + 1)
                        .ok_or_else(|| "missing value for --window".to_string())?;
                    window = Some(parse_window_id(val)?);
                    i += 2;
                }
                "--pid" => {
                    let val = args
                        .get(i + 1)
                        .ok_or_else(|| "missing value for --pid".to_string())?;
                    pid = val
                        .parse::<u32>()
                        .map_err(|_| format!("invalid --pid value: {val:?}"))?;
                    i += 2;
                }
                "--title" => {
                    let val = args
                        .get(i + 1)
                        .ok_or_else(|| "missing value for --title".to_string())?;
                    title = val.clone();
                    i += 2;
                }
                other => return Err(format!("unknown --hung-dialog option: {other}")),
            }
        }

        let window = window.ok_or_else(|| "missing required --window argument".to_string())?;
        Ok(Self { window, pid, title })
    }
}

/// Parse an X11 window ID from hexadecimal (`0x...`) or decimal text.
pub fn parse_window_id(raw: &str) -> Result<Window, String> {
    let trimmed = raw.trim();
    let parsed = if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        u32::from_str_radix(hex, 16)
    } else {
        trimmed.parse::<u32>()
    };
    match parsed {
        Ok(0) => Err("window ID must be non-zero".to_string()),
        Ok(id) => Ok(id),
        Err(_) => Err(format!("invalid window ID: {raw:?}")),
    }
}

/// Clean application display name for the dialog heading (strips any trailing `(Not Responding)`).
pub fn display_title(raw: &str) -> String {
    let mut s = raw.trim();
    let lower = s.to_ascii_lowercase();
    if lower.ends_with("(not responding)") {
        let cut = s.len() - "(not responding)".len();
        s = s[..cut].trim_end();
    }
    if s.is_empty() {
        "This application".to_string()
    } else {
        s.to_string()
    }
}

/// Longest title handed to the helper; a client controls it and argv has a size limit.
pub const MAX_TITLE_CHARS: usize = 256;

/// Title as passed on the helper's command line: no NUL or control characters, at most
/// [`MAX_TITLE_CHARS`] characters, so an oversized or odd client title can never stop the dialog.
pub fn argv_title(raw: &str) -> String {
    raw.chars().filter(|c| !c.is_control()).take(MAX_TITLE_CHARS).collect()
}

/// Pure termination decision so guards can be verified without sending real signals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KillDecision {
    RefuseAutomation,
    RefuseProtected,
    KillWindowOnly,
    KillWindowAndPid(u32),
}

/// Decide how to act after the user confirms `End Process`.
pub fn decide_kill(
    pid: u32,
    in_automation: bool,
    is_protected: bool,
    owned_by_uid: bool,
    self_pid: u32,
) -> KillDecision {
    if in_automation {
        return KillDecision::RefuseAutomation;
    }
    if pid > 0 && (pid <= 1 || is_protected || pid == self_pid) {
        return KillDecision::RefuseProtected;
    }
    if pid > 1 && owned_by_uid {
        KillDecision::KillWindowAndPid(pid)
    } else {
        KillDecision::KillWindowOnly
    }
}

/// True when `/proc/<pid>` exists and belongs to the current effective UID.
pub fn pid_owned_by_current_uid(pid: u32) -> bool {
    if pid <= 1 {
        return false;
    }
    fs::metadata(format!("/proc/{pid}"))
        .map(|m| m.uid() == paths::effective_uid())
        .unwrap_or(false)
}

fn pid_alive(pid: u32) -> bool {
    if pid <= 1 {
        return false;
    }
    // SAFETY: Signal 0 only checks process existence without delivering a signal.
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc == 0 {
        true
    } else {
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
}

fn terminate_pid(pid: u32) {
    if pid <= 1 || protected::is_protected(pid) || !pid_owned_by_current_uid(pid) {
        return;
    }
    // SAFETY: Sending SIGTERM to a single verified non-protected PID owned by the current UID.
    let rc = unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
    if rc != 0 {
        return;
    }
    let deadline = Instant::now() + Duration::from_millis(200);
    while Instant::now() < deadline {
        if !pid_alive(pid) {
            return;
        }
        thread::sleep(Duration::from_millis(25));
    }
    if pid_alive(pid) && !protected::is_protected(pid) && pid_owned_by_current_uid(pid) {
        // SAFETY: Escalating to SIGKILL after 200ms on the same verified non-protected PID.
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGKILL);
        }
    }
}

/// Entry point for `nfua-wm --hung-dialog ...`.
pub fn run(args: &[String]) -> i32 {
    // Unblock termination signals that may have been masked by parent `nfua-wm`'s signalfd setup.
    // SAFETY: Standard POSIX sigemptyset + sigprocmask with valid stack-allocated sigset_t.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::sigaddset(&mut set, sig);
        }
        libc::sigprocmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
    }
    let parsed = match HungDialogArgs::parse(args) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("nfua-wm --hung-dialog: {e}");
            return cli::USAGE;
        }
    };
    if let Some(why) = refuse_real_display() {
        eprintln!("nfua-wm --hung-dialog: {why}");
        return cli::REFUSED;
    }

    let (conn, screen_num) = match x11rb::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("nfua-wm --hung-dialog: cannot open X display: {e}");
            return cli::REFUSED;
        }
    };
    let Some(mut text) = TextEngine::new(None) else {
        eprintln!("nfua-wm --hung-dialog: text engine unavailable");
        return cli::REFUSED;
    };

    let scale = shm_surface::detect_scale_strict(Some(&conn), screen_num).max(1.0);
    let light = theme::current_theme().apps_mode == ThemeMode::Light;
    let app_name = display_title(&parsed.title);
    let heading = format!("{app_name} is not responding");
    let opts = ConfirmOpts {
        title: &app_name,
        heading: &heading,
        body: "If you close the program, you might lose unsaved work. Do you want to end this process now?",
        confirm_label: "End Process",
        cancel_label: "Wait",
        danger: true,
    };

    let confirmed = show_confirm_dialog(
        &conn,
        screen_num,
        parsed.window,
        &mut text,
        scale,
        light,
        &opts,
        &mut || {},
    );
    if !confirmed {
        return cli::OK;
    }

    let is_prot = parsed.pid > 0 && protected::is_protected(parsed.pid);
    let owned = parsed.pid > 1 && pid_owned_by_current_uid(parsed.pid);
    match decide_kill(
        parsed.pid,
        paths::in_automation(),
        is_prot,
        owned,
        std::process::id(),
    ) {
        KillDecision::RefuseAutomation => {
            eprintln!("nfua-wm --hung-dialog: refused inside an automation session");
            cli::REFUSED
        }
        KillDecision::RefuseProtected => {
            eprintln!(
                "nfua-wm --hung-dialog: refusing to end protected session process (pid {})",
                parsed.pid
            );
            cli::REFUSED
        }
        KillDecision::KillWindowOnly => {
            let _ = conn.kill_client(parsed.window);
            let _ = conn.flush();
            cli::OK
        }
        KillDecision::KillWindowAndPid(pid) => {
            let _ = conn.kill_client(parsed.window);
            let _ = conn.flush();
            terminate_pid(pid);
            cli::OK
        }
    }
}

/// Tracks active detached `--hung-dialog` helper processes per client window so repeated close
/// clicks never stack duplicate dialogs and exited helpers are always reaped without blocking.
#[derive(Default)]
pub struct HungDialogs {
    active: HashMap<Window, Child>,
    dying: Vec<Child>,
}

impl HungDialogs {
    /// Non-blocking reap of finished helper processes.
    pub fn reap(&mut self) {
        self.active
            .retain(|_, child| matches!(child.try_wait(), Ok(None)));
        self.dying
            .retain_mut(|child| matches!(child.try_wait(), Ok(None)));
    }

    /// True if a hung dialog is currently running for `win`.
    pub fn is_active(&mut self, win: Window) -> bool {
        self.reap();
        self.active.contains_key(&win)
    }

    /// Spawn a detached `--hung-dialog` helper for `win` if one is not already open.
    pub fn spawn(&mut self, win: Window, pid: u32, title: &str) -> bool {
        self.reap();
        if self.active.contains_key(&win) {
            return false;
        }
        let title = argv_title(title);
        let mut cmd = self_command();
        cmd.args([
            "--hung-dialog",
            "--window",
            &format!("0x{win:x}"),
            "--pid",
            &pid.to_string(),
            "--title",
            &title,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
        match cmd.spawn() {
            Ok(child) => {
                self.active.insert(win, child);
                true
            }
            Err(_) => false,
        }
    }

    /// Dismiss any open hung dialog for `win` (when the window recovers or disappears).
    pub fn dismiss(&mut self, win: Window) {
        self.reap();
        if let Some(mut child) = self.active.remove(&win) {
            let pid = child.id();
            if pid > 1 {
                // SAFETY: Sending SIGTERM to our own directly spawned helper child PID.
                unsafe {
                    libc::kill(pid as libc::pid_t, libc::SIGTERM);
                }
            }
            if matches!(child.try_wait(), Ok(None)) {
                self.dying.push(child);
            }
        }
    }

    /// Terminate and reap all active hung dialog helpers on WM shutdown.
    pub fn shutdown(&mut self) {
        for (_, mut child) in self.active.drain() {
            let _ = child.kill();
            let _ = child.wait();
        }
        for mut child in self.dying.drain(..) {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn self_command() -> Command {
    if let Ok(exe) = std::env::current_exe() {
        Command::new(exe)
    } else {
        paths::self_command(crate::APP)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vec_s(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn parse_args_accepts_hex_and_decimal_window_ids() {
        let hex = HungDialogArgs::parse(&vec_s(&[
            "--window",
            "0x2a0004",
            "--pid",
            "12345",
            "--title",
            "My Editor",
        ]))
        .unwrap();
        assert_eq!(hex.window, 0x2a0004);
        assert_eq!(hex.pid, 12345);
        assert_eq!(hex.title, "My Editor");

        let dec = HungDialogArgs::parse(&vec_s(&["--window", "4242"])).unwrap();
        assert_eq!(dec.window, 4242);
        assert_eq!(dec.pid, 0);
        assert_eq!(dec.title, "");

        let upper_hex = HungDialogArgs::parse(&vec_s(&["--window", "0X1F"])).unwrap();
        assert_eq!(upper_hex.window, 0x1f);
    }

    #[test]
    fn parse_args_rejects_missing_zero_or_unknown() {
        assert!(HungDialogArgs::parse(&[]).is_err());
        assert!(HungDialogArgs::parse(&vec_s(&["--window", "0"])).is_err());
        assert!(HungDialogArgs::parse(&vec_s(&["--window", "0x0"])).is_err());
        assert!(HungDialogArgs::parse(&vec_s(&["--window", "nope"])).is_err());
        assert!(HungDialogArgs::parse(&vec_s(&["--window", "12", "--pid", "abc"])).is_err());
        assert!(HungDialogArgs::parse(&vec_s(&["--window", "12", "--bogus"])).is_err());
    }

    #[test]
    fn display_title_handles_empty_and_strips_existing_suffix() {
        assert_eq!(display_title(""), "This application");
        assert_eq!(display_title("   "), "This application");
        assert_eq!(display_title("Text Pad"), "Text Pad");
        assert_eq!(display_title("Text Pad (Not Responding)"), "Text Pad");
        assert_eq!(display_title("Text Pad (not responding)  "), "Text Pad");
        assert_eq!(display_title("(Not Responding)"), "This application");
    }

    #[test]
    fn argv_titles_are_bounded_and_clean() {
        assert_eq!(argv_title("Text Pad"), "Text Pad");
        assert_eq!(argv_title("a\0b\nc\u{7f}"), "abc");
        assert_eq!(argv_title("Вікно"), "Вікно");
        let huge = "ї".repeat(1_000_000);
        let t = argv_title(&huge);
        assert_eq!(t.chars().count(), MAX_TITLE_CHARS);
        // A value that starts like an option is still a plain value for the parser.
        let parsed = HungDialogArgs::parse(&vec_s(&["--window", "7", "--title", &argv_title("--pid")])).unwrap();
        assert_eq!((parsed.title.as_str(), parsed.pid), ("--pid", 0));
    }

    #[test]
    fn decide_kill_enforces_automation_and_protected_guards() {
        assert_eq!(
            decide_kill(5000, true, false, true, 9999),
            KillDecision::RefuseAutomation
        );
        assert_eq!(
            decide_kill(1, false, false, false, 9999),
            KillDecision::RefuseProtected
        );
        assert_eq!(
            decide_kill(5000, false, true, true, 9999),
            KillDecision::RefuseProtected
        );
        assert_eq!(
            decide_kill(9999, false, false, true, 9999),
            KillDecision::RefuseProtected
        );
        assert_eq!(
            decide_kill(0, false, false, false, 9999),
            KillDecision::KillWindowOnly
        );
        assert_eq!(
            decide_kill(5000, false, false, false, 9999),
            KillDecision::KillWindowOnly
        );
        assert_eq!(
            decide_kill(5000, false, false, true, 9999),
            KillDecision::KillWindowAndPid(5000)
        );
        assert!(protected::is_protected(1));
    }
}
