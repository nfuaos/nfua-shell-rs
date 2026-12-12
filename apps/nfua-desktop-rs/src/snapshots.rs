//! Saved desktop icon layouts (`~/.config/nfua/desktop/layouts/*.json`).
//!
//! Matches the exact JSON schema of `nfua-desktop`:
//! `{ version: 1, time, screen, cols, rows, count, pos: { id: [col, row] }, reason, name? }`.
//!
//! Automatic snapshots are deduplicated against the newest snapshot (when on the same screen key)
//! and pruned to keep the newest 20 automatic snapshots while never deleting named snapshots
//! (`*-named.json` or any snapshot carrying a non-empty `name`).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use nfua_common_rs::config;
use nfua_common_rs::i18n;
use serde_json::{json, Map, Value};

use crate::layout::Layout;

const KEEP_AUTO: usize = 20;
const MAX_BYTES: u64 = 4 * 1024 * 1024;
const MAX_CELLS: f64 = 10_000.0;
const MAX_TEXT: usize = 200;
const MAX_TIME: f64 = 32_503_680_000.0;

#[derive(Debug, Clone)]
pub struct LayoutSnapshot {
    pub path: PathBuf,
    pub time: f64,
    pub name: Option<String>,
    pub reason: String,
    pub screen: String,
    pub cols: i32,
    pub rows: i32,
    pub count: usize,
    pub pos: HashMap<String, (f64, f64)>,
}

fn layouts_dir(cfg_dir: &Path) -> PathBuf {
    cfg_dir.join("layouts")
}

fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

fn clean_text(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    cleaned.trim().chars().take(MAX_TEXT).collect()
}

fn now_unix_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn format_stamp_local(now_secs: f64) -> String {
    let clamped = if now_secs.is_finite() && now_secs >= 0.0 {
        now_secs
    } else {
        0.0
    };
    let secs = clamped.floor() as libc::time_t;
    let millis = ((clamped.fract() * 1000.0).floor() as u32) % 1000;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let ok = unsafe { !libc::localtime_r(&secs, &mut tm).is_null() };
    if ok {
        format!(
            "{:04}{:02}{:02}-{:02}{:02}{:02}-{:03}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec,
            millis,
        )
    } else {
        format!("{secs:014}-{millis:03}")
    }
}

fn positions_equal(a: &HashMap<String, (f64, f64)>, b: &HashMap<String, (f64, f64)>) -> bool {
    if a.len() != b.len() {
        return false;
    }
    for (k, &(ax, ay)) in a {
        let Some(&(bx, by)) = b.get(k) else {
            return false;
        };
        if (round4(ax) - round4(bx)).abs() > 1e-6 || (round4(ay) - round4(by)).abs() > 1e-6 {
            return false;
        }
    }
    true
}

fn parse_snapshot_file(path: &Path) -> Option<LayoutSnapshot> {
    let meta = fs::metadata(path).ok()?;
    if meta.len() > MAX_BYTES {
        return None;
    }
    let raw = fs::read_to_string(path).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let obj = val.as_object()?;
    let pos_obj = obj.get("pos")?.as_object()?;

    let mut pos = HashMap::new();
    let mut max_x: f64 = 0.0;
    let mut max_y: f64 = 0.0;
    for (k, v) in pos_obj {
        if k.is_empty() {
            continue;
        }
        let Some(arr) = v.as_array() else {
            continue;
        };
        if arr.len() != 2 {
            continue;
        }
        let (Some(x), Some(y)) = (arr[0].as_f64(), arr[1].as_f64()) else {
            continue;
        };
        if x.is_finite() && y.is_finite() && (0.0..MAX_CELLS).contains(&x) && (0.0..MAX_CELLS).contains(&y) {
            max_x = max_x.max(x);
            max_y = max_y.max(y);
            pos.insert(k.clone(), (x, y));
        }
    }
    if pos.is_empty() {
        return None;
    }

    let time = obj
        .get("time")
        .and_then(Value::as_f64)
        .filter(|t| t.is_finite() && (0.0..MAX_TIME).contains(t))
        .unwrap_or(0.0);

    let parse_dim = |key: &str, fallback_max: f64| -> i32 {
        obj.get(key)
            .and_then(Value::as_f64)
            .filter(|n| n.is_finite() && (1.0..=MAX_CELLS).contains(n) && (*n - n.trunc()).abs() < 1e-9)
            .map(|n| n as i32)
            .unwrap_or_else(|| (fallback_max.floor() as i32 + 1).max(1))
    };
    let cols = parse_dim("cols", max_x);
    let rows = parse_dim("rows", max_y);

    let screen = obj
        .get("screen")
        .and_then(Value::as_str)
        .map(clean_text)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("{cols}x{rows}"));

    let reason = obj
        .get("reason")
        .and_then(Value::as_str)
        .map(clean_text)
        .unwrap_or_default();

    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .map(clean_text)
        .filter(|s| !s.is_empty());

    let count = pos.len();
    Some(LayoutSnapshot {
        path: path.to_path_buf(),
        time,
        name,
        reason,
        screen,
        cols,
        rows,
        count,
        pos,
    })
}

fn is_named_snapshot(snap: &LayoutSnapshot) -> bool {
    if snap.name.is_some() {
        return true;
    }
    snap.path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.ends_with("-named.json"))
}

fn prune_auto_snapshots(cfg_dir: &Path) {
    let snaps = list_snapshots(cfg_dir);
    let mut auto_seen = 0usize;
    for snap in snaps {
        if is_named_snapshot(&snap) {
            continue;
        }
        auto_seen += 1;
        if auto_seen > KEEP_AUTO {
            let _ = fs::remove_file(&snap.path);
        }
    }
}

/// Write an atomic layout snapshot in `<cfg_dir>/layouts/<YYYYMMDD-HHMMSS-mmm>-<named|auto>.json`.
///
/// Skips writing if `name` is `None` and the newest snapshot has identical `screen` and `pos`.
/// Prunes automatic snapshots to keep the newest 20 (never deletes named / `*-named.json`).
pub fn take_snapshot(
    cfg_dir: &Path,
    screen_key: &str,
    cols: i32,
    rows: i32,
    pos: &HashMap<String, (f64, f64)>,
    reason: &str,
    name: Option<&str>,
) -> Option<PathBuf> {
    take_snapshot_at(cfg_dir, screen_key, cols, rows, pos, reason, name, now_unix_secs())
}

#[allow(clippy::too_many_arguments)]
fn take_snapshot_at(
    cfg_dir: &Path,
    screen_key: &str,
    cols: i32,
    rows: i32,
    pos: &HashMap<String, (f64, f64)>,
    reason: &str,
    name: Option<&str>,
    now: f64,
) -> Option<PathBuf> {
    let mut places: HashMap<String, (f64, f64)> = HashMap::new();
    for (id, &(gx, gy)) in pos {
        if !id.is_empty()
            && gx.is_finite()
            && gy.is_finite()
            && (0.0..MAX_CELLS).contains(&gx)
            && (0.0..MAX_CELLS).contains(&gy)
        {
            places.insert(id.clone(), (round4(gx), round4(gy)));
        }
    }
    if places.is_empty() {
        return None;
    }

    let clean_name = name.map(clean_text).filter(|s| !s.is_empty());
    let clean_reason = clean_text(reason);
    let clean_screen = clean_text(screen_key);

    if clean_name.is_none() {
        let existing = list_snapshots(cfg_dir);
        if let Some(newest) = existing.first() {
            if newest.screen == clean_screen && positions_equal(&newest.pos, &places) {
                return None;
            }
        }
    }

    let mut pos_keys: Vec<&String> = places.keys().collect();
    pos_keys.sort();
    let mut pos_map = Map::new();
    for k in pos_keys {
        let (gx, gy) = places[k];
        pos_map.insert(k.clone(), json!([gx, gy]));
    }

    let mut snap = Map::new();
    snap.insert("version".into(), json!(1));
    snap.insert("time".into(), json!(now));
    snap.insert("screen".into(), json!(clean_screen));
    snap.insert("cols".into(), json!(cols.max(1)));
    snap.insert("rows".into(), json!(rows.max(1)));
    snap.insert("count".into(), json!(places.len()));
    snap.insert("pos".into(), Value::Object(pos_map));
    snap.insert("reason".into(), json!(clean_reason));
    if let Some(ref n) = clean_name {
        snap.insert("name".into(), json!(n));
    }

    let dir = layouts_dir(cfg_dir);
    let stamp = format_stamp_local(now);
    let kind = if clean_name.is_some() { "named" } else { "auto" };
    let mut path = dir.join(format!("{stamp}-{kind}.json"));
    let mut suffix = 1u32;
    while path.exists() {
        path = dir.join(format!("{stamp}-{kind}-{suffix}.json"));
        suffix += 1;
    }

    config::atomic_write_json(&path, &snap).ok()?;
    prune_auto_snapshots(cfg_dir);
    Some(path)
}

/// List all valid saved layout snapshots under `<cfg_dir>/layouts/`, sorted newest-first.
pub fn list_snapshots(cfg_dir: &Path) -> Vec<LayoutSnapshot> {
    let dir = layouts_dir(cfg_dir);
    let Ok(rd) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let p = entry.path();
        if p.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        if let Some(snap) = parse_snapshot_file(&p) {
            out.push(snap);
        }
    }
    out.sort_by(|a, b| {
        b.time
            .total_cmp(&a.time)
            .then_with(|| b.path.file_name().cmp(&a.path.file_name()))
    });
    out
}

/// Restore a saved snapshot onto `layout`, scaling/clamping if grid dimensions changed
/// and placing any live icons absent from the snapshot into free cells.
///
/// Returns `(placed_from_snap, missing_from_live, scaled)`.
pub fn restore_snapshot(
    snap: &LayoutSnapshot,
    layout: &mut Layout,
    live_ids: &[String],
) -> (usize, usize, bool) {
    let sc = snap.cols.max(1);
    let sr = snap.rows.max(1);
    let cols = layout.cols.max(1);
    let rows = layout.rows.max(1);
    let scaled = (sc, sr) != (cols, rows);

    let mut places: HashMap<String, (f64, f64)> = HashMap::with_capacity(snap.pos.len());
    for (id, &(sx, sy)) in &snap.pos {
        let (mut gx, mut gy) = (sx, sy);
        if scaled {
            if sc > 1 {
                gx = gx * (cols - 1) as f64 / (sc - 1).max(1) as f64;
            }
            if sr > 1 {
                gy = gy * (rows - 1) as f64 / (sr - 1).max(1) as f64;
            }
            gx = gx.round();
            gy = gy.round();
        }
        places.insert(
            id.clone(),
            (
                gx.clamp(0.0, (cols - 1) as f64),
                gy.clamp(0.0, (rows - 1) as f64),
            ),
        );
    }

    let mut taken: HashSet<(i32, i32)> = HashSet::new();
    let mut placed = 0usize;

    for id in live_ids {
        if let Some(&(mut gx, mut gy)) = places.get(id) {
            let mut slot = layout.slot_at(gx, gy);
            if taken.contains(&slot) {
                slot = layout.nearest_free(&taken, (gx, gy));
                gx = slot.0 as f64;
                gy = slot.1 as f64;
            }
            taken.insert(layout.slot_at(gx, gy));
            layout.set_pos(id, gx, gy);
            placed += 1;
        }
    }

    for id in live_ids {
        if !places.contains_key(id) {
            let slot = layout.first_free(&taken, (0, 0));
            taken.insert(slot);
            layout.set_pos(id, slot.0 as f64, slot.1 as f64);
        }
    }

    let live_set: HashSet<&str> = live_ids.iter().map(String::as_str).collect();
    let missing = places.keys().filter(|k| !live_set.contains(k.as_str())).count();
    layout.take_changed();
    (placed, missing, scaled)
}

/// Format a snapshot label for the `View > Restore icon layout` submenu.
pub fn menu_label(snap: &LayoutSnapshot) -> String {
    let base = if let Some(ref n) = snap.name {
        format!("★ {n}")
    } else if !snap.reason.is_empty() {
        snap.reason.clone()
    } else {
        i18n::tr("Saved layout").to_string()
    };
    let word = if snap.count == 1 {
        i18n::tr_dyn("icon")
    } else {
        i18n::tr_dyn("icons")
    };
    format!("{base} ({} {word})", snap.count)
}

/// Display title of a snapshot (name if set, else reason, else "Saved layout").
pub fn title(snap: &LayoutSnapshot) -> String {
    if let Some(ref n) = snap.name {
        if !n.is_empty() {
            return n.clone();
        }
    }
    if !snap.reason.is_empty() {
        return snap.reason.clone();
    }
    i18n::tr("Saved layout").to_string()
}

/// Format snapshot timestamp as `YYYY-MM-DD HH:MM` in local time.
pub fn format_time_short(time_secs: f64) -> String {
    let secs = if time_secs.is_finite() && time_secs >= 0.0 {
        time_secs.floor() as libc::time_t
    } else {
        0
    };
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let ok = unsafe { !libc::localtime_r(&secs, &mut tm).is_null() };
    if ok {
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
        )
    } else {
        "1970-01-01 00:00".to_string()
    }
}

/// Rename a saved layout snapshot on disk (and promote `*-auto.json` to `*-named.json` so it is
/// never pruned). Returns `true` on success.
pub fn rename_snapshot(snap: &mut LayoutSnapshot, new_name: &str) -> bool {
    let clean = clean_text(new_name);
    let Ok(raw) = fs::read_to_string(&snap.path) else {
        return false;
    };
    let Ok(Value::Object(mut map)) = serde_json::from_str::<Value>(&raw) else {
        return false;
    };
    if clean.is_empty() {
        map.remove("name");
        snap.name = None;
    } else {
        map.insert("name".into(), json!(clean));
        snap.name = Some(clean.clone());
    }

    // Promote *-auto.json to *-named.json when naming a snapshot
    let mut target_path = snap.path.clone();
    if snap.name.is_some() {
        if let Some(fname) = snap.path.file_name().and_then(|s| s.to_str()) {
            if fname.ends_with("-auto.json") {
                let promoted = fname.replacen("-auto.json", "-named.json", 1);
                if let Some(parent) = snap.path.parent() {
                    let cand = parent.join(promoted);
                    if !cand.exists() {
                        target_path = cand;
                    }
                }
            }
        }
    }

    if config::atomic_write_json(&target_path, &map).is_err() {
        return false;
    }
    if target_path != snap.path {
        let _ = fs::remove_file(&snap.path);
        snap.path = target_path;
    }
    true
}

/// Delete a saved layout snapshot file from disk. Returns `true` if removed.
pub fn delete_snapshot(snap: &LayoutSnapshot) -> bool {
    fs::remove_file(&snap.path).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_pos(items: &[(&str, f64, f64)]) -> HashMap<String, (f64, f64)> {
        items
            .iter()
            .map(|&(k, x, y)| (k.to_string(), (x, y)))
            .collect()
    }

    #[test]
    fn test_snapshot_take_dedup_list_and_prune() {
        let _g = crate::LocaleTestGuard::set("en");
        let dir = PathBuf::from(format!("/tmp/nfua-desktop-test-snaps-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let p1 = mk_pos(&[("::pc", 0.0, 0.0), ("a.txt", 1.0, 2.0)]);
        // 1. Named snapshot is always written
        let named = take_snapshot_at(&dir, "25x10@76x101", 25, 10, &p1, "Saved", Some("My work"), 1_700_000_000.0)
            .expect("named snapshot written");
        assert!(named.file_name().unwrap().to_str().unwrap().ends_with("-named.json"));

        // 2. Auto snapshot with identical pos & screen is skipped
        let dup = take_snapshot_at(&dir, "25x10@76x101", 25, 10, &p1, "Before Sort", None, 1_700_000_010.0);
        assert!(dup.is_none(), "duplicate auto snapshot should be skipped");

        // 3. Create 25 distinct auto snapshots -> pruned to 20 autos + 1 named = 21 total
        for i in 0..25u32 {
            let p = mk_pos(&[("::pc", 0.0, 0.0), ("a.txt", (i % 10) as f64, (i / 10) as f64 + 1.0)]);
            let res = take_snapshot_at(
                &dir,
                "25x10@76x101",
                25,
                10,
                &p,
                &format!("Auto {i}"),
                None,
                1_700_000_100.0 + f64::from(i) * 10.0,
            );
            assert!(res.is_some());
        }
        let snaps = list_snapshots(&dir);
        assert_eq!(snaps.len(), 21, "expected 20 auto + 1 named");
        assert!(snaps.iter().any(|s| s.name.as_deref() == Some("My work")));
        assert!(snaps[0].time >= snaps[1].time);
        assert_eq!(snaps[0].reason, "Auto 24");

        let named_snap = snaps.iter().find(|s| s.name.is_some()).unwrap();
        assert_eq!(menu_label(named_snap), "★ My work (2 icons)");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_restore_snapshot_clamps_and_keeps_new_icons_free() {
        let snap = LayoutSnapshot {
            path: PathBuf::from("test.json"),
            time: 100.0,
            name: Some("Big screen".into()),
            reason: "Saved".into(),
            screen: "20x10@76x101".into(),
            cols: 20,
            rows: 10,
            count: 2,
            pos: mk_pos(&[("::pc", 0.0, 0.0), ("corner.txt", 19.0, 9.0)]),
        };
        let mut lay = Layout::new(10, 5, None);
        let live: Vec<String> = vec!["::pc".into(), "corner.txt".into(), "brand_new.txt".into()];
        lay.live = live.clone();

        let (placed, missing, scaled) = restore_snapshot(&snap, &mut lay, &live);
        assert_eq!(placed, 2);
        assert_eq!(missing, 0);
        assert!(scaled);
        assert_eq!(lay.pos["::pc"], (0.0, 0.0));
        assert_eq!(lay.pos["corner.txt"], (9.0, 4.0));
        // New icon must not collide with ::pc at (0, 0)
        assert_ne!(lay.pos["brand_new.txt"], (0.0, 0.0));
        assert_ne!(lay.pos["brand_new.txt"], (9.0, 4.0));
    }
}
