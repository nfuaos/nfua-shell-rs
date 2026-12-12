//! Game-safe active window & NFUA Game Mode guard (zero forks, zero busctl calls).
//!
//! 1:1 parity with `nfua_macros/guard.py`.

use nfua_common_rs::config::{self, FileSig};
use nfua_common_rs::paths;
use serde::Serialize;
use serde_json::Value;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use x11rb::connection::Connection;
use x11rb::protocol::res::{self, ClientIdMask, ClientIdSpec};
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, Window};

pub const ENV_GAMEMODE_STATE: &str = "NFUA_MACROS_GAMEMODE_STATE";

pub const GAME_CLASSES: &[&str] = &[
    "steam_app_",
    "gamescope",
    "cs2",
    "dota2",
    "lutris",
    "heroic",
    "bottles",
    "retroarch",
];

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct WindowInfo {
    pub xid: u32,
    pub wm_class: String,
    pub title: String,
    pub fullscreen: bool,
}

/// Return `$NFUA_MACROS_GAMEMODE_STATE`, else `<runtime_dir>/nfua/gamemode/state.json`.
pub fn gamemode_state_path() -> PathBuf {
    if let Ok(over) = env::var(ENV_GAMEMODE_STATE) {
        if !over.trim().is_empty() {
            return PathBuf::from(over.trim());
        }
    }
    paths::runtime_dir()
        .join("nfua")
        .join("gamemode")
        .join("state.json")
}

/// Single `stat` + JSON read cache for NFUA Game Mode runtime state.
#[derive(Debug, Default)]
pub struct GameModeCache {
    path: Option<PathBuf>,
    sig: Option<FileSig>,
    on: bool,
}

impl GameModeCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_active(&mut self, path: &Path) -> bool {
        let Some(sig) = config::signature(path) else {
            self.path = Some(path.to_path_buf());
            self.sig = None;
            self.on = false;
            return false;
        };
        if self.path.as_deref() == Some(path) && self.sig == Some(sig) {
            return self.on;
        }
        let on = fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|v| v.get("on").and_then(Value::as_bool))
            .unwrap_or(false);
        self.path = Some(path.to_path_buf());
        self.sig = Some(sig);
        self.on = on;
        on
    }
}

/// One-shot stat+read check for NFUA Game Mode.
#[allow(dead_code)]
pub fn read_gamemode_active(path: &Path) -> bool {
    let mut cache = GameModeCache::new();
    cache.is_active(path)
}

/// Always-paused security / authentication / password-manager classes & binaries (non-overridable).
const SENSITIVE_CLASS_TOKENS: &[&str] = &[
    "nfua-polkit-agent",
    "polkit",
    "nfua-cad",
    "nfua-lockscreen",
    "nfua-accounts",
    "pinentry",
    "ssh-askpass",
    "gcr-prompter",
    "keepassxc",
    "keepass",
    "bitwarden",
    "1password",
    "enpass",
    "seahorse",
];

const TERMINAL_CLASS_TOKENS: &[&str] = &[
    "nfua-terminal",
    "xfce4-terminal",
    "gnome-terminal",
    "konsole",
    "alacritty",
    "kitty",
    "wezterm",
    "xterm",
    "urxvt",
    "rxvt",
    "tilix",
    "terminator",
    "foot",
    "lxterminal",
    "mate-terminal",
    "qterminal",
    "st-256color",
];

const SENSITIVE_TERMINAL_CMDS: &[&str] = &[
    "sudo",
    "su",
    "passwd",
    "ssh",
    "pkexec",
    "doas",
    "gpg",
    "ssh-add",
    "ssh-keygen",
    "pinentry",
];

fn has_word_token(haystack: &str, needle: &str) -> bool {
    haystack
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
        .any(|tok| tok == needle || (needle == "pinentry" && tok.starts_with("pinentry")))
}

/// True when `wm_class` or `exe_name` belongs to a terminal emulator.
pub fn is_terminal_window(wm_class: &str, exe_name: Option<&str>) -> bool {
    let cls_low = wm_class.replace('\0', " ").to_ascii_lowercase();
    let exe_low = exe_name
        .map(|s| s.strip_suffix(" (deleted)").unwrap_or(s).to_ascii_lowercase())
        .unwrap_or_default();
    TERMINAL_CLASS_TOKENS
        .iter()
        .any(|&t| cls_low.contains(t) || exe_low == t || exe_low.ends_with(t))
}

/// Mandatory, non-overridable check for sensitive authentication / password / privileged windows.
pub fn is_sensitive_window(
    wm_class: &str,
    title: &str,
    exe_name: Option<&str>,
    child_comms: &[String],
) -> Option<&'static str> {
    let cls_low = wm_class.replace('\0', " ").to_ascii_lowercase();
    let title_low = title.to_ascii_lowercase();
    let exe_low = exe_name
        .map(|s| s.strip_suffix(" (deleted)").unwrap_or(s).to_ascii_lowercase())
        .unwrap_or_default();

    for &tok in SENSITIVE_CLASS_TOKENS {
        if cls_low.contains(tok) || exe_low.contains(tok) {
            return Some(tok);
        }
    }

    if is_terminal_window(wm_class, exe_name) {
        for comm in child_comms {
            let c_low = comm.trim().to_ascii_lowercase();
            for &cmd in SENSITIVE_TERMINAL_CMDS {
                if c_low == cmd || (cmd == "pinentry" && c_low.starts_with("pinentry")) {
                    return Some(cmd);
                }
            }
        }
        for &cmd in SENSITIVE_TERMINAL_CMDS {
            if has_word_token(&title_low, cmd) {
                return Some(cmd);
            }
        }
    }
    None
}

/// Inspect the X11 window owner via `XResQueryClientIds` and gather its executable basename
/// plus descendant process `comm` names (for detecting `sudo`/`su`/`passwd`/`ssh` inside terminals).
pub fn read_window_sensitive_context<C: Connection>(
    conn: &C,
    win: Window,
) -> (Option<String>, Vec<String>) {
    if win == 0 {
        return (None, Vec::new());
    }
    let spec = ClientIdSpec {
        client: win,
        mask: ClientIdMask::LOCAL_CLIENT_PID,
    };
    let pid = res::query_client_ids(conn, &[spec])
        .ok()
        .and_then(|c| c.reply().ok())
        .and_then(|r| {
            r.ids
                .into_iter()
                .find_map(|id| id.value.first().copied().filter(|&p| p > 1))
        });
    let Some(pid) = pid else {
        return (None, Vec::new());
    };
    let exe = fs::read_link(format!("/proc/{pid}/exe"))
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .or_else(|| {
            fs::read_to_string(format!("/proc/{pid}/comm"))
                .ok()
                .map(|s| s.trim().to_string())
        });
    let mut comms = Vec::new();
    collect_descendant_comms(pid, 4, &mut comms);
    (exe, comms)
}

fn collect_descendant_comms(root_pid: u32, max_depth: usize, out: &mut Vec<String>) {
    let mut frontier = vec![root_pid];
    for _ in 0..max_depth {
        if frontier.is_empty() || out.len() >= 64 {
            break;
        }
        let mut next = Vec::new();
        for pid in frontier {
            let Ok(tasks) = fs::read_dir(format!("/proc/{pid}/task")) else {
                continue;
            };
            for task in tasks.flatten() {
                let Ok(children) = fs::read_to_string(task.path().join("children")) else {
                    continue;
                };
                for tok in children.split_whitespace() {
                    if let Ok(cpid) = tok.parse::<u32>() {
                        if let Ok(comm) = fs::read_to_string(format!("/proc/{cpid}/comm")) {
                            let c = comm.trim().to_string();
                            if !c.is_empty() && !out.contains(&c) {
                                out.push(c);
                            }
                        }
                        if next.len() < 32 {
                            next.push(cpid);
                        }
                    }
                }
            }
        }
        frontier = next;
    }
}

/// Return matched game class token if `wm_class` identifies a known game window.
pub fn is_game_window(wm_class: &str, _title: &str) -> Option<&'static str> {
    let low = wm_class.replace('\0', " ").to_ascii_lowercase();
    GAME_CLASSES.iter().copied().find(|&tok| low.contains(tok))
}

/// Return human reason string when macros/snippets must pause (including mandatory
/// non-overridable sensitive-window protection), else `None`.
pub fn pause_reason_with_proc(
    pause_on_gamemode: bool,
    pause_on_fullscreen: bool,
    gamemode_active: bool,
    window: &WindowInfo,
    exe_name: Option<&str>,
    child_comms: &[String],
) -> Option<String> {
    if let Some(hit) = is_sensitive_window(&window.wm_class, &window.title, exe_name, child_comms) {
        return Some(format!("Sensitive window active ({hit})"));
    }
    if pause_on_gamemode && gamemode_active {
        return Some("Game Mode is active".to_string());
    }
    if pause_on_fullscreen && window.fullscreen {
        return Some("Fullscreen window active".to_string());
    }
    if let Some(hit) = is_game_window(&window.wm_class, &window.title) {
        return Some(format!("Game window active ({hit})"));
    }
    None
}

/// Return human reason string when macros/snippets must pause, else `None`.
#[allow(dead_code)]
pub fn pause_reason(
    pause_on_gamemode: bool,
    pause_on_fullscreen: bool,
    gamemode_active: bool,
    window: &WindowInfo,
) -> Option<String> {
    pause_reason_with_proc(
        pause_on_gamemode,
        pause_on_fullscreen,
        gamemode_active,
        window,
        None,
        &[],
    )
}

/// Read `u32` cardinals/atoms/window IDs from an X11 property.
pub fn read_cardinals<C: Connection>(conn: &C, win: Window, prop_atom: u32) -> Vec<u32> {
    let Ok(cookie) = conn.get_property(false, win, prop_atom, AtomEnum::ANY, 0, 4096) else {
        return Vec::new();
    };
    let Ok(reply) = cookie.reply() else {
        return Vec::new();
    };
    if reply.format != 32 {
        return Vec::new();
    }
    reply.value32().map(|it| it.collect()).unwrap_or_default()
}

/// Read a UTF-8 / string X11 property (`WM_CLASS`, `_NET_WM_NAME`, `WM_NAME`), stripping trailing NUL.
pub fn read_text_prop<C: Connection>(conn: &C, win: Window, prop_atom: u32) -> String {
    let Ok(cookie) = conn.get_property(false, win, prop_atom, AtomEnum::ANY, 0, 4096) else {
        return String::new();
    };
    let Ok(reply) = cookie.reply() else {
        return String::new();
    };
    if reply.format != 8 || reply.value.is_empty() {
        return String::new();
    }
    let s = String::from_utf8_lossy(&reply.value);
    s.trim_end_matches('\0').to_string()
}

/// Cached atoms for fast active-window inspection.
pub struct GuardAtoms {
    pub net_active_window: u32,
    pub net_wm_state: u32,
    pub net_wm_state_fullscreen: u32,
    pub wm_class: u32,
    pub net_wm_name: u32,
    pub wm_name: u32,
    pub net_client_list: u32,
}

impl GuardAtoms {
    pub fn intern<C: Connection>(conn: &C) -> Result<Self, String> {
        let get = |name: &[u8]| -> Result<u32, String> {
            Ok(conn
                .intern_atom(false, name)
                .map_err(|e| e.to_string())?
                .reply()
                .map_err(|e| e.to_string())?
                .atom)
        };
        Ok(Self {
            net_active_window: get(b"_NET_ACTIVE_WINDOW")?,
            net_wm_state: get(b"_NET_WM_STATE")?,
            net_wm_state_fullscreen: get(b"_NET_WM_STATE_FULLSCREEN")?,
            wm_class: get(b"WM_CLASS")?,
            net_wm_name: get(b"_NET_WM_NAME")?,
            wm_name: get(b"WM_NAME")?,
            net_client_list: get(b"_NET_CLIENT_LIST")?,
        })
    }

    pub fn read_active_window<C: Connection>(&self, conn: &C, root: Window) -> WindowInfo {
        let act = read_cardinals(conn, root, self.net_active_window);
        let xid = act.first().copied().unwrap_or(0);
        if xid == 0 {
            return WindowInfo::default();
        }
        let states = read_cardinals(conn, xid, self.net_wm_state);
        let fullscreen =
            self.net_wm_state_fullscreen != 0 && states.contains(&self.net_wm_state_fullscreen);
        let wm_class = read_text_prop(conn, xid, self.wm_class);
        let mut title = read_text_prop(conn, xid, self.net_wm_name);
        if title.is_empty() {
            title = read_text_prop(conn, xid, self.wm_name);
        }
        WindowInfo {
            xid,
            wm_class,
            title,
            fullscreen,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sensitive_windows_mandatory_non_overridable_pause() {
        for (cls, title) in [
            ("nfua-polkit-agent", "Authenticate"),
            ("polkit-gnome-authentication-agent-1", "Authenticate"),
            ("nfua-cad", "Security"),
            ("nfua-lockscreen", "Lock"),
            ("nfua-accounts", "User Accounts"),
            ("pinentry-gtk-2", "Passphrase"),
            ("ssh-askpass", "SSH"),
            ("KeePassXC", "vault.kdbx"),
            ("Bitwarden", "Bitwarden"),
            ("xfce4-terminal", "user@host: sudo apt update"),
            ("nfua-terminal", "ssh prod@example"),
            ("alacritty", "passwd"),
        ] {
            let win = WindowInfo {
                xid: 1,
                wm_class: cls.into(),
                title: title.into(),
                fullscreen: false,
            };
            // Even with pause_on_gamemode=false and pause_on_fullscreen=false, MUST pause!
            assert!(
                pause_reason(false, false, false, &win).is_some(),
                "must pause on sensitive window ({cls}, {title})"
            );
        }

        // Terminal running `sudo` / `su` / `passwd` / `ssh` detected via descendant comm
        let term = WindowInfo {
            xid: 2,
            wm_class: "nfua-terminal".into(),
            title: "Terminal".into(),
            fullscreen: false,
        };
        assert!(pause_reason_with_proc(false, false, false, &term, Some("nfua-terminal"), &[]).is_none());
        assert!(pause_reason_with_proc(
            false,
            false,
            false,
            &term,
            Some("nfua-terminal"),
            &["bash".into(), "sudo".into()],
        )
        .is_some());
        assert!(pause_reason_with_proc(
            false,
            false,
            false,
            &term,
            Some("nfua-terminal"),
            &["bash".into(), "ssh".into()],
        )
        .is_some());

        // Normal editor stays unpaused
        let normal = WindowInfo {
            xid: 3,
            wm_class: "nfua-notepad".into(),
            title: "notes.txt".into(),
            fullscreen: false,
        };
        assert!(pause_reason(false, false, false, &normal).is_none());
    }
}
