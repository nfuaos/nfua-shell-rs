//! Minimal read-only SQLite table reader, just enough for Lutris' `pga.db` `games` table.
//!
//! The crate has no SQLite dependency and the `sqlite3` CLI is often missing, so this walks
//! the documented file format directly: page 1 `sqlite_master` → the table's root page →
//! interior / leaf table b-tree pages (+ overflow chains) → records. It never writes, never
//! takes locks, and bails out on anything unexpected (corrupt or foreign files just yield
//! no rows). Changes still sitting in a `-wal` file are not seen until Lutris checkpoints.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

/// One decoded column value.
#[derive(Debug, Clone, PartialEq)]
pub enum Val {
    Null,
    Int(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl Val {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Val::Text(s) => Some(s.as_str()),
            _ => None,
        }
    }
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Val::Int(i) => Some(*i),
            Val::Real(f) => Some(*f as i64),
            Val::Text(s) => s.trim().parse().ok(),
            _ => None,
        }
    }
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Val::Int(i) => Some(*i as f64),
            Val::Real(f) => Some(*f),
            Val::Text(s) => s.trim().parse().ok(),
            _ => None,
        }
    }
}

/// A row: column name → value (the `INTEGER PRIMARY KEY` column carries the rowid).
pub type Row = HashMap<String, Val>;

const MAX_FILE: u64 = 256 * 1024 * 1024;
const MAX_PAGES_VISITED: usize = 200_000;

/// Reads every row of `table` from the SQLite file at `path` (empty on any problem).
pub fn read_table(path: &Path, table: &str) -> Vec<Row> {
    match fs::metadata(path) {
        Ok(m) if m.len() <= MAX_FILE => {}
        _ => return Vec::new(),
    }
    let Ok(bytes) = fs::read(path) else {
        return Vec::new();
    };
    read_table_bytes(&bytes, table)
}

/// Same as [`read_table`] over an in-memory image of the database file.
pub fn read_table_bytes(db: &[u8], table: &str) -> Vec<Row> {
    let Some(f) = DbFile::open(db) else {
        return Vec::new();
    };
    let mut master = Vec::new();
    f.walk(1, &mut master);
    for (_, rec) in &master {
        // sqlite_master: type, name, tbl_name, rootpage, sql
        let is_table = rec.first().and_then(Val::as_str) == Some("table");
        let name = rec.get(1).and_then(Val::as_str).unwrap_or("");
        if !is_table || !name.eq_ignore_ascii_case(table) {
            continue;
        }
        let Some(root) = rec.get(3).and_then(Val::as_i64).filter(|r| *r > 0) else {
            return Vec::new();
        };
        let sql = rec.get(4).and_then(Val::as_str).unwrap_or("");
        let (cols, rowid_col) = parse_columns(sql);
        let mut raw = Vec::new();
        f.walk(root as u32, &mut raw);
        return raw
            .into_iter()
            .map(|(rowid, vals)| {
                let mut row = Row::new();
                for (i, c) in cols.iter().enumerate() {
                    let mut v = vals.get(i).cloned().unwrap_or(Val::Null);
                    if Some(i) == rowid_col && v == Val::Null {
                        v = Val::Int(rowid);
                    }
                    row.insert(c.clone(), v);
                }
                row
            })
            .collect();
    }
    Vec::new()
}

/// Column names from a `CREATE TABLE` statement + the index of an `INTEGER PRIMARY KEY`
/// column (a rowid alias, stored as NULL in the record).
pub fn parse_columns(sql: &str) -> (Vec<String>, Option<usize>) {
    let (Some(a), Some(b)) = (sql.find('('), sql.rfind(')')) else {
        return (Vec::new(), None);
    };
    if b <= a {
        return (Vec::new(), None);
    }
    let body = &sql[a + 1..b];
    let mut parts = Vec::new();
    let mut depth = 0i32;
    let mut cur = String::new();
    for ch in body.chars() {
        match ch {
            '(' => depth += 1,
            ')' => depth -= 1,
            ',' if depth == 0 => {
                parts.push(std::mem::take(&mut cur));
                continue;
            }
            _ => {}
        }
        cur.push(ch);
    }
    parts.push(cur);
    let mut cols = Vec::new();
    let mut rowid = None;
    for p in parts {
        let def = p.trim();
        let first = def
            .split(|c: char| c.is_whitespace() || c == '(')
            .next()
            .unwrap_or("");
        let up = first.to_ascii_uppercase();
        if first.is_empty()
            || ["PRIMARY", "UNIQUE", "CHECK", "FOREIGN", "CONSTRAINT"].contains(&up.as_str())
        {
            continue;
        }
        let name = first.trim_matches(|c| c == '"' || c == '`' || c == '[' || c == ']' || c == '\'');
        let def_up: String = def.to_ascii_uppercase().split_whitespace().collect::<Vec<_>>().join(" ");
        if def_up.contains("INTEGER PRIMARY KEY") {
            rowid = Some(cols.len());
        }
        cols.push(name.to_string());
    }
    (cols, rowid)
}

struct DbFile<'a> {
    db: &'a [u8],
    page_size: usize,
    usable: usize,
}

impl<'a> DbFile<'a> {
    fn open(db: &'a [u8]) -> Option<Self> {
        if db.len() < 100 || &db[..16] != b"SQLite format 3\0" {
            return None;
        }
        let ps = u16::from_be_bytes([db[16], db[17]]) as usize;
        let page_size = if ps == 1 { 65536 } else { ps };
        if !(512..=65536).contains(&page_size) || !page_size.is_power_of_two() {
            return None;
        }
        let usable = page_size.checked_sub(db[20] as usize)?;
        if usable < 480 {
            return None;
        }
        Some(Self { db, page_size, usable })
    }

    fn page(&self, n: u32) -> Option<&'a [u8]> {
        if n == 0 {
            return None;
        }
        let start = (n as usize - 1).checked_mul(self.page_size)?;
        self.db.get(start..start + self.page_size)
    }

    /// Depth-first walk of a table b-tree, pushing `(rowid, record)` for every leaf cell.
    fn walk(&self, root: u32, out: &mut Vec<(i64, Vec<Val>)>) {
        let mut stack = vec![root];
        let mut visited = 0usize;
        while let Some(pn) = stack.pop() {
            visited += 1;
            if visited > MAX_PAGES_VISITED {
                return;
            }
            let Some(page) = self.page(pn) else { continue };
            let hdr = if pn == 1 { 100 } else { 0 };
            let Some(&kind) = page.get(hdr) else { continue };
            let ncells = be16(page, hdr + 3) as usize;
            match kind {
                0x05 => {
                    let ptrs = hdr + 12;
                    let right = be32(page, hdr + 8);
                    // Push right-most first so cells come out in rowid order.
                    stack.push(right);
                    for i in (0..ncells).rev() {
                        let off = be16(page, ptrs + i * 2) as usize;
                        let child = be32(page, off);
                        stack.push(child);
                    }
                }
                0x0D => {
                    let ptrs = hdr + 8;
                    for i in 0..ncells {
                        let off = be16(page, ptrs + i * 2) as usize;
                        if let Some(cell) = self.leaf_cell(page, off) {
                            out.push(cell);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn leaf_cell(&self, page: &[u8], off: usize) -> Option<(i64, Vec<Val>)> {
        let (plen, n1) = varint(page.get(off..)?)?;
        let (rowid, n2) = varint(page.get(off + n1..)?)?;
        let plen = usize::try_from(plen).ok()?;
        if plen > MAX_FILE as usize {
            return None;
        }
        let start = off + n1 + n2;
        let u = self.usable;
        let x = u - 35;
        let local = if plen <= x {
            plen
        } else {
            let m = ((u - 12) * 32 / 255) - 23;
            let k = m + ((plen - m) % (u - 4));
            if k <= x {
                k
            } else {
                m
            }
        };
        let mut payload = Vec::with_capacity(plen);
        payload.extend_from_slice(page.get(start..start + local)?);
        if local < plen {
            let mut next = be32(page, start + local);
            let mut hops = 0usize;
            while payload.len() < plen && next != 0 {
                hops += 1;
                if hops > MAX_PAGES_VISITED {
                    return None;
                }
                let ov = self.page(next)?;
                next = be32(ov, 0);
                let take = (plen - payload.len()).min(u - 4);
                payload.extend_from_slice(ov.get(4..4 + take)?);
            }
            if payload.len() < plen {
                return None;
            }
        }
        Some((rowid as i64, decode_record(&payload)?))
    }
}

fn be16(b: &[u8], at: usize) -> u16 {
    match b.get(at..at + 2) {
        Some(s) => u16::from_be_bytes([s[0], s[1]]),
        None => 0,
    }
}

fn be32(b: &[u8], at: usize) -> u32 {
    match b.get(at..at + 4) {
        Some(s) => u32::from_be_bytes([s[0], s[1], s[2], s[3]]),
        None => 0,
    }
}

/// SQLite varint: `(value, bytes used)`.
pub fn varint(b: &[u8]) -> Option<(u64, usize)> {
    let mut v: u64 = 0;
    for i in 0..9 {
        let byte = *b.get(i)?;
        if i == 8 {
            return Some(((v << 8) | byte as u64, 9));
        }
        v = (v << 7) | (byte & 0x7f) as u64;
        if byte & 0x80 == 0 {
            return Some((v, i + 1));
        }
    }
    None
}

fn decode_record(p: &[u8]) -> Option<Vec<Val>> {
    let (hsize, n) = varint(p)?;
    let hsize = usize::try_from(hsize).ok()?;
    if hsize > p.len() || hsize < n {
        return None;
    }
    let mut types = Vec::new();
    let mut at = n;
    while at < hsize {
        let (t, k) = varint(&p[at..hsize])?;
        types.push(t);
        at += k;
    }
    let mut body = hsize;
    let mut vals = Vec::with_capacity(types.len());
    for t in types {
        let int_len = match t {
            1 => 1,
            2 => 2,
            3 => 3,
            4 => 4,
            5 => 6,
            6 => 8,
            _ => 0,
        };
        let v = match t {
            0 => Val::Null,
            1..=6 => {
                let s = p.get(body..body + int_len)?;
                let mut v: i64 = if s[0] & 0x80 != 0 { -1 } else { 0 };
                for &b in s {
                    v = (v << 8) | b as i64;
                }
                body += int_len;
                Val::Int(v)
            }
            7 => {
                let s = p.get(body..body + 8)?;
                body += 8;
                Val::Real(f64::from_bits(u64::from_be_bytes(s.try_into().ok()?)))
            }
            8 => Val::Int(0),
            9 => Val::Int(1),
            10 | 11 => return None,
            t if t % 2 == 0 => {
                let len = ((t - 12) / 2) as usize;
                let s = p.get(body..body + len)?;
                body += len;
                Val::Blob(s.to_vec())
            }
            t => {
                let len = ((t - 13) / 2) as usize;
                let s = p.get(body..body + len)?;
                body += len;
                Val::Text(String::from_utf8_lossy(s).into_owned())
            }
        };
        vals.push(v);
    }
    Some(vals)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Built with Python's sqlite3 module (page size 1024) using Lutris' `games` schema:
    /// 120 rows (forces interior pages), row 7 has a 3000-char name (overflow chain),
    /// row 2 is not installed, playtime is a REAL, `id` is `INTEGER PRIMARY KEY`.
    const FIXTURE: &[u8] = include_bytes!("../tests/fixtures/lutris-pga.db");

    #[test]
    fn varint_decodes_one_two_and_nine_bytes() {
        assert_eq!(varint(&[0x05]), Some((5, 1)));
        assert_eq!(varint(&[0x81, 0x00]), Some((128, 2)));
        assert_eq!(varint(&[0xff; 9]), Some((u64::MAX, 9)));
        assert_eq!(varint(&[0x80]), None);
    }

    #[test]
    fn parse_columns_finds_rowid_alias_and_skips_constraints() {
        let (c, r) = parse_columns(
            "CREATE TABLE games (id INTEGER PRIMARY KEY, name TEXT, \"slug\" TEXT, n NUMERIC(10,2), UNIQUE(slug))",
        );
        assert_eq!(c, vec!["id", "name", "slug", "n"]);
        assert_eq!(r, Some(0));
    }

    #[test]
    fn reads_lutris_games_table_across_pages_and_overflow() {
        let rows = read_table_bytes(FIXTURE, "games");
        assert_eq!(rows.len(), 120);
        let first = &rows[0];
        assert_eq!(first["id"], Val::Int(1));
        assert_eq!(first["name"].as_str(), Some("Test Game 1"));
        assert_eq!(first["slug"].as_str(), Some("test-game-1"));
        assert_eq!(first["runner"].as_str(), Some("wine"));
        assert_eq!(first["installed"].as_i64(), Some(1));
        assert_eq!(first["playtime"].as_f64(), Some(1.5));
        assert_eq!(rows[1]["installed"].as_i64(), Some(0));
        let long = rows.iter().find(|r| r["id"] == Val::Int(7)).unwrap();
        assert_eq!(long["name"].as_str().map(str::len), Some(3000));
        let last = rows.iter().find(|r| r["id"] == Val::Int(120)).unwrap();
        assert_eq!(last["slug"].as_str(), Some("test-game-120"));
    }

    #[test]
    fn garbage_and_missing_table_give_no_rows() {
        assert!(read_table_bytes(b"not a database at all, definitely not", "games").is_empty());
        assert!(read_table_bytes(FIXTURE, "nope").is_empty());
        let mut cut = FIXTURE.to_vec();
        cut.truncate(2048);
        let _ = read_table_bytes(&cut, "games"); // must not panic
    }
}
