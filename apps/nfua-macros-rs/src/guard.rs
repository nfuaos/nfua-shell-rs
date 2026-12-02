//! Game-safe active window & NFUA Game Mode guard (zero forks, zero busctl calls).
//!
//! 1:1 parity with `nfua_macros/guard.py`.

use nfua_common_rs::config::{self, FileSig};
use serde::Serialize;
use serde_json::Value;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use x11rb::connection::Connection;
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

/// Return `$NFUA_MACROS_GAMEMODE_STATE`, else `$XDG_RUNTIME_DIR/nfua/gamemode/state.json`.
pub fn gamemode_state_path() -> PathBuf {
    if let Ok(over) = env::var(ENV_GAMEMODE_STATE) {
        if !over.trim().is_empty() {
            return PathBuf::from(over.trim());
        }
    }
    let rt = env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    rt.join("nfua").join("gamemode").join("state.json")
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

/// Return matched game class token if `wm_class` identifies a known game window.
pub fn is_game_window(wm_class: &str, _title: &str) -> Option<&'static str> {
    let low = wm_class.replace('\0', " ").to_ascii_lowercase();
    GAME_CLASSES.iter().copied().find(|&tok| low.contains(tok))
}

/// Return human reason string when macros/snippets must pause, else `None`.
pub fn pause_reason(
    pause_on_gamemode: bool,
    pause_on_fullscreen: bool,
    gamemode_active: bool,
    window: &WindowInfo,
) -> Option<String> {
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
