//! Last normal geometry per window class, kept in `~/.config/nfua/wm/window-memory.json`.

use crate::geom::{clamp_into, Extents, Rect, MAX_DIM};
use nfua_common_rs::{config, paths};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::PathBuf;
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
pub fn key(instance: &str, class: &str, decorated: bool) -> Option<String> {
    let norm = |s: &str| s.trim().chars().filter(|c| !c.is_control()).collect::<String>().to_lowercase();
    let (instance, class) = (norm(instance), norm(class));
    let mut k = match (instance.as_str(), class.as_str()) {
        ("", "") => return None,
        ("", one) | (one, "") => one.to_string(),
        (i, c) if i == c => i.to_string(),
        (i, c) => format!("{i}.{c}"),
    };
    if !decorated {
        k.push_str("#bare");
    }
    (k.len() <= MAX_KEY).then_some(k)
}

/// Stored geometry: frame origin with the client size, like `Client::float`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Entry {
    rect: Rect,
    used: u64,
}

#[derive(Debug, Default)]
pub struct Memory {
    path: PathBuf,
    entries: HashMap<String, Entry>,
    clock: u64,
    save_at: Option<Instant>,
}

impl Memory {
    /// Read the file; anything malformed in it is skipped.
    pub fn load(path: PathBuf) -> Self {
        let mut m = Self { path, ..Self::default() };
        let raw = config::read(&m.path);
        for (k, v) in raw.get("windows").and_then(Value::as_object).into_iter().flatten() {
            if let (Some(e), true) = (parse(v), !k.is_empty() && k.len() <= MAX_KEY) {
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

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn remember(&mut self, key: &str, rect: Rect, now: Instant) {
        if rect.w < 1 || rect.h < 1 || self.get(key) == Some(rect) {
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

    /// Write pending changes now.
    pub fn flush(&mut self) {
        if self.save_at.take().is_none() {
            return;
        }
        let windows: Map<String, Value> = self
            .entries
            .iter()
            .map(|(k, e)| {
                let r = e.rect;
                (k.clone(), json!({"x": r.x, "y": r.y, "w": r.w, "h": r.h, "used": e.used}))
            })
            .collect();
        let file = Map::from_iter([("windows".to_string(), Value::Object(windows))]);
        if let Err(e) = config::atomic_write_json(&self.path, &file) {
            crate::wm::debug(&format!("window memory: {e}"));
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
        assert_eq!(key("Editor", "editor", true).as_deref(), Some("editor"));
        assert_eq!(key(" page_1 ", "Viewer", true).as_deref(), Some("page_1.viewer"));
        assert_eq!(key("", "Viewer\n", false).as_deref(), Some("viewer#bare"));
        assert_eq!(key(" ", "", true), None);
        assert_eq!(key(&"x".repeat(500), "", true), None);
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
            m.remember(&format!("app{i}"), Rect::new(i, 0, 10, 10), Instant::now());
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
            "c":7,"d":{"x":1,"y":2,"w":3,"h":4}}}"#;
        std::fs::write(&file, text).unwrap();
        let m = Memory::load(file);
        assert_eq!((m.len(), m.get("d")), (1, Some(Rect::new(1, 2, 3, 4))));
        std::fs::remove_dir_all(dir).unwrap();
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
        let text = r#"{"windows":{"a":{"x":1,"y":2,"w":30,"h":40,"used":18446744073709551615}}}"#;
        std::fs::write(&file, text).unwrap();
        let mut m = Memory::load(file);
        assert_eq!(m.get("a"), Some(Rect::new(1, 2, 30, 40)));
        m.remember("b", Rect::new(5, 5, 50, 50), Instant::now());
        m.remember("c", Rect::new(6, 6, 60, 60), Instant::now());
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
}
