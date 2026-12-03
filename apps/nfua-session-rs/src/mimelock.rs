//! Keeps locked default applications: when something else overwrites them in `mimeapps.list`, they are
//! put back.
//!
//! NFUA Settings writes the lock (`default-apps-lock.json`) and changes it before it changes a default
//! itself, so the user's own choices never look like a hijack. Runs on inotify events only, after a short
//! pause that lets an installer finish.

use std::collections::{HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use nfua_common_rs::config as store;
use nfua_common_rs::paths::{self, XdgKind};
use serde_json::{Map, Value};

const SETTLE: Duration = Duration::from_millis(1000);
const SIGN_IN: Duration = Duration::from_secs(3);
/// A program that fights back gets answered this many times per [`CALM`], then once per `CALM`.
const BURST: usize = 5;
const CALM: Duration = Duration::from_secs(60);
const SECTION: &str = "[Default Applications]";

pub fn lock_file() -> PathBuf {
    paths::xdg_base(XdgKind::Config).join(paths::ROOT).join("settings/default-apps-lock.json")
}

pub fn mimeapps_file() -> PathBuf {
    paths::xdg_base(XdgKind::Config).join("mimeapps.list")
}

fn enabled(lock: &Map<String, Value>) -> bool {
    lock.get("enabled").and_then(Value::as_bool) == Some(true)
}

fn first(apps: &str) -> &str {
    apps.split(';').map(str::trim).find(|a| !a.is_empty()).unwrap_or("")
}

/// Put the locked defaults back into `text`. Only the lines of overwritten types change; every other
/// line stays as it is, byte for byte. Types whose application is gone are left alone. Returns the new
/// text and the types restored, `None` when all is well.
pub fn restore(text: &str, locked: &Map<String, Value>, installed: &dyn Fn(&str) -> bool) -> Option<(String, Vec<String>)> {
    let wanted = |mime: &str| locked.get(mime).and_then(Value::as_str).filter(|a| installed(first(a)));
    let mut lines: Vec<String> = Vec::new();
    let mut restored: Vec<String> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    let mut inside = false;
    // Where missing types go: behind the last entry of the section.
    let mut end = None;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            inside = t == SECTION;
            if inside {
                end = Some(lines.len() + 1);
            }
        } else if inside && !t.is_empty() {
            end = Some(lines.len() + 1);
            if let Some((mime, now)) = t.split_once('=').filter(|_| !t.starts_with('#')) {
                let mime = mime.trim();
                seen.insert(mime);
                if let Some(app) = wanted(mime).filter(|a| first(a) != first(now)) {
                    lines.push(format!("{mime}={app}"));
                    if !restored.iter().any(|m| m == mime) {
                        restored.push(mime.to_string());
                    }
                    continue;
                }
            }
        }
        lines.push(line.to_string());
    }
    let missing: Vec<&String> = locked.keys().filter(|m| !seen.contains(m.as_str()) && wanted(m).is_some()).collect();
    if !missing.is_empty() {
        let at = end.unwrap_or_else(|| {
            if lines.last().is_some_and(|l| !l.trim().is_empty()) {
                lines.push(String::new());
            }
            lines.push(SECTION.to_string());
            lines.len()
        });
        let new = missing.iter().map(|m| format!("{m}={}", wanted(m).unwrap_or_default()));
        lines.splice(at..at, new.collect::<Vec<_>>());
        restored.extend(missing.into_iter().cloned());
    }
    if restored.is_empty() {
        return None;
    }
    Some((lines.join("\n") + "\n", restored))
}

/// Folders with `applications` in them.
fn data_dirs() -> Vec<PathBuf> {
    let list = std::env::var("XDG_DATA_DIRS").unwrap_or_default();
    let list = if list.is_empty() { "/usr/local/share:/usr/share" } else { &list };
    let own = paths::xdg_base(XdgKind::Data);
    let mut dirs = vec![own.join("flatpak/exports/share"), own];
    dirs.extend(list.split(':').filter(|d| !d.is_empty()).map(PathBuf::from));
    dirs.extend(["/var/lib/flatpak/exports/share", "/var/lib/snapd/desktop"].map(PathBuf::from));
    dirs
}

/// Whether the desktop file `id` exists. A `-` in an id may stand for a folder.
fn installed_in(dirs: &[PathBuf], id: &str) -> bool {
    if !id.ends_with(".desktop") || id.contains('/') {
        return false;
    }
    dirs.iter().map(|d| d.join("applications")).any(|d| {
        d.join(id).is_file() || id.match_indices('-').any(|(i, _)| d.join(&id[..i]).join(&id[i + 1..]).is_file())
    })
}

/// What a check did.
#[derive(Debug, PartialEq, Eq)]
pub struct Restored {
    pub types: Vec<String>,
    /// Tell the user: the first time in this session, if wanted.
    pub notify: bool,
}

#[derive(Debug, Default)]
pub struct MimeLock {
    due: Option<Instant>,
    recent: VecDeque<Instant>,
    told: bool,
}

impl MimeLock {
    /// The session starts: something may have happened before. The notification server gets time to
    /// start.
    pub fn start(&mut self, now: Instant) {
        if enabled(&store::read(&lock_file())) {
            self.due = Some(now + SIGN_IN);
        }
    }

    /// One of the two files changed. Without a lock the daemon keeps sleeping.
    pub fn touched(&mut self, now: Instant) {
        if enabled(&store::read(&lock_file())) {
            self.schedule(now);
        }
    }

    fn schedule(&mut self, now: Instant) {
        if self.due.is_some() {
            return;
        }
        while self.recent.front().is_some_and(|t| now.duration_since(*t) >= CALM) {
            self.recent.pop_front();
        }
        let calm = self.recent.back().filter(|_| self.recent.len() >= BURST).map(|t| *t + CALM);
        self.due = Some(calm.unwrap_or(now + SETTLE));
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.due
    }

    /// Check and repair once the pause is over.
    pub fn tick(&mut self, now: Instant) -> Result<Option<Restored>, String> {
        if self.due.is_none_or(|t| now < t) {
            return Ok(None);
        }
        self.due = None;
        let dirs = data_dirs();
        self.check(&lock_file(), &mimeapps_file(), &|id| installed_in(&dirs, id), now)
    }

    fn check(
        &mut self,
        lock: &Path,
        list: &Path,
        installed: &dyn Fn(&str) -> bool,
        now: Instant,
    ) -> Result<Option<Restored>, String> {
        let lock = store::read_checked(lock)?;
        if !enabled(&lock) {
            return Ok(None);
        }
        let Some(locked) = lock.get("associations").and_then(Value::as_object) else {
            return Ok(None);
        };
        let text = match fs::read_to_string(list) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(format!("{}: {e}", list.display())),
        };
        let Some((text, types)) = restore(&text, locked, installed) else {
            return Ok(None);
        };
        store::atomic_write_text(list, &text).map_err(|e| format!("{}: {e}", list.display()))?;
        self.recent.push_back(now);
        let notify = !self.told && lock.get("notify").and_then(Value::as_bool).unwrap_or(true);
        self.told |= notify;
        Ok(Some(Restored { types, notify }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn locked() -> Map<String, Value> {
        json!({"text/html": "browser.desktop", "image/png": "viewer.desktop;second.desktop", "application/pdf": "gone.desktop"})
            .as_object()
            .unwrap()
            .clone()
    }

    fn there(id: &str) -> bool {
        id != "gone.desktop"
    }

    #[test]
    fn only_overwritten_lines_change() {
        let text = "# mine\n[Added Associations]\ntext/html=evil.desktop;\n\n[Default Applications]\n\
                    text/html=evil.desktop\nx-scheme-handler/new = new.desktop\nimage/png=viewer.desktop\n\
                    application/pdf=other.desktop\n\n[Removed Associations]\ntext/html=old.desktop\n";
        let (now, types) = restore(text, &locked(), &there).unwrap();
        assert_eq!(now, text.replace("[Default Applications]\ntext/html=evil", "[Default Applications]\ntext/html=browser"));
        assert_eq!(types, ["text/html"]);
        assert!(restore(&now, &locked(), &there).is_none(), "nothing left to do");
    }

    #[test]
    fn missing_entries_return_to_their_section() {
        let text = "[Default Applications]\ntext/plain=edit.desktop\n\n[Added Associations]\na/b=c.desktop\n";
        let (now, types) = restore(text, &locked(), &there).unwrap();
        assert_eq!(types.len(), 2);
        let (section, rest) = now.split_once("\n\n").unwrap();
        assert!(section.starts_with("[Default Applications]\ntext/plain=edit.desktop\n"));
        assert!(section.contains("text/html=browser.desktop") && section.contains("image/png=viewer.desktop;second.desktop"));
        assert_eq!(rest, "[Added Associations]\na/b=c.desktop\n");
        assert!(restore(&now, &locked(), &there).is_none());
        for empty in ["", "[Added Associations]\na/b=c.desktop\n", "[Default Applications]"] {
            let (now, _) = restore(empty, &locked(), &there).unwrap();
            assert!(now.starts_with(empty) && now.contains("[Default Applications]\n"), "{now}");
            assert!(restore(&now, &locked(), &there).is_none(), "{now}");
        }
    }

    #[test]
    fn every_copy_of_an_overwritten_type_is_fixed() {
        let text = "[Default Applications]\ntext/html=a.desktop\nimage/png=viewer.desktop\ntext/html=b.desktop\n";
        let (now, types) = restore(text, &locked(), &there).unwrap();
        assert_eq!(now.matches("text/html=browser.desktop\n").count(), 2);
        assert_eq!(types, ["text/html"]);
    }

    #[test]
    fn desktop_files_are_found_in_folders_too() {
        let base = std::env::temp_dir().join(format!("nfua-mimelock-ids-{}", std::process::id()));
        fs::create_dir_all(base.join("applications/kde")).unwrap();
        fs::write(base.join("applications/a-b.desktop"), "").unwrap();
        fs::write(base.join("applications/kde/c.desktop"), "").unwrap();
        let dirs = [base.clone()];
        for (id, want) in [("a-b.desktop", true), ("kde-c.desktop", true), ("c.desktop", false), ("../a-b.desktop", false), ("", false)] {
            assert_eq!(installed_in(&dirs, id), want, "{id:?}");
        }
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn checks_wait_notify_once_and_calm_down() {
        let base = std::env::temp_dir().join(format!("nfua-mimelock-{}", std::process::id()));
        fs::create_dir_all(&base).unwrap();
        let (lock, list) = (base.join("lock.json"), base.join("mimeapps.list"));
        let hijacked = "[Default Applications]\ntext/html=evil.desktop\nimage/png=viewer.desktop\n";
        fs::write(&list, hijacked).unwrap();
        let mut m = MimeLock::default();
        let t = Instant::now();
        // No lock, off, broken: the file is left alone.
        assert_eq!(m.check(&lock, &list, &there, t), Ok(None));
        let write = |on: bool| fs::write(&lock, json!({"enabled": on, "associations": locked()}).to_string()).unwrap();
        write(false);
        assert_eq!(m.check(&lock, &list, &there, t), Ok(None));
        fs::write(&lock, "{").unwrap();
        assert!(m.check(&lock, &list, &there, t).is_err());
        assert_eq!(fs::read_to_string(&list).unwrap(), hijacked);

        write(true);
        for round in 0..BURST {
            fs::write(&list, hijacked).unwrap();
            m.due = None;
            m.schedule(t);
            m.schedule(t + SETTLE / 2);
            assert_eq!(m.deadline(), Some(t + SETTLE), "{round}");
            let r = m.check(&lock, &list, &there, t).unwrap().unwrap();
            assert_eq!((r.types, r.notify), (vec!["text/html".to_string()], round == 0));
            assert_eq!(m.check(&lock, &list, &there, t), Ok(None), "our own write is no hijack");
        }
        m.due = None;
        m.schedule(t);
        assert_eq!(m.deadline(), Some(t + CALM), "somebody fights back");
        m.due = None;
        m.schedule(t + CALM);
        assert_eq!(m.deadline(), Some(t + CALM + SETTLE));
        assert_eq!(m.tick(t), Ok(None), "not due");
        fs::remove_dir_all(&base).unwrap();
    }
}
