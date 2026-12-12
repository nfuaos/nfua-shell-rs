//! Shortcuts of the own session: `~/.config/nfua/session/hotkeys.json`, served by `nfua-sessiond`.
//!
//! The rest of the program knows shortcuts as settings paths (`/commands/custom/<accel>`). This module
//! presents the hotkey list in that form and turns writes back into list changes, so plans, undo,
//! backups and profiles work the same in both worlds and no foreign settings service is started.

use crate::readers::ENV_XFCONF;
use nfua_common_rs::ipc::{self, AskResult};
use nfua_common_rs::session;
use nfua_session_rs::config::{hotkeys_file, socket_path};
use nfua_session_rs::hotkeys::{self, Accel, Hotkey};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

const CUSTOM: &str = "/commands/custom/";
const DEFAULT: &str = "/commands/default/";

/// Whether the own session looks after the shortcuts. The test override for the old store wins.
pub fn active() -> bool {
    match std::env::var(ENV_XFCONF).unwrap_or_default().to_ascii_lowercase().as_str() {
        "session" => true,
        "query" | "files" => false,
        _ => hotkeys_file().exists() || session::sessiond_running(),
    }
}

/// The list in use, read exactly as `nfua-sessiond` reads it: the file, or the built-in one while
/// there is no file or the file holds an empty list (`[]`). Showing `[]` as "no hotkeys" here
/// while the session grabs the built-in ones would make the window lie about live keys. A broken
/// file reads as the defaults the session falls back to; [`notices`] says why.
fn load(file: &Path) -> Result<Vec<Hotkey>, String> {
    Ok(hotkeys::read_for_use(file, Path::new(hotkeys::SKEL_HOTKEYS)).list)
}

/// Problems with the hotkey list for the `errors` of the inventory: a broken file in use, or a
/// broken one that was replaced by the defaults and is kept as `hotkeys.json.bad`. Each one is
/// ready to show, `hotkeys: ` prefix included.
pub fn notices() -> Vec<String> {
    notices_at(&hotkeys_file(), Path::new(hotkeys::SKEL_HOTKEYS))
}

fn notices_at(file: &Path, skel: &Path) -> Vec<String> {
    hotkeys::hotkey_notices(file, skel).into_iter().map(|n| format!("hotkeys: {n}")).collect()
}

/// The list as settings paths. A switched off hotkey shows as an empty command.
fn as_values(list: &[Hotkey]) -> BTreeMap<String, String> {
    let defaults = hotkeys::default_hotkeys();
    let mut out: BTreeMap<String, String> =
        defaults.into_iter().map(|h| (format!("{DEFAULT}{}", h.accel), h.command)).collect();
    out.extend(list.iter().map(|h| {
        (format!("{CUSTOM}{}", h.accel), if h.enabled { h.command.clone() } else { String::new() })
    }));
    // The own list replaces the built-in one. Window keys have no list at all.
    for group in crate::store::GROUP_ROOTS {
        out.insert(format!("{group}/override"), "true".into());
    }
    out
}

/// Change the list as a write to `path` would. `Ok(false)`: nothing this session stores.
fn edit(list: &mut Vec<Hotkey>, path: &str, value: Option<&str>) -> Result<bool, String> {
    let Some(accel) = path.strip_prefix(CUSTOM) else {
        return match value {
            Some(v) if path.starts_with("/xfwm4/custom/") && !path.ends_with("/override") && !v.is_empty() => {
                Err("the window keys are built into the window manager of this session".into())
            }
            _ => Ok(false),
        };
    };
    if accel == "override" || accel.ends_with("/startup-notify") {
        return Ok(false);
    }
    let combo = Accel::parse(accel);
    let at = list.iter().position(|h| h.accel == accel).or_else(|| {
        let c = combo.as_ref().ok()?;
        list.iter().position(|h| Accel::parse(&h.accel).is_ok_and(|o| o.same_combo(c)))
    });
    match (at, value) {
        (Some(i), None) => {
            if combo.as_ref().is_ok_and(Accel::is_security_chord) && !session::cad_rebind_allowed()
            {
                return Err(crate::plan::cad_notice());
            }
            list.remove(i);
        }
        (None, None) => return Ok(false),
        (Some(i), Some("")) if !combo.as_ref().is_ok_and(Accel::is_security_chord) || session::cad_rebind_allowed() => {
            list[i].enabled = false;
        }
        (_, Some(v)) => {
            let combo = combo?;
            if combo.is_security_chord() && !hotkeys::is_security_command(v) && !session::cad_rebind_allowed() {
                return Err(crate::plan::cad_notice());
            }
            let new = Hotkey::new(accel, v, "");
            let new = Hotkey { enabled: !v.is_empty(), ..new };
            if new.enabled {
                hotkeys::split_command(v)?;
            }
            match at {
                Some(i) => {
                    list[i] = Hotkey { comment: std::mem::take(&mut list[i].comment), raw: list[i].raw, ..new };
                }
                None => list.push(new),
            }
        }
    }
    Ok(true)
}

/// Write one change and let the running session take it over. A list it refuses is put back.
fn write(file: &Path, sock: &Path, path: &str, value: Option<&str>) -> Result<(), String> {
    // A change on top of a broken file starts from the defaults; the broken file is kept aside
    // as hotkeys.json.bad instead of being overwritten.
    let skel = Path::new(hotkeys::SKEL_HOTKEYS);
    if hotkeys::read_for_use(file, skel).problem.is_some() {
        hotkeys::recover_broken(file, skel);
    }
    let old = std::fs::read_to_string(file).ok();
    let mut list = load(file)?;
    if !edit(&mut list, path, value)? {
        return Ok(());
    }
    hotkeys::save_hotkeys(file, &list)?;
    match ipc::ask(sock, "RELOAD-HOTKEYS", Duration::from_secs(3)) {
        AskResult::Reply(r) if r.starts_with("ERR") => {
            crate::store::write_file(file, old.as_deref())?;
            let _ = ipc::ask(sock, "RELOAD-HOTKEYS", Duration::from_secs(3));
            Err(format!("the session refused the hotkeys: {}", r[3..].trim()))
        }
        // Without a running session, or a slow one, the file is read later.
        _ => Ok(()),
    }
}

pub fn all() -> Result<BTreeMap<String, String>, String> {
    load(&hotkeys_file()).map(|l| as_values(&l))
}

pub fn get(path: &str) -> Option<String> {
    all().ok()?.remove(path)
}

pub fn set(path: &str, value: Option<&str>) -> Result<(), String> {
    write(&hotkeys_file(), &socket_path(), path, value)
}

/// Where the shortcuts come from, for the list of sources.
pub fn origin() -> String {
    hotkeys_file().to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use nfua_common_rs::ipc::LineServer;

    fn cmd(v: &BTreeMap<String, String>, accel: &str) -> Option<String> {
        v.get(&format!("{CUSTOM}{accel}")).cloned()
    }

    #[test]
    fn list_and_paths_mirror_each_other() {
        let mut list = vec![Hotkey::new("<Alt>k", "prog-a --x", "mine"), Hotkey::new("<Super>r", "run", "")];
        list[1].enabled = false;
        let v = as_values(&list);
        assert_eq!(cmd(&v, "<Alt>k").as_deref(), Some("prog-a --x"));
        assert_eq!(cmd(&v, "<Super>r").as_deref(), Some(""), "switched off");
        assert_eq!(v["/commands/custom/override"], "true");
        assert!(v.keys().any(|k| k.starts_with(DEFAULT)), "restoring the defaults needs them");

        // The same keys written another way are the same entry; its note survives.
        assert!(edit(&mut list, "/commands/custom/<Alt>K", Some("prog-b")).unwrap());
        assert_eq!((list.len(), list[0].command.as_str(), list[0].comment.as_str()), (2, "prog-b", "mine"));
        // Off keeps the command, a new command switches it on again, removing removes.
        assert!(edit(&mut list, "/commands/custom/<Alt>K", Some("")).unwrap());
        assert_eq!((list[0].enabled, list[0].command.as_str()), (false, "prog-b"));
        assert!(edit(&mut list, "/commands/custom/<Alt>K", Some("prog-c")).unwrap());
        assert!(list[0].enabled);
        assert!(edit(&mut list, "/commands/custom/<Alt>K", None).unwrap());
        assert!(!edit(&mut list, "/commands/custom/<Alt>K", None).unwrap());
        assert_eq!(list.len(), 1);

        // Ctrl+Alt+Del only ever opens the security screen, unless root released it.
        let free = session::cad_rebind_allowed();
        for (accel, v) in [("<Primary><Alt>Delete", "prog"), ("<Control><Mod1>KP_Delete", "prog")] {
            let mut l = vec![Hotkey::new(accel, "nfua-cad --show", "")];
            let path = format!("{CUSTOM}{accel}");
            assert_eq!(edit(&mut l, &path, Some(v)).is_ok(), free, "{accel}");
            assert_eq!(edit(&mut l, &path, Some("")).is_ok(), free, "{accel} off");
            assert_eq!(edit(&mut l, &path, None).is_ok(), free, "{accel} remove");
            assert!(edit(&mut l, &path, Some("/usr/bin/nfua-cad --show")).unwrap());
        }

        // The note about fullscreen programs survives a new command.
        let mut l = vec![Hotkey { raw: true, ..Hotkey::new("F9", "a", "") }];
        assert!(edit(&mut l, "/commands/custom/F9", Some("b")).unwrap());
        assert!(l[0].raw && l[0].command == "b");

        assert!(edit(&mut list, "/commands/custom/<Alt>j", Some("bad \"quote")).is_err());
        assert!(edit(&mut list, "/commands/custom/<Alt>nokey", Some("x")).is_err());
        assert!(edit(&mut list, "/xfwm4/custom/<Alt>F4", Some("close_window_key")).is_err());
        for (p, v) in [("/xfwm4/custom/override", Some("true")), ("/xfwm4/custom/<Alt>F4", None)] {
            assert!(!edit(&mut list, p, v).unwrap());
        }
        assert_eq!(list.len(), 1);
    }

    #[test]
    fn empty_list_reads_like_the_session_reads_it() {
        let dir = std::env::temp_dir().join(format!("nfua-kb-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("hotkeys.json");
        let defaults = hotkeys::default_hotkeys();
        assert_eq!(load(&file).unwrap(), defaults, "no file");
        std::fs::write(&file, "[]").unwrap();
        assert_eq!(load(&file).unwrap(), hotkeys::effective_hotkeys(Some(Vec::new())), "[] as the session reads it");
        // A broken file shows the defaults the session falls back to, and says so.
        std::fs::write(&file, "not json").unwrap();
        let fallback = hotkeys::fallback_hotkeys(Path::new(hotkeys::SKEL_HOTKEYS));
        assert_eq!(load(&file).unwrap(), fallback);
        let notes = notices_at(&file, &dir.join("no-skel"));
        assert!(notes.len() == 1 && notes[0].starts_with("hotkeys: ") && notes[0].contains("is broken"), "{notes:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_truncated_file_lists_every_default_and_an_edit_keeps_the_broken_copy() {
        let dir = std::env::temp_dir().join(format!("nfua-kb-trunc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (file, sock) = (dir.join("hotkeys.json"), dir.join("no-such.sock"));
        let good = serde_json::to_vec_pretty(&hotkeys::default_hotkeys()).unwrap();
        let mut broken = good[..180].to_vec();
        broken.extend([0xde, 0xad, 0xbe, 0xef, 0x00, 0xff]);
        std::fs::write(&file, &broken).unwrap();

        let v = as_values(&load(&file).unwrap());
        let live = v.keys().filter(|k| k.starts_with(CUSTOM) && !k.ends_with("/override")).count();
        assert!(live > 30, "{live} hotkeys listed");
        assert_eq!(cmd(&v, "<Alt>z").as_deref(), Some("nfua-capture-ctl menu"));

        write(&file, &sock, "/commands/custom/<Alt><Shift>k", Some("nfua-calc")).unwrap();
        assert_eq!(std::fs::read(hotkeys::bad_copy_path(&file)).unwrap(), broken);
        let list = hotkeys::load_hotkeys(&file).unwrap().unwrap();
        let fallback = hotkeys::fallback_hotkeys(Path::new(hotkeys::SKEL_HOTKEYS));
        assert_eq!(list.len(), fallback.len() + 1);
        let notes = notices_at(&file, &dir.join("no-skel"));
        assert!(notes.len() == 1 && notes[0].contains("hotkeys.json.bad"), "{notes:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Both notices (a broken file in use, a kept `.bad` copy) carry the `hotkeys: ` prefix exactly
    /// once, and the inventory adds nothing to them (the Beta 9.0 gate saw `hotkeys: hotkeys:`).
    #[test]
    fn every_notice_says_hotkeys_exactly_once() {
        let dir = std::env::temp_dir().join(format!("nfua-kb-prefix-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("hotkeys.json");
        std::fs::write(&file, "{\"broken\": [1,").unwrap();
        std::fs::write(hotkeys::bad_copy_path(&file), "{\"broken\": [1,").unwrap();
        let notes = notices_at(&file, &dir.join("no-skel"));
        assert_eq!(notes.len(), 2, "{notes:?}");
        for msg in &notes {
            assert!(msg.starts_with("hotkeys: "), "{msg}");
            assert!(!msg.contains("hotkeys: hotkeys:"), "{msg}");
            assert_eq!(msg.matches("hotkeys: ").count(), 1, "{msg}");
        }
        let readers = include_str!("readers.rs");
        let call = readers.find("session_keys::notices()").expect("the inventory reads the notices");
        let line = &readers[call..readers[call..].find('\n').map_or(readers.len(), |e| call + e)];
        assert!(!line.contains("format!"), "the inventory must not prefix the notices again: {line}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn writes_reach_the_file_and_the_running_session() {
        let dir = std::env::temp_dir().join(format!("nfua-kb-session-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (file, sock) = (dir.join("hotkeys.json"), dir.join("s.sock"));

        // Nothing there yet: the built-in list is the start, and no session has to run.
        write(&file, &sock, "/commands/custom/<Alt>k", Some("prog")).unwrap();
        let n = hotkeys::default_hotkeys().len();
        assert_eq!(hotkeys::load_hotkeys(&file).unwrap().unwrap().len(), n + 1);

        let serve = |reply: &'static str, asks: usize| {
            let mut s = LineServer::bind(&sock).unwrap().unwrap();
            std::thread::spawn(move || {
                let mut lines = Vec::new();
                let end = std::time::Instant::now() + Duration::from_secs(5);
                while lines.len() < asks && std::time::Instant::now() < end {
                    s.poll_once(|l, _| {
                        lines.push(l.to_string());
                        Some(reply.to_string())
                    });
                    std::thread::sleep(Duration::from_millis(2));
                }
                lines
            })
        };
        let t = serve("OK 3 hotkeys", 1);
        write(&file, &sock, "/commands/custom/<Alt>k", None).unwrap();
        assert_eq!(t.join().unwrap(), ["RELOAD-HOTKEYS"]);
        let before = std::fs::read_to_string(&file).unwrap();
        let t = serve("ERR no", 2);
        assert!(write(&file, &sock, "/commands/custom/<Alt>k", Some("prog")).unwrap_err().contains("no"));
        assert_eq!(t.join().unwrap().len(), 2);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), before, "put back");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
