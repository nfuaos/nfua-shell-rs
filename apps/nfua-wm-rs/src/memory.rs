//! Last normal geometry per window class, kept in `~/.config/nfua/wm/window-memory.json`.

use crate::geom::{clamp_into, Extents, Rect, MAX_DIM};
use nfua_common_rs::{config, paths};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Least recently used entries beyond this are dropped.
pub const MAX_ENTRIES: usize = 128;
const MAX_KEY: usize = 128;
/// A burst of moves and closes is written once, this long after its first change.
const SAVE_DELAY: Duration = Duration::from_millis(750);

pub fn path() -> PathBuf {
    paths::config_dir("wm").unwrap_or_else(|_| PathBuf::from("wm")).join("window-memory.json")
}

/// Normalised `WM_CLASS`, or `None` for windows without a usable one.
///
/// Undecorated windows get their own entry, so a borderless start-up screen never decides the size of
/// the main window that shares its class.
/// `role` (`WM_WINDOW_ROLE`) separates the kinds of window one program opens (a browser window
/// and its pop-ups), so they stop sharing one entry. A role that is new for every window (an id,
/// a time stamp) is left out: it would never be recalled.
pub fn key(instance: &str, class: &str, role: &str, decorated: bool) -> Option<String> {
    let norm = |s: &str| s.trim().chars().filter(|c| !c.is_control()).collect::<String>().to_lowercase();
    let (instance, class, role) = (norm(instance), norm(class), norm(role));
    let mut k = match (instance.as_str(), class.as_str()) {
        ("", "") => return None,
        ("", one) | (one, "") => one.to_string(),
        (i, c) if i == c => i.to_string(),
        (i, c) => format!("{i}.{c}"),
    };
    if !role.is_empty() && !volatile_role(&role) {
        k.push('@');
        k.push_str(&role);
    }
    if !decorated {
        k.push_str("#bare");
    }
    (k.len() <= MAX_KEY).then_some(k)
}

/// The keys to look up, best first: with the role, then without it (the program's other windows).
pub fn lookup_keys(instance: &str, class: &str, role: &str, decorated: bool) -> Vec<String> {
    let mut keys: Vec<String> = [role, ""]
        .iter()
        .filter_map(|r| key(instance, class, r, decorated))
        .collect();
    keys.dedup();
    keys
}

/// A role that differs for every window: a run of at least `MIN_DIGITS` digits (time stamps,
/// counters, process ids) or of at least `MIN_HEX` hex digits with a digit in it (UUIDs, ids).
pub fn volatile_role(role: &str) -> bool {
    const MIN_DIGITS: usize = 5;
    const MIN_HEX: usize = 8;
    let (mut digits, mut hex, mut hex_digit) = (0usize, 0usize, false);
    for c in role.chars() {
        digits = if c.is_ascii_digit() { digits + 1 } else { 0 };
        if c.is_ascii_hexdigit() {
            hex += 1;
            hex_digit |= c.is_ascii_digit();
        } else {
            (hex, hex_digit) = (0, false);
        }
        if digits >= MIN_DIGITS || (hex >= MIN_HEX && hex_digit) {
            return true;
        }
    }
    false
}

/// Smallest side (logical px) of a window whose geometry is remembered or recalled.
pub const MIN_LOGICAL_SIDE: i32 = 200;
/// Entries smaller than this (physical px, any scale) are dropped when the file is read.
const MIN_STORED_SIDE: i32 = 100;

/// Whether `r` is a main-window size worth remembering (both sides at least `min_side`).
pub fn big_enough(r: Rect, min_side: i32) -> bool {
    r.w >= min_side && r.h >= min_side
}

/// Stored geometry: frame origin with the client size, like `Client::float`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Entry {
    rect: Rect,
    used: u64,
}

#[derive(Default)]
struct WriterState {
    pending: Option<(PathBuf, Map<String, Value>)>,
    shutdown: bool,
}

/// Single coalescing background writer so double `fsync(2)` never stalls the WM event loop.
struct BgWriter {
    shared: Arc<(Mutex<WriterState>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for BgWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BgWriter")
            .field("running", &self.thread.is_some())
            .finish()
    }
}

impl BgWriter {
    fn spawn() -> Option<Self> {
        let shared = Arc::new((Mutex::new(WriterState::default()), Condvar::new()));
        let bg = Arc::clone(&shared);
        let thread = thread::Builder::new()
            .name("nfua-wm-memory".into())
            .spawn(move || {
                let (lock, cvar) = &*bg;
                loop {
                    let task = {
                        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                        while guard.pending.is_none() && !guard.shutdown {
                            guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
                        }
                        if let Some(item) = guard.pending.take() {
                            item
                        } else {
                            break;
                        }
                    };
                    if let Err(e) = config::atomic_write_json(&task.0, &task.1) {
                        crate::wm::debug(&format!("window memory: {e}"));
                    }
                }
            })
            .ok()?;
        Some(Self {
            shared,
            thread: Some(thread),
        })
    }

    fn submit(&self, path: PathBuf, file: Map<String, Value>) {
        let (lock, cvar) = &*self.shared;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.pending = Some((path, file));
        cvar.notify_one();
    }

    fn join(&mut self) {
        let (lock, cvar) = &*self.shared;
        {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.shutdown = true;
            cvar.notify_one();
        }
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for BgWriter {
    fn drop(&mut self) {
        self.join();
    }
}

#[derive(Debug, Default)]
pub struct Memory {
    path: PathBuf,
    entries: HashMap<String, Entry>,
    clock: u64,
    save_at: Option<Instant>,
    writer: Option<BgWriter>,
}

impl Memory {
    /// Read the file; anything malformed in it is skipped.
    pub fn load(path: PathBuf) -> Self {
        let mut m = Self { path, ..Self::default() };
        let raw = config::read(&m.path);
        for (k, v) in raw.get("windows").and_then(Value::as_object).into_iter().flatten() {
            // Splash screens and 1x1 helpers stored by older versions are dropped once.
            if let (Some(e), true) = (parse(v), !k.is_empty() && k.len() <= MAX_KEY) {
                if !big_enough(e.rect, MIN_STORED_SIDE) {
                    m.save_at.get_or_insert_with(Instant::now);
                    continue;
                }
                m.clock = m.clock.max(e.used);
                m.entries.insert(k.clone(), e);
            }
        }
        m.trim();
        m
    }

    pub fn get(&self, key: &str) -> Option<Rect> {
        self.entries.get(key).map(|e| e.rect)
    }

    /// The first of `keys` that is remembered.
    pub fn recall(&self, keys: &[String]) -> Option<Rect> {
        keys.iter().find_map(|k| self.get(k))
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn remember(&mut self, key: &str, rect: Rect, now: Instant) {
        if !big_enough(rect, MIN_STORED_SIDE) || self.get(key) == Some(rect) {
            return;
        }
        self.clock = self.clock.saturating_add(1);
        self.entries.insert(key.to_string(), Entry { rect, used: self.clock });
        self.trim();
        self.save_at.get_or_insert(now + SAVE_DELAY);
    }

    fn trim(&mut self) {
        while self.entries.len() > MAX_ENTRIES {
            let oldest = self.entries.iter().min_by_key(|(k, e)| (e.used, (*k).clone())).map(|(k, _)| k.clone());
            let Some(k) = oldest else { return };
            self.entries.remove(&k);
        }
    }

    /// When [`Self::save_if_due`] wants to run.
    pub fn due(&self) -> Option<Instant> {
        self.save_at
    }

    pub fn save_if_due(&mut self, now: Instant) {
        if self.save_at.is_some_and(|t| t <= now) {
            self.flush();
        }
    }

    fn snapshot(&self) -> Map<String, Value> {
        let windows: Map<String, Value> = self
            .entries
            .iter()
            .map(|(k, e)| {
                let r = e.rect;
                (k.clone(), json!({"x": r.x, "y": r.y, "w": r.w, "h": r.h, "used": e.used}))
            })
            .collect();
        Map::from_iter([("windows".to_string(), Value::Object(windows))])
    }

    fn submit_async(&mut self, file: Map<String, Value>) {
        if self.writer.is_none() {
            self.writer = BgWriter::spawn();
        }
        if let Some(ref writer) = self.writer {
            writer.submit(self.path.clone(), file);
        } else if let Err(e) = config::atomic_write_json(&self.path, &file) {
            crate::wm::debug(&format!("window memory: {e}"));
        }
    }

    /// Hand pending changes to the coalescing background writer (non-blocking on the WM loop).
    /// Under `#[cfg(test)]`, writes synchronously so unit tests observe immediate persistence.
    pub fn flush(&mut self) {
        if self.save_at.take().is_none() {
            return;
        }
        let file = self.snapshot();
        #[cfg(test)]
        {
            if let Some(mut w) = self.writer.take() {
                w.submit(self.path.clone(), file);
                w.join();
            } else if let Err(e) = config::atomic_write_json(&self.path, &file) {
                crate::wm::debug(&format!("window memory: {e}"));
            }
        }
        #[cfg(not(test))]
        {
            self.submit_async(file);
        }
    }

    /// Synchronously flush any pending or in-flight write and shut down the background writer.
    pub fn flush_sync(&mut self) {
        let pending = self.save_at.take().is_some();
        if let Some(mut writer) = self.writer.take() {
            if pending {
                writer.submit(self.path.clone(), self.snapshot());
            }
            writer.join();
        } else if pending {
            let file = self.snapshot();
            if let Err(e) = config::atomic_write_json(&self.path, &file) {
                crate::wm::debug(&format!("window memory: {e}"));
            }
        }
    }
}

fn parse(v: &Value) -> Option<Entry> {
    let int = |k: &str| v.get(k)?.as_i64()?.try_into().ok();
    let rect = Rect::new(int("x")?, int("y")?, int("w")?, int("h")?);
    let sane = |n: i32, lo: i32| (lo..=MAX_DIM).contains(&n);
    let ok = sane(rect.x, -MAX_DIM) && sane(rect.y, -MAX_DIM) && sane(rect.w, 1) && sane(rect.h, 1);
    // A hand-edited or corrupt counter must leave room for the clock to keep counting.
    let used = v.get("used").and_then(Value::as_u64).unwrap_or(0).min(u64::from(u32::MAX));
    ok.then_some(Entry { rect, used })
}

/// Make a remembered geometry fit `area`: the whole frame ends up inside, shrunk when it must be.
pub fn fit(saved: Rect, e: Extents, area: Rect) -> Rect {
    let (ow, oh) = e.outer_size(saved.w, saved.h);
    let o = clamp_into(Rect::new(saved.x, saved.y, ow.min(area.w), oh.min(area.h)), area);
    let (w, h) = e.inner_size(o.w, o.h);
    Rect::new(o.x, o.y, w, h)
}

#[cfg(test)]
mod tests {
    use super::*;

    const E: Extents = Extents { left: 2, right: 2, top: 62, bottom: 2 };

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nfua-wm-memory-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn class_names_are_normalised() {
        assert_eq!(key("Editor", "editor", "", true).as_deref(), Some("editor"));
        assert_eq!(key(" page_1 ", "Viewer", "", true).as_deref(), Some("page_1.viewer"));
        assert_eq!(key("", "Viewer\n", "", false).as_deref(), Some("viewer#bare"));
        assert_eq!(key(" ", "", "", true), None);
        // The role tells a program's main window from its pop-ups.
        assert_eq!(key("browser", "Browser", "browser", true).as_deref(), Some("browser@browser"));
        assert_eq!(key("browser", "Browser", " Pop-Up ", false).as_deref(), Some("browser@pop-up#bare"));
        assert_eq!(key(&"x".repeat(500), "", "", true), None);
    }

    #[test]
    fn roles_new_for_every_window_are_left_out_of_the_key() {
        for role in [
            "terminal-window-5b7c2a1e-0c39-4b6a-9b1a-3e2f1d0c9b8a",
            "5B7C2A1E",
            "term-1733829142",
            "dialog_20261209",
            "win-0x3a00007",
            "w4f2a9c1d7",
        ] {
            assert!(volatile_role(role), "{role}");
            assert_eq!(key("term", "Term", role, true).as_deref(), Some("term"), "{role}");
        }
        for role in ["browser", "pop-up", "MainWindow#1", "image-window-12", "preferences", "3pane", "deadbeef", "2048"] {
            assert!(!volatile_role(role), "{role}");
        }
        assert_eq!(key("img", "Img", "image-window-12", true).as_deref(), Some("img@image-window-12"));
    }

    #[test]
    fn a_role_without_an_entry_of_its_own_falls_back_to_the_program() {
        let dir = scratch("fallback");
        let mut m = Memory::load(dir.join("window-memory.json"));
        let main = Rect::new(100, 100, 1200, 800);
        let popup = Rect::new(300, 300, 500, 400);
        m.remember(&key("browser", "Browser", "", true).unwrap(), main, Instant::now());
        assert_eq!(lookup_keys("browser", "Browser", "pop-up", true), ["browser@pop-up", "browser"]);
        assert_eq!(lookup_keys("browser", "Browser", "", true), ["browser"]);
        assert_eq!(m.recall(&lookup_keys("browser", "Browser", "pop-up", true)), Some(main), "fallback");
        m.remember(&key("browser", "Browser", "pop-up", true).unwrap(), popup, Instant::now());
        assert_eq!(m.recall(&lookup_keys("browser", "Browser", "pop-up", true)), Some(popup), "own entry first");
        assert_eq!(m.recall(&lookup_keys("browser", "Browser", "", true)), Some(main));
        assert_eq!(m.recall(&lookup_keys("other", "Other", "pop-up", true)), None);
        // Volatile roles share the program's entry instead of filling the list.
        for i in 0..200 {
            let role = format!("term-{}", 1_733_829_142 + i);
            m.remember(&key("term", "Term", &role, true).unwrap(), Rect::new(i, 0, 640, 480), Instant::now());
        }
        assert_eq!(m.len(), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn survives_a_restart_and_is_written_late_and_once() {
        let dir = scratch("roundtrip");
        let file = dir.join("window-memory.json");
        let t0 = Instant::now();
        let mut m = Memory::load(file.clone());
        assert!(m.is_empty() && m.due().is_none());
        m.remember("editor", Rect::new(100, 200, 800, 600), t0);
        let due = m.due().unwrap();
        m.remember("editor", Rect::new(-50, 210, 810, 610), t0 + Duration::from_millis(300));
        assert_eq!(m.due(), Some(due), "a steady stream of changes cannot postpone the write for ever");
        m.save_if_due(t0);
        assert!(!file.exists(), "debounced");
        m.save_if_due(due);
        assert!(m.due().is_none());
        let mut again = Memory::load(file);
        assert_eq!(again.get("editor"), Some(Rect::new(-50, 210, 810, 610)));
        again.remember("editor", Rect::new(-50, 210, 810, 610), t0);
        assert!(again.due().is_none(), "nothing changed, nothing to write");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn bounded_and_the_oldest_go_first() {
        let dir = scratch("bound");
        let file = dir.join("window-memory.json");
        let mut m = Memory::load(file.clone());
        for i in 0..MAX_ENTRIES as i32 + 40 {
            m.remember(&format!("app{i}"), Rect::new(i, 0, 300, 300), Instant::now());
        }
        assert_eq!(m.len(), MAX_ENTRIES);
        assert!(m.get("app39").is_none() && m.get("app40").is_some());
        m.flush();
        assert_eq!(Memory::load(file).len(), MAX_ENTRIES);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn damaged_files_are_survived() {
        let dir = scratch("broken");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("window-memory.json");
        std::fs::write(&file, "{ nope").unwrap();
        assert!(Memory::load(file.clone()).is_empty());
        let text = r#"{"windows":{"a":{"x":1,"y":2,"w":0,"h":5},"b":{"x":1,"y":2,"w":99999999999,"h":5},
            "c":7,"d":{"x":1,"y":2,"w":300,"h":400}}}"#;
        std::fs::write(&file, text).unwrap();
        let m = Memory::load(file);
        assert_eq!((m.len(), m.get("d")), (1, Some(Rect::new(1, 2, 300, 400))));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn tiny_entries_from_older_versions_are_dropped_on_load() {
        let dir = std::env::temp_dir().join(format!("nfua-wm-mem-purge-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join("window-memory.json");
        std::fs::write(
            &file,
            r#"{"windows": {"launcher_helper#bare": {"x": 124, "y": 124, "w": 1, "h": 1, "used": 3},
                "launcher#bare": {"x": 0, "y": 0, "w": 480, "h": 76, "used": 4},
                "editor": {"x": 10, "y": 20, "w": 1200, "h": 800, "used": 5}}}"#,
        )
        .unwrap();
        let m = Memory::load(file.clone());
        assert_eq!(m.len(), 1);
        assert_eq!(m.get("editor"), Some(Rect::new(10, 20, 1200, 800)));
        assert!(m.due().is_some(), "the cleaned file is written back");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remembered_geometry_is_clamped_into_the_workarea() {
        let wa = Rect::new(1920, 0, 1920, 1040);
        let inside = |r: Rect| {
            let (w, h) = E.outer_size(r.w, r.h);
            Rect::new(r.x, r.y, w, h).overlap(wa) == i64::from(w) * i64::from(h)
        };
        let keep = Rect::new(2000, 100, 800, 600);
        assert_eq!(fit(keep, E, wa), keep);
        assert_eq!(fit(Rect::new(3700, 900, 800, 600), E, wa), Rect::new(3036, 376, 800, 600));
        for r in [
            Rect::new(-5000, -5000, 300, 200), Rect::new(9000, 9000, 300, 200),
            Rect::new(1900, -40, 5000, 5000), Rect::new(3839, 1039, 1916, 976),
        ] {
            assert!(inside(fit(r, E, wa)), "{r:?}");
        }
    }

    #[test]
    fn a_huge_use_counter_in_the_file_cannot_overflow_the_clock() {
        let dir = scratch("clock");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("m.json");
        let text = r#"{"windows":{"a":{"x":1,"y":2,"w":300,"h":400,"used":18446744073709551615}}}"#;
        std::fs::write(&file, text).unwrap();
        let mut m = Memory::load(file);
        assert_eq!(m.get("a"), Some(Rect::new(1, 2, 300, 400)));
        m.remember("b", Rect::new(5, 5, 500, 500), Instant::now());
        m.remember("c", Rect::new(6, 6, 600, 600), Instant::now());
        assert_eq!(m.len(), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn truncated_and_wrong_typed_files_load_empty() {
        let dir = scratch("junk");
        std::fs::create_dir_all(&dir).unwrap();
        for (i, text) in ["", "{", "[]", "null", r#"{"windows":[]}"#, r#"{"windows":{"a":"x"}}"#]
            .iter()
            .enumerate()
        {
            let file = dir.join(format!("{i}.json"));
            std::fs::write(&file, text).unwrap();
            assert!(Memory::load(file).is_empty(), "{text:?}");
        }
        std::fs::write(dir.join("bin.json"), [0xff, 0xfe, 0x00, 0x7b]).unwrap();
        assert!(Memory::load(dir.join("bin.json")).is_empty());
        assert!(Memory::load(dir.join("missing").join("m.json")).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn background_writer_coalesces_and_flushes_cleanly() {
        let dir = scratch("bg-writer");
        let file = dir.join("window-memory.json");
        let t0 = Instant::now();
        let mut m = Memory::load(file.clone());
        m.remember("editor", Rect::new(10, 20, 800, 600), t0);
        let snap1 = m.snapshot();
        m.submit_async(snap1);
        m.remember("editor", Rect::new(30, 40, 900, 700), t0 + Duration::from_millis(50));
        m.flush_sync();
        assert!(m.due().is_none());
        let reloaded = Memory::load(file);
        assert_eq!(reloaded.get("editor"), Some(Rect::new(30, 40, 900, 700)));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
