//! Desktop icon grid layout & persistence (`positions.json`) — exact 1:1 port of `layout.py`.
//!
//! Positions are kept in grid cells `(col, row)` counted from the top left.
//! Layouts are stored per grid geometry key (`"{cols}x{rows}@{cw}x{ch}"`) so temporary
//! resolution changes never scramble the user's normal icon arrangement.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use nfua_common_rs::config;
use serde_json::{json, Map, Value};

pub const SPECIAL_ORDER: &[&str] = &["::pc", "::home", "::network", "::trash"];
const STALE_MAX: usize = 400;
const KEEP_LAYOUTS: usize = 12;

fn fmt_grid_num(v: f64) -> String {
    if (v - v.round()).abs() < 1e-6 {
        format!("{}", v.round() as i64)
    } else {
        format!("{v}")
    }
}

pub fn layout_key(cols: i32, rows: i32, cw: f64, ch: f64) -> String {
    format!("{cols}x{rows}@{}x{}", fmt_grid_num(cw), fmt_grid_num(ch))
}

#[derive(Debug, Clone)]
pub struct Layout {
    pub key: String,
    pub fresh: bool,
    pub cols: i32,
    pub rows: i32,
    pub pos: HashMap<String, (f64, f64)>,
    pub pos_order: Vec<String>,
    pub live: Vec<String>,
    hints: HashMap<String, (f64, f64, Instant)>,
    next_spot: Option<(f64, f64, Instant, usize)>,
    changed: bool,
}

impl Layout {
    pub fn new(cols: i32, rows: i32, initial: Option<&HashMap<String, (f64, f64)>>) -> Self {
        let mut pos = HashMap::new();
        let mut pos_order = Vec::new();
        if let Some(m) = initial {
            for (k, &v) in m {
                pos.insert(k.clone(), v);
                pos_order.push(k.clone());
            }
        }
        Self {
            key: String::new(),
            fresh: true,
            cols: cols.max(1),
            rows: rows.max(1),
            pos,
            pos_order,
            live: Vec::new(),
            hints: HashMap::new(),
            next_spot: None,
            changed: false,
        }
    }

    pub fn clamp(&self, gx: f64, gy: f64) -> (f64, f64) {
        (
            gx.clamp(0.0, (self.cols - 1) as f64),
            gy.clamp(0.0, (self.rows - 1) as f64),
        )
    }

    pub fn slot_at(&self, gx: f64, gy: f64) -> (i32, i32) {
        let c = (gx + 0.5).floor() as i32;
        let r = (gy + 0.5).floor() as i32;
        (c.clamp(0, self.cols - 1), r.clamp(0, self.rows - 1))
    }

    pub fn slot(&self, ident: &str) -> (i32, i32) {
        let (gx, gy) = self.pos.get(ident).copied().unwrap_or((0.0, 0.0));
        self.slot_at(gx, gy)
    }

    pub fn taken(&self, skip: &HashSet<String>) -> HashSet<(i32, i32)> {
        self.live
            .iter()
            .filter(|id| self.pos.contains_key(*id) && !skip.contains(*id))
            .map(|id| self.slot(id))
            .collect()
    }

    pub fn first_free(&self, taken: &HashSet<(i32, i32)>, start: (i32, i32)) -> (i32, i32) {
        let (c0, r0) = start;
        for c in c0..self.cols {
            let rs = if c == c0 { r0 } else { 0 };
            for r in rs..self.rows {
                if !taken.contains(&(c, r)) {
                    return (c, r);
                }
            }
        }
        for c in 0..=c0.min(self.cols - 1) {
            for r in 0..self.rows {
                if !taken.contains(&(c, r)) {
                    return (c, r);
                }
            }
        }
        (self.cols - 1, self.rows - 1)
    }

    pub fn nearest_free(&self, taken: &HashSet<(i32, i32)>, want: (f64, f64)) -> (i32, i32) {
        let (wx, wy) = want;
        let mut best: Option<(i32, i32)> = None;
        let mut best_d = f64::INFINITY;
        for c in 0..self.cols {
            for r in 0..self.rows {
                if taken.contains(&(c, r)) {
                    continue;
                }
                let dx = c as f64 - wx;
                let dy = r as f64 - wy;
                let d = dx * dx + dy * dy;
                if best.is_none() || d < best_d - 1e-9 {
                    best = Some((c, r));
                    best_d = d;
                }
            }
        }
        best.unwrap_or((self.cols - 1, self.rows - 1))
    }

    pub fn set_pos(&mut self, ident: &str, gx: f64, gy: f64) {
        let new_p = self.clamp(gx, gy);
        if self.pos.get(ident).copied() != Some(new_p) {
            self.pos_order.retain(|k| k != ident);
            self.pos_order.push(ident.to_string());
            self.pos.insert(ident.to_string(), new_p);
            self.changed = true;
        }
    }

    pub fn take_changed(&mut self) -> bool {
        let c = self.changed;
        self.changed = false;
        c
    }

    pub fn hint(&mut self, ident: &str, gx: f64, gy: f64, seconds: u64) {
        self.hints.insert(
            ident.to_string(),
            (gx, gy, Instant::now() + Duration::from_secs(seconds)),
        );
    }

    pub fn hint_next(&mut self, gx: f64, gy: f64, count: usize, seconds: u64) {
        self.next_spot = Some((
            gx,
            gy,
            Instant::now() + Duration::from_secs(seconds),
            count.max(1),
        ));
    }

    pub fn sync(&mut self, ids: &[String]) -> bool {
        let now = Instant::now();
        let old_live: HashSet<String> = self.live.iter().cloned().collect();
        self.live = ids.to_vec();
        self.hints.retain(|_, v| v.2 > now);
        if let Some((_, _, exp, _)) = self.next_spot {
            if exp <= now {
                self.next_spot = None;
            }
        }

        let mut taken: HashSet<(i32, i32)> = self
            .live
            .iter()
            .filter(|id| old_live.contains(*id) && self.pos.contains_key(*id))
            .map(|id| self.slot(id))
            .collect();

        let mut new_ids: Vec<String> = self
            .live
            .iter()
            .filter(|id| !(old_live.contains(*id) && self.pos.contains_key(*id)))
            .cloned()
            .collect();

        let put = |lay: &mut Layout, taken: &mut HashSet<(i32, i32)>, id: &str, gx: f64, gy: f64| {
            let (cgx, cgy) = lay.clamp(gx, gy);
            let whole = (cgx - cgx.round()).abs() < 1e-6 && (cgy - cgy.round()).abs() < 1e-6;
            if !whole && !taken.contains(&lay.slot_at(cgx, cgy)) {
                lay.set_pos(id, cgx, cgy);
            } else {
                let (c, r) = lay.nearest_free(taken, (cgx, cgy));
                lay.set_pos(id, c as f64, r as f64);
            }
            taken.insert(lay.slot(id));
        };

        // 1. Explicit hints (dropped / created / renamed)
        let mut rest = Vec::new();
        for id in new_ids {
            if let Some((hx, hy, _)) = self.hints.remove(&id) {
                put(self, &mut taken, &id, hx, hy);
            } else {
                rest.push(id);
            }
        }
        new_ids = rest;
        rest = Vec::new();

        // 2. Remembered place if free
        for id in new_ids {
            if let Some(&(px, py)) = self.pos.get(&id) {
                let sl = self.slot_at(px, py);
                if !taken.contains(&sl) {
                    self.set_pos(&id, px, py);
                    taken.insert(self.slot(&id));
                    continue;
                }
            }
            rest.push(id);
        }

        // 3. Near remembered place / next_spot / first free cell
        for id in rest {
            if let Some(&(px, py)) = self.pos.get(&id) {
                put(self, &mut taken, &id, px, py);
            } else if let Some((gx, gy, exp, count)) = self.next_spot {
                self.next_spot = if count > 1 {
                    Some((gx, gy, exp, count - 1))
                } else {
                    None
                };
                put(self, &mut taken, &id, gx, gy);
            } else {
                let (c, r) = self.first_free(&taken, (0, 0));
                self.set_pos(&id, c as f64, r as f64);
                taken.insert(self.slot(&id));
            }
        }

        self.prune();
        self.take_changed()
    }

    fn prune(&mut self) {
        let live: HashSet<&str> = self.live.iter().map(|s| s.as_str()).collect();
        let stale: Vec<String> = self
            .pos_order
            .iter()
            .filter(|k| !live.contains(k.as_str()))
            .cloned()
            .collect();
        if stale.len() > STALE_MAX {
            let drop_n = stale.len() - STALE_MAX;
            for k in stale.into_iter().take(drop_n) {
                self.pos.remove(&k);
                self.pos_order.retain(|x| x != &k);
                self.changed = true;
            }
        }
    }

    pub fn rename(&mut self, old: &str, new_id: &str) -> bool {
        if old == new_id {
            return false;
        }
        if self.live.iter().any(|x| x == new_id) && self.pos.contains_key(new_id) {
            self.pos.remove(old);
            self.pos_order.retain(|k| k != old);
            return false;
        }
        if let Some((gx, gy)) = self.pos.remove(old) {
            self.pos_order.retain(|k| k != old && k != new_id);
            self.pos_order.push(new_id.to_string());
            self.pos.insert(new_id.to_string(), (gx, gy));
            let mut next_live = Vec::with_capacity(self.live.len());
            for item in &self.live {
                if item == old {
                    next_live.push(new_id.to_string());
                } else if item != new_id {
                    next_live.push(item.clone());
                }
            }
            self.live = next_live;
            self.changed = true;
            return true;
        }
        false
    }

    pub fn move_ids(&mut self, ids: &[String], dx: f64, dy: f64, align: bool) -> bool {
        let valid: Vec<String> = ids
            .iter()
            .filter(|id| self.pos.contains_key(*id) && self.live.contains(*id))
            .cloned()
            .collect();
        if valid.is_empty() {
            return false;
        }
        if !align {
            for id in &valid {
                let (gx, gy) = self.pos[id];
                self.set_pos(id, gx + dx, gy + dy);
            }
            return self.take_changed();
        }
        let skip: HashSet<String> = valid.iter().cloned().collect();
        let mut taken = self.taken(&skip);
        let want: HashMap<String, (f64, f64)> = valid
            .iter()
            .map(|id| {
                let (gx, gy) = self.pos[id];
                (id.clone(), self.clamp(gx + dx, gy + dy))
            })
            .collect();
        let mut order: Vec<(usize, String)> = valid.into_iter().enumerate().collect();
        order.sort_by(|(ia, a), (ib, b)| {
            let wa = want[a];
            let wb = want[b];
            let da = (wa.0 - wa.0.round()).abs() + (wa.1 - wa.1.round()).abs();
            let db = (wb.0 - wb.0.round()).abs() + (wb.1 - wb.1.round()).abs();
            da.partial_cmp(&db)
                .unwrap_or(Ordering::Equal)
                .then_with(|| ia.cmp(ib))
        });
        for (_, id) in order {
            let w = want[&id];
            let mut s = self.slot_at(w.0, w.1);
            if taken.contains(&s) {
                s = self.nearest_free(&taken, w);
            }
            taken.insert(s);
            self.set_pos(&id, s.0 as f64, s.1 as f64);
        }
        self.take_changed()
    }

    #[allow(dead_code)]
    pub fn place(&mut self, ident: &str, gx: f64, gy: f64, align: bool) -> bool {
        if !self.pos.contains_key(ident) {
            self.pos.insert(ident.to_string(), (0.0, 0.0));
            self.pos_order.push(ident.to_string());
        }
        if !self.live.iter().any(|x| x == ident) {
            self.live.push(ident.to_string());
        }
        let (ox, oy) = self.pos[ident];
        self.move_ids(&[ident.to_string()], gx - ox, gy - oy, align)
    }

    pub fn arrange(&mut self, ordered: &[String]) -> bool {
        let mut c = 0i32;
        let mut r = 0i32;
        for id in ordered {
            self.set_pos(id, c as f64, r as f64);
            r += 1;
            if r >= self.rows {
                r = 0;
                c = (c + 1).min(self.cols - 1);
            }
        }
        self.take_changed()
    }

    pub fn order(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .live
            .iter()
            .filter(|id| self.pos.contains_key(*id))
            .cloned()
            .collect();
        ids.sort_by(|a, b| {
            let sa = self.slot(a);
            let sb = self.slot(b);
            let pa = self.pos[a];
            let pb = self.pos[b];
            sa.0.cmp(&sb.0)
                .then_with(|| pa.1.partial_cmp(&pb.1).unwrap_or(Ordering::Equal))
                .then_with(|| pa.0.partial_cmp(&pb.0).unwrap_or(Ordering::Equal))
        });
        ids
    }

    pub fn index_at(&self, gx: f64, gy: f64) -> usize {
        let (c, r) = self.slot_at(gx, gy);
        ((c * self.rows + r).max(0) as usize).min(self.live.len())
    }

    pub fn reinsert(&mut self, ids: &[String], index: usize) -> bool {
        let live_set: HashSet<&str> = self.live.iter().map(|s| s.as_str()).collect();
        let valid: Vec<String> = ids
            .iter()
            .filter(|id| live_set.contains(id.as_str()))
            .cloned()
            .collect();
        let valid_set: HashSet<&str> = valid.iter().map(|s| s.as_str()).collect();
        let cur = self.order();
        let before = cur
            .iter()
            .take(index.min(cur.len()))
            .filter(|id| valid_set.contains(id.as_str()))
            .count();
        let rest: Vec<String> = cur
            .into_iter()
            .filter(|id| !valid_set.contains(id.as_str()))
            .collect();
        let idx = index.saturating_sub(before).min(rest.len());
        let mut combined = Vec::with_capacity(rest.len() + valid.len());
        combined.extend_from_slice(&rest[..idx]);
        combined.extend(valid);
        combined.extend_from_slice(&rest[idx..]);
        self.arrange(&combined)
    }

    pub fn snap_all(&mut self) -> bool {
        let mut taken = HashSet::new();
        for id in self.order() {
            let mut s = self.slot(&id);
            if taken.contains(&s) {
                s = self.nearest_free(&taken, self.pos[&id]);
            }
            taken.insert(s);
            self.set_pos(&id, s.0 as f64, s.1 as f64);
        }
        self.take_changed()
    }

    pub fn refit(&mut self, cols: i32, rows: i32) -> bool {
        self.cols = cols.max(1);
        self.rows = rows.max(1);
        let mut taken = HashSet::new();
        let mut late = Vec::new();
        for id in self.order() {
            let (gx, gy) = self.pos[&id];
            let sl = self.slot(&id);
            if gx <= (self.cols - 1) as f64 && gy <= (self.rows - 1) as f64 && !taken.contains(&sl) {
                taken.insert(sl);
            } else {
                late.push(id);
            }
        }
        for id in late {
            let c = self.clamp(self.pos[&id].0, self.pos[&id].1);
            let s = self.nearest_free(&taken, c);
            taken.insert(s);
            self.set_pos(&id, s.0 as f64, s.1 as f64);
        }
        self.take_changed()
    }

    pub fn dump_json(&self) -> Value {
        let mut pos_map = Map::new();
        for (k, &(gx, gy)) in &self.pos {
            let rx = (gx * 10000.0).round() / 10000.0;
            let ry = (gy * 10000.0).round() / 10000.0;
            pos_map.insert(k.clone(), json!([rx, ry]));
        }
        json!({
            "cols": self.cols,
            "rows": self.rows,
            "pos": pos_map,
        })
    }
}

#[derive(Debug, Clone)]
pub struct LayoutStore {
    path: PathBuf,
    layouts: HashMap<String, Value>,
    layout_order: Vec<String>,
    pub last: Option<String>,
}

impl LayoutStore {
    pub fn load(path: &Path) -> Self {
        let mut store = Self {
            path: path.to_path_buf(),
            layouts: HashMap::new(),
            layout_order: Vec::new(),
            last: None,
        };
        if let Ok(txt) = fs::read_to_string(path) {
            if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&txt) {
                if let Some(Value::Object(lays)) = map.get("layouts") {
                    for (k, v) in lays {
                        store.layouts.insert(k.clone(), v.clone());
                        store.layout_order.push(k.clone());
                    }
                    store.last = map.get("last").and_then(Value::as_str).map(String::from);
                }
            }
        }
        store
    }

    fn extract_pos(entry: &Value) -> HashMap<String, (f64, f64)> {
        let mut out = HashMap::new();
        if let Some(Value::Object(pm)) = entry.get("pos") {
            for (k, v) in pm {
                if let Some(arr) = v.as_array() {
                    if let (Some(x), Some(y)) = (
                        arr.first().and_then(Value::as_f64),
                        arr.get(1).and_then(Value::as_f64),
                    ) {
                        out.insert(k.clone(), (x, y));
                    }
                }
            }
        }
        out
    }

    pub fn layout(&self, key: &str, cols: i32, rows: i32) -> Layout {
        let (mut lay, fresh) = if let Some(entry) = self.layouts.get(key) {
            let pm = Self::extract_pos(entry);
            (Layout::new(cols, rows, Some(&pm)), false)
        } else if let Some(last_entry) = self.last.as_deref().and_then(|k| self.layouts.get(k)) {
            let pm = Self::extract_pos(last_entry);
            (Layout::new(cols, rows, Some(&pm)), true)
        } else {
            (Layout::new(cols, rows, None), true)
        };
        lay.key = key.to_string();
        lay.fresh = fresh;
        lay
    }

    pub fn save(&mut self, lay: &Layout) -> Result<(), String> {
        self.layout_order.retain(|k| k != &lay.key);
        self.layout_order.push(lay.key.clone());
        self.layouts.insert(lay.key.clone(), lay.dump_json());
        while self.layout_order.len() > KEEP_LAYOUTS {
            let oldest = self.layout_order.remove(0);
            self.layouts.remove(&oldest);
        }
        self.last = Some(lay.key.clone());

        let mut lays_obj = Map::new();
        for k in &self.layout_order {
            if let Some(v) = self.layouts.get(k) {
                lays_obj.insert(k.clone(), v.clone());
            }
        }
        let mut root = Map::new();
        root.insert("version".into(), json!(1));
        root.insert("layouts".into(), Value::Object(lays_obj));
        root.insert(
            "last".into(),
            match &self.last {
                Some(s) => Value::String(s.clone()),
                None => Value::Null,
            },
        );
        config::atomic_write_json(&self.path, &root).map_err(|e| e.to_string())
    }
}

/// Natural sort comparator (`file2` < `file10`, case-insensitive).
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let al = a.to_lowercase();
    let bl = b.to_lowercase();
    let mut ai = al.chars().peekable();
    let mut bi = bl.chars().peekable();
    loop {
        match (ai.peek(), bi.peek()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(&ac), Some(&bc)) if ac.is_ascii_digit() && bc.is_ascii_digit() => {
                let mut an = String::new();
                while let Some(&c) = ai.peek() {
                    if c.is_ascii_digit() {
                        an.push(c);
                        ai.next();
                    } else {
                        break;
                    }
                }
                let mut bn = String::new();
                while let Some(&c) = bi.peek() {
                    if c.is_ascii_digit() {
                        bn.push(c);
                        bi.next();
                    } else {
                        break;
                    }
                }
                let av = an.parse::<u128>().unwrap_or(0);
                let bv = bn.parse::<u128>().unwrap_or(0);
                match av.cmp(&bv) {
                    Ordering::Equal => continue,
                    ord => return ord,
                }
            }
            (Some(_), Some(_)) => {
                let ac = ai.next().unwrap();
                let bc = bi.next().unwrap();
                match ac.cmp(&bc) {
                    Ordering::Equal => continue,
                    ord => return ord,
                }
            }
        }
    }
}

pub struct SortMeta<'a> {
    pub id: &'a str,
    pub label: &'a str,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: i64,
    pub type_name: &'a str,
}

pub fn sort_ids(items: &[SortMeta<'_>], by: &str, desc: bool) -> Vec<String> {
    let mut special: Vec<&SortMeta<'_>> = items.iter().filter(|it| it.id.starts_with("::")).collect();
    special.sort_by_key(|it| {
        SPECIAL_ORDER
            .iter()
            .position(|&s| s == it.id)
            .unwrap_or(99)
    });

    let cmp_meta = |a: &&SortMeta<'_>, b: &&SortMeta<'_>| -> Ordering {
        let base = match by {
            "size" => a.size.cmp(&b.size).then_with(|| natural_cmp(a.label, b.label)),
            "type" => a
                .type_name
                .to_lowercase()
                .cmp(&b.type_name.to_lowercase())
                .then_with(|| natural_cmp(a.label, b.label)),
            "date" => a.mtime.cmp(&b.mtime).then_with(|| natural_cmp(a.label, b.label)),
            _ => natural_cmp(a.label, b.label),
        };
        if desc { base.reverse() } else { base }
    };

    let mut dirs: Vec<&SortMeta<'_>> = items
        .iter()
        .filter(|it| !it.id.starts_with("::") && it.is_dir)
        .collect();
    dirs.sort_by(cmp_meta);

    let mut files: Vec<&SortMeta<'_>> = items
        .iter()
        .filter(|it| !it.id.starts_with("::") && !it.is_dir)
        .collect();
    files.sort_by(cmp_meta);

    special
        .into_iter()
        .chain(dirs)
        .chain(files)
        .map(|it| it.id.to_string())
        .collect()
}

// ---------------------------------------------------------------------------
// xfdesktop icon-position importer (`icons.screen*.rc` + `icons.screen*.yaml`)
// ---------------------------------------------------------------------------

/// Parse classic xfdesktop INI files (`~/.config/xfce4/desktop/icons.screen*.rc`) into
/// `{key -> (col, row)}`.
pub fn parse_xfdesktop_rc(text: &str) -> HashMap<String, (i32, i32)> {
    let mut out = HashMap::new();
    let mut cur_section: Option<String> = None;
    let mut cur_col: Option<i32> = None;
    let mut cur_row: Option<i32> = None;

    let flush = |sec: &mut Option<String>,
                 col: &mut Option<i32>,
                 row: &mut Option<i32>,
                 map: &mut HashMap<String, (i32, i32)>| {
        if let (Some(k), Some(c), Some(r)) = (sec.take(), col.take(), row.take()) {
            if c >= 0 && r >= 0 {
                map.insert(k, (c, r));
            }
        } else {
            *sec = None;
            *col = None;
            *row = None;
        }
    };

    for raw in text.lines() {
        let s = raw.trim();
        if s.is_empty() || s.starts_with('#') || s.starts_with(';') {
            continue;
        }
        if s.starts_with('[') && s.ends_with(']') && s.len() >= 2 {
            flush(&mut cur_section, &mut cur_col, &mut cur_row, &mut out);
            cur_section = Some(s[1..s.len() - 1].to_string());
        } else if cur_section.is_some() {
            if let Some((k, v)) = s.split_once('=') {
                match k.trim() {
                    "col" => cur_col = v.trim().parse::<i32>().ok(),
                    "row" => cur_row = v.trim().parse::<i32>().ok(),
                    _ => {}
                }
            }
        }
    }
    flush(&mut cur_section, &mut cur_col, &mut cur_row, &mut out);
    out
}

/// Parse xfdesktop 4.20 YAML files (`~/.config/xfce4/desktop/icons.screen0.yaml`) into
/// `{key -> (col, row)}` for the monitor matching `(width, height)` (or the first config).
pub fn parse_xfdesktop_yaml(
    text: &str,
    width: Option<u32>,
    height: Option<u32>,
) -> HashMap<String, (i32, i32)> {
    struct Cfg {
        w: Option<u32>,
        h: Option<u32>,
        icons: HashMap<String, (Option<i32>, Option<i32>)>,
    }
    let mut configs: Vec<Cfg> = Vec::new();
    let mut in_icons = false;
    let mut cur_name: Option<String> = None;

    for raw in text.lines() {
        let line = raw.trim_end();
        let s = line.trim();
        if s.is_empty() || s.starts_with('#') {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        if s.starts_with("- level:") {
            configs.push(Cfg {
                w: None,
                h: None,
                icons: HashMap::new(),
            });
            in_icons = false;
            cur_name = None;
            continue;
        }
        let Some(cur) = configs.last_mut() else {
            continue;
        };
        if s == "icons:" {
            in_icons = true;
            cur_name = None;
            continue;
        }
        if !in_icons {
            if let Some(rest) = s.strip_prefix("width:") {
                cur.w = rest.trim().parse::<u32>().ok();
            } else if let Some(rest) = s.strip_prefix("height:") {
                cur.h = rest.trim().parse::<u32>().ok();
            }
            continue;
        }
        if indent <= 2 && !s.starts_with("row:") && !s.starts_with("col:") && !s.ends_with(':') {
            in_icons = false;
            continue;
        }
        if let Some(rest) = s.strip_prefix("col:") {
            if let (Some(ref name), Ok(v)) = (&cur_name, rest.trim().parse::<i32>()) {
                if let Some(slot) = cur.icons.get_mut(name) {
                    slot.0 = Some(v);
                }
            }
            continue;
        }
        if let Some(rest) = s.strip_prefix("row:") {
            if let (Some(ref name), Ok(v)) = (&cur_name, rest.trim().parse::<i32>()) {
                if let Some(slot) = cur.icons.get_mut(name) {
                    slot.1 = Some(v);
                }
            }
            continue;
        }
        if let Some(raw_key) = s.strip_suffix(':') {
            let mut key = raw_key.trim().to_string();
            if key.len() >= 2
                && ((key.starts_with('"') && key.ends_with('"'))
                    || (key.starts_with('\'') && key.ends_with('\'')))
            {
                let q = key.as_bytes()[0] as char;
                let inner = &key[1..key.len() - 1];
                key = if q == '"' {
                    inner.replace("\\\"", "\"").replace("\\\\", "\\")
                } else {
                    inner.replace("''", "'")
                };
            }
            cur.icons.insert(key.clone(), (None, None));
            cur_name = Some(key);
        }
    }
    if configs.is_empty() {
        return HashMap::new();
    }
    let pick = configs
        .iter()
        .find(|c| width.is_some() && c.w == width && c.h == height)
        .unwrap_or(&configs[0]);
    pick.icons
        .iter()
        .filter_map(|(k, &(c, r))| match (c, r) {
            (Some(c), Some(r)) if c >= 0 && r >= 0 => Some((k.clone(), (c, r))),
            _ => None,
        })
        .collect()
}

/// Map parsed xfdesktop keys to desktop item IDs (`::trash`, `::home`, or basename in `desktop_dir`).
pub fn map_xfdesktop_keys(
    raw: HashMap<String, (i32, i32)>,
    desktop_dir: &Path,
    home: &Path,
) -> HashMap<String, (f64, f64)> {
    let desk_norm = desktop_dir.to_string_lossy().trim_end_matches('/').to_string();
    let home_norm = home.to_string_lossy().trim_end_matches('/').to_string();
    let mut out = HashMap::new();
    for (key, (col, row)) in raw {
        let low = key.to_ascii_lowercase();
        if low.starts_with("trash:") || key == "Trash" {
            out.insert("::trash".to_string(), (col as f64, row as f64));
        } else if key == "Home" || key.trim_end_matches('/') == home_norm {
            out.insert("::home".to_string(), (col as f64, row as f64));
        } else if key == "File System" || key == "/" {
            out.insert("::pc".to_string(), (col as f64, row as f64));
        } else if key.starts_with('/') {
            let p = Path::new(key.trim_end_matches('/'));
            let parent = p
                .parent()
                .map(|d| d.to_string_lossy().trim_end_matches('/').to_string())
                .unwrap_or_default();
            if parent == desk_norm {
                if let Some(bn) = p.file_name().and_then(|n| n.to_str()) {
                    out.insert(bn.to_string(), (col as f64, row as f64));
                }
            }
        }
    }
    out
}

/// Discover and import icon positions from `~/.config/xfce4/desktop/icons.screen*.rc`
/// (and `icons.screen*.yaml`), preferring the most recently modified matching file.
pub fn import_xfdesktop_from_dir(
    xfce_desktop_dir: &Path,
    desktop_dir: &Path,
    home: &Path,
    width: Option<u32>,
    height: Option<u32>,
) -> HashMap<String, (f64, f64)> {
    let Ok(rd) = fs::read_dir(xfce_desktop_dir) else {
        return HashMap::new();
    };
    let mut candidates: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    for ent in rd.flatten() {
        let p = ent.path();
        let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with("icons.screen") && (name.ends_with(".rc") || name.ends_with(".yaml")) {
            let mtime = ent
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            candidates.push((mtime, p));
        }
    }
    candidates.sort_by_key(|a| std::cmp::Reverse(a.0));

    for (_, p) in candidates {
        let Ok(text) = fs::read_to_string(&p) else {
            continue;
        };
        let raw = if p.extension().and_then(|e| e.to_str()) == Some("yaml") {
            parse_xfdesktop_yaml(&text, width, height)
        } else {
            parse_xfdesktop_rc(&text)
        };
        let mapped = map_xfdesktop_keys(raw, desktop_dir, home);
        if !mapped.is_empty() {
            return mapped;
        }
    }
    HashMap::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_layout_sync_move_collision_and_rename() {
        let mut lay = Layout::new(10, 5, None);
        let ids: Vec<String> = vec!["::pc".into(), "::home".into(), "a.txt".into(), "b.txt".into()];
        assert!(lay.sync(&ids));
        assert_eq!(lay.pos["::pc"], (0.0, 0.0));
        assert_eq!(lay.pos["::home"], (0.0, 1.0));
        assert_eq!(lay.pos["a.txt"], (0.0, 2.0));
        assert_eq!(lay.pos["b.txt"], (0.0, 3.0));

        // Drag a.txt onto (2, 1)
        assert!(lay.move_ids(&["a.txt".into()], 2.0, -1.0, true));
        assert_eq!(lay.pos["a.txt"], (2.0, 1.0));

        // Rename preserves cell!
        assert!(lay.rename("a.txt", "renamed.txt"));
        assert_eq!(lay.pos["renamed.txt"], (2.0, 1.0));
        assert!(!lay.pos.contains_key("a.txt"));

        // Drag b.txt directly onto occupied (2, 1) -> lands on nearest free cell!
        assert!(lay.move_ids(&["b.txt".into()], 2.0, -2.0, true));
        assert_ne!(lay.slot("b.txt"), (2, 1));
    }

    #[test]
    fn test_natural_sort_special_dirs_files() {
        let meta = [
            SortMeta { id: "note10.txt", label: "note10.txt", is_dir: false, size: 10, mtime: 2, type_name: "txt" },
            SortMeta { id: "note2.txt", label: "note2.txt", is_dir: false, size: 5, mtime: 1, type_name: "txt" },
            SortMeta { id: "Projects", label: "Projects", is_dir: true, size: 0, mtime: 3, type_name: "folder" },
            SortMeta { id: "::trash", label: "Recycle Bin", is_dir: false, size: 0, mtime: 0, type_name: "sys" },
            SortMeta { id: "::pc", label: "My PC", is_dir: false, size: 0, mtime: 0, type_name: "sys" },
        ];
        let out = sort_ids(&meta, "name", false);
        assert_eq!(out, vec!["::pc", "::trash", "Projects", "note2.txt", "note10.txt"]);
    }
}
