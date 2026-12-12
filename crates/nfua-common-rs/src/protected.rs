//! Protected process detection matching `nfua_common/data/protected.txt`.
//!
//! No shell tool (`nfua-cad`, Task Manager, etc.) may end or offer to end a
//! protected process: PID 1, kernel threads, display server, display manager,
//! session bus, lock screen, power inhibitor, or critical shell daemons.

use std::fs;
use std::path::Path;

/// Critical system/shell process names (compared against `/proc/<pid>/comm`
/// truncated to 15 bytes and against script parent folder in `/proc/<pid>/cmdline`).
pub const CRITICAL_NAMES: &[&str] = &[
    // X server & display manager
    "Xorg",
    "X",
    "Xwayland",
    "lightdm",
    "nfua-dm",
    "nfua-greeter",
    // Desktop session
    "nfua-wm",
    "nfua-sessiond",
    "dbus-daemon",
    "dbus-broker",
    // systemd & logind
    "init",
    "systemd",
    "(sd-pam)",
    "systemd-logind",
    "systemd-journal",
    "systemd-udevd",
    // Lock screen
    "nfua-lockscreen",
    "nfua-lockscreend-rs",
    "xsecurelock",
    "saver_nfua",
    "auth_nfua",
    // Critical shell parts whose termination harms immediately
    "nfua-power",
    "nfua-powerd-rs",
    "nfua-keys",
    "nfua-keys-watch",
    "nfua-scroll",
    "nfua-scroll-watch",
    "nfua-cad",
    "nfua-cad-rs",
];

/// Non-critical desktop session helpers (allowed only after explicit confirmation).
pub const SESSION_NAMES: &[&str] = &[
    "pipewire",
    "pipewire-pulse",
    "wireplumber",
    "pulseaudio",
    "gnome-keyring-daemon",
    "polkit-gnome-authentication-agent-1",
    "xdg-desktop-portal",
    "nfua-taskbar",
    "nfua-desktop",
    "nfua-startmenu",
    "nfua-actioncenter",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protection {
    None,
    Session,
    Critical,
}

impl Protection {
    pub fn as_str(self) -> Option<&'static str> {
        match self {
            Protection::None => None,
            Protection::Session => Some("session"),
            Protection::Critical => Some("critical"),
        }
    }
}

fn match_name(comm: &str, cmdline: &[String], list: &[&str]) -> bool {
    let comm_trim = comm.trim();
    for &entry in list {
        let short15: String = entry.chars().take(15).collect();
        if comm_trim == entry || comm_trim == short15 {
            return true;
        }
        // Check argv[0] basename and script parent dir (for interpreted scripts)
        if let Some(arg0) = cmdline.first() {
            let base = Path::new(arg0)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            if base == entry || base == short15 {
                return true;
            }
        }
        if cmdline.len() >= 2 {
            let script = Path::new(&cmdline[1]);
            if let Some(base) = script.file_name().and_then(|s| s.to_str()) {
                if base == entry {
                    return true;
                }
            }
            if let Some(dir) = script
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|s| s.to_str())
            {
                if dir == entry {
                    return true;
                }
            }
        }
    }
    false
}

/// Check if a process is a Linux kernel thread (PF_KTHREAD or missing `/proc/<pid>/exe`).
pub fn is_kernel_thread(pid: u32) -> bool {
    if pid <= 1 {
        return true;
    }
    let proc_dir = format!("/proc/{pid}");
    if !Path::new(&proc_dir).exists() {
        return false;
    }
    if let Ok(stat) = fs::read_to_string(format!("{proc_dir}/stat")) {
        if let Some(rp) = stat.rfind(')') {
            let fields: Vec<&str> = stat[rp + 1..].split_whitespace().collect();
            // fields[0]=state, fields[6]=flags; PF_KTHREAD = 0x0020_0000
            if let Some(flags_s) = fields.get(6) {
                if let Ok(flags) = flags_s.parse::<u64>() {
                    if (flags & 0x0020_0000) != 0 {
                        return true;
                    }
                }
            }
        }
    }
    // Fallback: empty cmdline on live readable process
    if let Ok(cmd) = fs::read(format!("{proc_dir}/cmdline")) {
        if cmd.is_empty() && fs::read_link(format!("{proc_dir}/exe")).is_err() {
            return true;
        }
    }
    false
}

pub fn read_comm_and_cmdline(pid: u32) -> (String, Vec<String>) {
    let comm = fs::read_to_string(format!("/proc/{pid}/comm"))
        .unwrap_or_default()
        .trim()
        .to_string();
    let cmdline = fs::read(format!("/proc/{pid}/cmdline"))
        .map(|raw| {
            raw.split(|&b| b == 0)
                .filter(|s| !s.is_empty())
                .map(|s| String::from_utf8_lossy(s).into_owned())
                .collect()
        })
        .unwrap_or_default();
    (comm, cmdline)
}

pub fn classify_by_names(pid: u32, comm: &str, cmdline: &[String]) -> Protection {
    if pid <= 1 {
        return Protection::Critical;
    }
    if match_name(comm, cmdline, CRITICAL_NAMES) {
        return Protection::Critical;
    }
    if match_name(comm, cmdline, SESSION_NAMES) {
        return Protection::Session;
    }
    Protection::None
}

pub fn protection_of(pid: u32) -> Protection {
    if pid <= 1 || is_kernel_thread(pid) {
        return Protection::Critical;
    }
    let (comm, cmdline) = read_comm_and_cmdline(pid);
    classify_by_names(pid, &comm, &cmdline)
}

pub fn is_protected(pid: u32) -> bool {
    protection_of(pid) == Protection::Critical
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_protected_pid1_and_critical_names() {
        assert_eq!(classify_by_names(1, "systemd", &[]), Protection::Critical);
        assert_eq!(classify_by_names(42, "Xorg", &[]), Protection::Critical);
        assert_eq!(classify_by_names(43, "lightdm", &[]), Protection::Critical);
        assert_eq!(
            classify_by_names(50, "nfua-dm", &[]),
            Protection::Critical
        );
        assert_eq!(
            classify_by_names(44, "nfua-power", &[]),
            Protection::Critical
        );
        assert_eq!(
            classify_by_names(48, "nfua-wm", &[]),
            Protection::Critical
        );
        assert_eq!(
            classify_by_names(49, "nfua-sessiond", &[]),
            Protection::Critical
        );
        assert_eq!(
            classify_by_names(45, "python3", &["python3".into(), "/opt/nfua-cad/run.py".into()]),
            Protection::Critical
        );
        assert_eq!(
            classify_by_names(46, "wireplumber", &[]),
            Protection::Session
        );
        // Legacy desktop names from before the native session are no longer special.
        for legacy in ["xfwm4", "xfce4-session", "xfsettingsd", "lightdm-gtk-gre"] {
            assert_eq!(classify_by_names(51, legacy, &[]), Protection::None, "{legacy}");
        }
        assert_eq!(classify_by_names(47, "notepad", &[]), Protection::None);
    }
}
