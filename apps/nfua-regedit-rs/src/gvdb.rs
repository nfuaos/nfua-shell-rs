//! Read-only GVDB parser for dconf databases (`~/.config/dconf/user` and `/etc/dconf/db/*`).
//!
//! Mirrors `gvdb.py` without external commands: reads the 24-byte `"GVariant"` header,
//! walks the root hash table items, reconstructs full key paths from parent indices,
//! and decodes each `'v'` value slice via `values::decode_gvariant_bytes("v", slice)`.

use crate::values::{decode_gvariant_bytes, GVal};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

const SIGNATURE: &[u8; 8] = b"GVariant";

#[derive(Debug, Clone)]
pub struct BadGvdb(pub String);

impl std::fmt::Display for BadGvdb {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BadGvdb {}

struct RawItem {
    parent: u32,
    key: String,
    typ: u8,
    vstart: usize,
    vend: usize,
}

fn read_u32_le(data: &[u8], off: usize) -> Option<u32> {
    let b: [u8; 4] = data.get(off..off + 4)?.try_into().ok()?;
    Some(u32::from_le_bytes(b))
}

fn read_u16_le(data: &[u8], off: usize) -> Option<u16> {
    let b: [u8; 2] = data.get(off..off + 2)?.try_into().ok()?;
    Some(u16::from_le_bytes(b))
}

fn parse_items(data: &[u8], start: usize, end: usize) -> Vec<RawItem> {
    if end.saturating_sub(start) < 8 {
        return Vec::new();
    }
    let Some(bloom_raw) = read_u32_le(data, start) else {
        return Vec::new();
    };
    let Some(n_buckets) = read_u32_le(data, start + 4) else {
        return Vec::new();
    };
    let n_bloom = (bloom_raw & ((1u32 << 27) - 1)) as usize;
    let mut pos = start
        .saturating_add(8)
        .saturating_add(4usize.saturating_mul(n_bloom))
        .saturating_add(4usize.saturating_mul(n_buckets as usize));

    let mut out = Vec::new();
    while pos + 24 <= end {
        let Some(parent) = read_u32_le(data, pos + 4) else {
            break;
        };
        let Some(kstart) = read_u32_le(data, pos + 8) else {
            break;
        };
        let Some(ksize) = read_u16_le(data, pos + 12) else {
            break;
        };
        let typ = data[pos + 14];
        let Some(vstart) = read_u32_le(data, pos + 16) else {
            break;
        };
        let Some(vend) = read_u32_le(data, pos + 20) else {
            break;
        };
        let ks = kstart as usize;
        let ke = ks.saturating_add(ksize as usize);
        let key = if ke <= data.len() {
            String::from_utf8_lossy(&data[ks..ke]).into_owned()
        } else {
            String::new()
        };
        out.push(RawItem {
            parent,
            key,
            typ,
            vstart: vstart as usize,
            vend: vend as usize,
        });
        pos += 24;
    }
    out
}

/// Parse raw GVDB table from bytes into `{full_name: (type_byte, (start, end))}`.
pub fn raw_table(data: &[u8]) -> Result<BTreeMap<String, (u8, usize, usize)>, BadGvdb> {
    if data.len() < 24 || &data[..8] != SIGNATURE {
        return Err(BadGvdb("not a GVDB file".into()));
    }
    let rstart = read_u32_le(data, 16).unwrap_or(0) as usize;
    let rend = read_u32_le(data, 20).unwrap_or(0) as usize;
    if !(24 <= rstart && rstart <= rend && rend <= data.len()) {
        return Err(BadGvdb("bad root pointer".into()));
    }
    let items = parse_items(data, rstart, rend);
    let mut names: Vec<Option<String>> = vec![None; items.len()];

    fn full_name(items: &[RawItem], names: &mut [Option<String>], idx: usize, depth: usize) -> String {
        if let Some(ref s) = names[idx] {
            return s.clone();
        }
        let it = &items[idx];
        let mut s = it.key.clone();
        let parent = it.parent as usize;
        if it.parent != 0xFFFF_FFFF && parent < items.len() && depth < 64 {
            let p = full_name(items, names, parent, depth + 1);
            s = format!("{p}{s}");
        }
        names[idx] = Some(s.clone());
        s
    }

    let mut out = BTreeMap::new();
    for i in 0..items.len() {
        let name = full_name(&items, &mut names, i, 0);
        out.insert(name, (items[i].typ, items[i].vstart, items[i].vend));
    }
    Ok(out)
}

/// Read `{key_path: GVal}` from a dconf GVDB file; empty map when missing or empty.
pub fn read_gvdb(path: &Path) -> Result<BTreeMap<String, GVal>, BadGvdb> {
    let data = match fs::read(path) {
        Ok(d) => d,
        Err(_) => return Ok(BTreeMap::new()),
    };
    if data.is_empty() {
        return Ok(BTreeMap::new());
    }
    let table = raw_table(&data)?;
    let mut out = BTreeMap::new();
    for (name, (typ, s, e)) in table {
        if typ != b'v' || name.ends_with('/') || !(s <= e && e <= data.len()) {
            continue;
        }
        if let Ok(GVal::Variant(inner)) = decode_gvariant_bytes("v", &data[s..e]) {
            out.insert(name, *inner);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::values::encode_gvariant_bytes;

    /// Build a minimal valid GVDB file in memory for testing.
    fn make_test_gvdb(entries: &[(&str, &GVal)]) -> Vec<u8> {
        let mut buf = Vec::new();
        // 24-byte header placeholder
        buf.resize(24, 0);
        buf[..8].copy_from_slice(SIGNATURE);

        // Encode keys and values first
        let mut meta = Vec::new();
        for (k, v) in entries {
            let kstart = buf.len() as u32;
            buf.extend_from_slice(k.as_bytes());
            let ksize = k.len() as u16;
            // Pad to 8 bytes for variant
            while buf.len() % 8 != 0 {
                buf.push(0);
            }
            let vstart = buf.len() as u32;
            let wrapped = GVal::Variant(Box::new((*v).clone()));
            let vbytes = encode_gvariant_bytes(&wrapped).unwrap();
            buf.extend_from_slice(&vbytes);
            let vend = buf.len() as u32;
            meta.push((kstart, ksize, vstart, vend));
        }

        // Root table: bloom_raw=0, n_buckets=0, then 24-byte items
        while buf.len() % 4 != 0 {
            buf.push(0);
        }
        let rstart = buf.len() as u32;
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        for (kstart, ksize, vstart, vend) in meta {
            buf.extend_from_slice(&0u32.to_le_bytes()); // hash
            buf.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes()); // parent = none
            buf.extend_from_slice(&kstart.to_le_bytes());
            buf.extend_from_slice(&ksize.to_le_bytes());
            buf.push(b'v');
            buf.push(0);
            buf.extend_from_slice(&vstart.to_le_bytes());
            buf.extend_from_slice(&vend.to_le_bytes());
        }
        let rend = buf.len() as u32;
        buf[16..20].copy_from_slice(&rstart.to_le_bytes());
        buf[20..24].copy_from_slice(&rend.to_le_bytes());
        buf
    }

    #[test]
    fn test_gvdb_parse_values() {
        let dir = std::env::temp_dir().join(format!("nfua-regedit-gvdb-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let p = dir.join("user");
        let v1 = GVal::Str("dark".into());
        let v2 = GVal::Tuple(vec![GVal::Int32(10), GVal::Int32(20)]);
        let bytes = make_test_gvdb(&[
            ("/org/test/regedit/theme", &v1),
            ("/org/test/regedit/size", &v2),
        ]);
        fs::write(&p, bytes).unwrap();
        let map = read_gvdb(&p).unwrap();
        assert_eq!(map.get("/org/test/regedit/theme"), Some(&v1));
        assert_eq!(map.get("/org/test/regedit/size"), Some(&v2));
        let _ = fs::remove_dir_all(&dir);
    }
}
