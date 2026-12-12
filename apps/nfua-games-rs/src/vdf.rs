//! Fast native Valve KeyValues (text VDF/ACF), binary `shortcuts.vdf`, binary `appinfo.vdf`
//! (formats 27, 28, 29), and byte-preserving VDF text editor for Steam `localconfig.vdf` &
//! `config.vdf`. Zero external parser dependencies.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

const MAX_VDF_BYTES: u64 = 64 * 1024 * 1024;
const MAX_APPINFO_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub enum VdfNode {
    Str(String),
    Int(i64),
    Map(Vec<(String, VdfNode)>),
}

impl VdfNode {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Int(n) => Some(*n),
            Self::Str(s) => s.trim().parse::<i64>().ok(),
            _ => None,
        }
    }

    pub fn as_map(&self) -> Option<&[(String, VdfNode)]> {
        match self {
            Self::Map(v) => Some(v.as_slice()),
            _ => None,
        }
    }

    /// Case-insensitive nested lookup matching `vdf.get(d, *path)`.
    pub fn get_path<'a>(&'a self, path: &[&str]) -> Option<&'a VdfNode> {
        let mut cur = self;
        for &seg in path {
            let entries = cur.as_map()?;
            // Steam allows duplicate keys where the last one wins; search in reverse for exact match first.
            let found = entries
                .iter()
                .rev()
                .find(|(k, _)| k == seg)
                .or_else(|| entries.iter().rev().find(|(k, _)| k.eq_ignore_ascii_case(seg)));
            cur = &found?.1;
        }
        Some(cur)
    }

    pub fn get_str(&self, key: &str) -> Option<&str> {
        self.get_path(&[key]).and_then(Self::as_str)
    }

    pub fn get_i64(&self, key: &str) -> Option<i64> {
        self.get_path(&[key]).and_then(Self::as_i64)
    }
}

/// Parse text VDF / ACF into a nested `VdfNode::Map`.
pub fn parse_vdf(text: &str) -> VdfNode {
    parse_vdf_impl(text)
}

/// Deepest block nesting kept by the text scanners (Steam's own files stay well under 16).
const MAX_TEXT_DEPTH: usize = 64;

fn parse_vdf_impl(text: &str) -> VdfNode {
    let bytes = text.as_bytes();
    let n = bytes.len();
    let mut i = 0usize;
    let mut maps: Vec<Vec<(String, VdfNode)>> = vec![Vec::new()];
    let mut keys: Vec<Option<String>> = vec![None];
    let mut pending_key: Option<String> = None;
    // Blocks nested deeper than MAX_TEXT_DEPTH are flattened into their ancestor, so a
    // corrupt or hostile file can never overflow the stack (recursive drop / lookups).
    let mut overflow = 0usize;

    while i < n {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < n && bytes[i + 1] == b'/' {
            i += 2;
            while i < n && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'[' {
            i += 1;
            while i < n && bytes[i] != b']' && bytes[i] != b'\n' {
                i += 1;
            }
            if i < n && bytes[i] == b']' {
                i += 1;
            }
            continue;
        }
        if b == b'{' {
            i += 1;
            if maps.len() > MAX_TEXT_DEPTH {
                overflow += 1;
                pending_key = None;
                continue;
            }
            keys.push(pending_key.take());
            maps.push(Vec::new());
            continue;
        }
        if b == b'}' {
            i += 1;
            pending_key = None;
            if overflow > 0 {
                overflow -= 1;
                continue;
            }
            if maps.len() > 1 {
                let finished = maps.pop().unwrap_or_default();
                let k = keys.pop().flatten();
                if let Some(key_name) = k {
                    if let Some(parent) = maps.last_mut() {
                        parent.push((key_name, VdfNode::Map(finished)));
                    }
                }
            }
            continue;
        }
        let tok = if b == b'"' {
            i += 1;
            let mut s = String::new();
            while i < n && bytes[i] != b'"' {
                if bytes[i] == b'\\' && i + 1 < n {
                    i += 1;
                    match bytes[i] {
                        b'n' => s.push('\n'),
                        b't' => s.push('\t'),
                        b'\\' => s.push('\\'),
                        b'"' => s.push('"'),
                        other => s.push(other as char),
                    }
                    i += 1;
                } else {
                    // A lone trailing backslash (truncated file) is taken literally; without
                    // this the scan never advances and the whole library scan hangs.
                    let start = i;
                    i += 1;
                    while i < n && bytes[i] != b'"' && bytes[i] != b'\\' {
                        i += 1;
                    }
                    s.push_str(&String::from_utf8_lossy(&bytes[start..i]));
                }
            }
            if i < n && bytes[i] == b'"' {
                i += 1;
            }
            s
        } else {
            let start = i;
            while i < n
                && !bytes[i].is_ascii_whitespace()
                && !matches!(bytes[i], b'"' | b'{' | b'}' | b'[' | b']')
            {
                i += 1;
            }
            String::from_utf8_lossy(&bytes[start..i]).into_owned()
        };

        if let Some(k) = pending_key.take() {
            if let Some(cur) = maps.last_mut() {
                cur.push((k, VdfNode::Str(tok)));
            }
        } else {
            pending_key = Some(tok);
        }
    }

    // Close any unclosed blocks gracefully (matches Steam & Python vdf.py)
    while maps.len() > 1 {
        let finished = maps.pop().unwrap_or_default();
        let k = keys.pop().flatten();
        if let Some(key_name) = k {
            if let Some(parent) = maps.last_mut() {
                parent.push((key_name, VdfNode::Map(finished)));
            }
        }
    }
    VdfNode::Map(maps.pop().unwrap_or_default())
}

pub fn load_vdf(path: &Path) -> VdfNode {
    let Ok(meta) = fs::metadata(path) else {
        return VdfNode::Map(Vec::new());
    };
    if meta.len() > MAX_VDF_BYTES {
        return VdfNode::Map(Vec::new());
    }
    let Ok(raw) = fs::read(path) else {
        return VdfNode::Map(Vec::new());
    };
    let text = String::from_utf8_lossy(&raw);
    parse_vdf(&text)
}

/// Parse binary VDF (`shortcuts.vdf`).
pub fn parse_binary_vdf(data: &[u8]) -> VdfNode {
    let mut pos = 0usize;
    parse_bin_block(data, &mut pos, 0).unwrap_or_else(|| VdfNode::Map(Vec::new()))
}

pub fn load_binary_vdf(path: &Path) -> VdfNode {
    let Ok(meta) = fs::metadata(path) else {
        return VdfNode::Map(Vec::new());
    };
    if meta.len() > MAX_VDF_BYTES {
        return VdfNode::Map(Vec::new());
    }
    let Ok(raw) = fs::read(path) else {
        return VdfNode::Map(Vec::new());
    };
    parse_binary_vdf(&raw)
}

fn read_cstr(data: &[u8], pos: &mut usize) -> Option<String> {
    let rem = data.get(*pos..)?;
    let nul = rem.iter().position(|&b| b == 0)?;
    let s = String::from_utf8_lossy(&rem[..nul]).into_owned();
    *pos += nul + 1;
    Some(s)
}

fn parse_bin_block(data: &[u8], pos: &mut usize, depth: usize) -> Option<VdfNode> {
    if depth > 32 {
        return None;
    }
    let mut out = Vec::new();
    while *pos < data.len() {
        let t = data[*pos];
        *pos += 1;
        if t == 8 || t == 11 {
            return Some(VdfNode::Map(out));
        }
        let key = read_cstr(data, pos)?;
        let val = match t {
            0 => parse_bin_block(data, pos, depth + 1)?,
            1 => VdfNode::Str(read_cstr(data, pos)?),
            2 => {
                let b = data.get(*pos..*pos + 4)?;
                *pos += 4;
                VdfNode::Int(i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as i64)
            }
            3 => {
                let _b = data.get(*pos..*pos + 4)?;
                *pos += 4;
                VdfNode::Int(0)
            }
            4 | 6 => {
                let b = data.get(*pos..*pos + 4)?;
                *pos += 4;
                VdfNode::Int(u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as i64)
            }
            7 => {
                let b = data.get(*pos..*pos + 8)?;
                *pos += 8;
                VdfNode::Int(u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]) as i64)
            }
            _ => return None,
        };
        out.push((key, val));
    }
    Some(VdfNode::Map(out))
}

/// Extracted fields from Steam's binary `appcache/appinfo.vdf` (formats 27, 28, 29).
#[derive(Debug, Clone, Default)]
pub struct AppInfoEntry {
    pub name: String,
    pub app_type: String,
    pub oslist: String,
    pub exes: Vec<String>,
}

pub fn load_appinfo(path: &Path) -> HashMap<String, AppInfoEntry> {
    let Ok(meta) = fs::metadata(path) else {
        return HashMap::new();
    };
    if meta.len() > MAX_APPINFO_BYTES || meta.len() < 8 {
        return HashMap::new();
    }
    let Ok(data) = fs::read(path) else {
        return HashMap::new();
    };
    parse_appinfo(&data)
}

pub fn parse_appinfo(data: &[u8]) -> HashMap<String, AppInfoEntry> {
    let mut out = HashMap::new();
    if data.len() < 8 {
        return out;
    }
    let magic = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let ver = match magic {
        0x0756_4427 => 27,
        0x0756_4428 => 28,
        0x0756_4429 => 29,
        _ => return out,
    };
    let mut pos = 8usize;
    let mut end = data.len();
    let mut strings: Option<Vec<String>> = None;

    if ver >= 29 {
        if data.len() < 16 {
            return out;
        }
        let off_i64 = i64::from_le_bytes([
            data[8], data[9], data[10], data[11], data[12], data[13], data[14], data[15],
        ]);
        pos = 16;
        if off_i64 < 16 || (off_i64 as usize) + 4 > data.len() {
            return out;
        }
        let off = off_i64 as usize;
        let count = u32::from_le_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]]) as usize;
        let mut p = off + 4;
        let mut tbl = Vec::with_capacity(count.min(200_000));
        for _ in 0..count {
            if let Some(s) = read_cstr(data, &mut p) {
                tbl.push(s);
            } else {
                break;
            }
        }
        strings = Some(tbl);
        end = off;
    }

    let head = 4 + 4 + 8 + 20 + 4 + if ver >= 28 { 20 } else { 0 };
    while pos + 8 <= end {
        let appid = u32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]);
        let size = u32::from_le_bytes([data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]]) as usize;
        if appid == 0 {
            break;
        }
        let body = pos + 8;
        if body + size > end {
            break;
        }
        if size > head {
            let mut kv_pos = body + head;
            if let Some(node) = parse_appinfo_kv(data, &mut kv_pos, strings.as_deref(), 0) {
                let entry = extract_appinfo_entry(&node);
                out.insert(appid.to_string(), entry);
            }
        }
        pos = body + size;
    }
    out
}

fn parse_appinfo_kv(
    data: &[u8],
    pos: &mut usize,
    strings: Option<&[String]>,
    depth: usize,
) -> Option<VdfNode> {
    if depth > 40 {
        return None;
    }
    let mut out = Vec::new();
    while *pos < data.len() {
        let t = data[*pos];
        *pos += 1;
        if t == 8 || t == 11 {
            return Some(VdfNode::Map(out));
        }
        let key = if let Some(tbl) = strings {
            let b = data.get(*pos..*pos + 4)?;
            *pos += 4;
            let idx = u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize;
            tbl.get(idx).cloned().unwrap_or_else(|| idx.to_string())
        } else {
            read_cstr(data, pos)?
        };
        let val = match t {
            0 => parse_appinfo_kv(data, pos, strings, depth + 1)?,
            1 => VdfNode::Str(read_cstr(data, pos)?),
            2 | 4 | 6 => {
                let b = data.get(*pos..*pos + 4)?;
                *pos += 4;
                VdfNode::Int(i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as i64)
            }
            3 => {
                let _b = data.get(*pos..*pos + 4)?;
                *pos += 4;
                VdfNode::Int(0)
            }
            7 => {
                let b = data.get(*pos..*pos + 8)?;
                *pos += 8;
                VdfNode::Int(u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]) as i64)
            }
            _ => return None,
        };
        out.push((key, val));
    }
    Some(VdfNode::Map(out))
}

fn extract_appinfo_entry(root: &VdfNode) -> AppInfoEntry {
    let mut entry = AppInfoEntry::default();
    if let Some(common) = root.get_path(&["appinfo", "common"]) {
        entry.name = common.get_str("name").unwrap_or("").to_string();
        entry.app_type = common.get_str("type").unwrap_or("").to_lowercase();
        entry.oslist = common.get_str("oslist").unwrap_or("").to_string();
    }
    if let Some(launches) = root.get_path(&["appinfo", "config", "launch"]).and_then(VdfNode::as_map) {
        let mut items: Vec<(u32, &VdfNode)> = launches
            .iter()
            .map(|(k, v)| (k.parse::<u32>().unwrap_or(99), v))
            .collect();
        items.sort_by_key(|(k, _)| *k);
        for (_, ent) in items {
            let Some(exe) = ent.get_str("executable") else {
                continue;
            };
            let osl = ent.get_path(&["config", "oslist"]).and_then(VdfNode::as_str).unwrap_or("");
            if !osl.is_empty() && !osl.contains("windows") {
                continue;
            }
            if exe.to_ascii_lowercase().ends_with(".exe") && !entry.exes.iter().any(|e| e == exe) {
                entry.exes.push(exe.to_string());
            }
        }
    }
    entry
}

/// Escape a VDF string value cleanly.
pub fn vdf_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            _ => out.push(ch),
        }
    }
    out
}

#[derive(Debug, Clone)]
struct SpanBlock {
    key: String,
    open_brace: usize,
    close_brace: usize,
    indent: String,
    values: Vec<(String, usize, usize, usize, usize, bool)>, // (key, line_start, line_end, val_start, val_end, val_quoted)
    children: Vec<SpanBlock>,
}

/// `None` when blocks nest deeper than [`MAX_TEXT_DEPTH`]: such a file is never edited.
fn scan_vdf_spans(raw: &[u8]) -> Option<SpanBlock> {
    let n = raw.len();
    let mut i = 0usize;
    let mut stack: Vec<SpanBlock> = vec![SpanBlock {
        key: String::new(),
        open_brace: 0,
        close_brace: n,
        indent: String::new(),
        values: Vec::new(),
        children: Vec::new(),
    }];
    let mut pending: Option<(String, usize)> = None; // (key, key_line_start)

    while i < n {
        let b = raw[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < n && raw[i + 1] == b'/' {
            while i < n && raw[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'[' {
            i += 1;
            while i < n && raw[i] != b']' && raw[i] != b'\n' {
                i += 1;
            }
            if i < n && raw[i] == b']' {
                i += 1;
            }
            continue;
        }
        if b == b'{' {
            let ob = i;
            i += 1;
            if stack.len() > MAX_TEXT_DEPTH {
                return None;
            }
            let (k, line_start) = pending.take().unwrap_or_else(|| (String::new(), ob));
            let indent = extract_indent(raw, line_start);
            stack.push(SpanBlock {
                key: k,
                open_brace: ob,
                close_brace: n,
                indent,
                values: Vec::new(),
                children: Vec::new(),
            });
            continue;
        }
        if b == b'}' {
            let cb = i;
            i += 1;
            pending = None;
            if stack.len() > 1 {
                let mut blk = stack.pop().unwrap();
                blk.close_brace = cb;
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(blk);
                }
            }
            continue;
        }
        let tok_start = i;
        let tok_str = if b == b'"' {
            i += 1;
            let mut s = String::new();
            while i < n && raw[i] != b'"' {
                if raw[i] == b'\\' && i + 1 < n {
                    i += 1;
                    s.push(raw[i] as char);
                    i += 1;
                } else {
                    // Always advance (a lone trailing backslash would otherwise spin forever).
                    let s0 = i;
                    i += 1;
                    while i < n && raw[i] != b'"' && raw[i] != b'\\' {
                        i += 1;
                    }
                    s.push_str(&String::from_utf8_lossy(&raw[s0..i]));
                }
            }
            if i < n && raw[i] == b'"' {
                i += 1;
            }
            s
        } else {
            while i < n && !raw[i].is_ascii_whitespace() && !matches!(raw[i], b'"' | b'{' | b'}' | b'[' | b']') {
                i += 1;
            }
            String::from_utf8_lossy(&raw[tok_start..i]).into_owned()
        };
        let tok_end = i;

        if let Some((k, k_line_start)) = pending.take() {
            // Skip any trailing `[condition]` on the same line so deletions cover the whole entry cleanly.
            let mut end_scan = tok_end;
            while end_scan < n && matches!(raw[end_scan], b' ' | b'\t') {
                end_scan += 1;
            }
            if end_scan < n && raw[end_scan] == b'[' {
                while end_scan < n && raw[end_scan] != b']' && raw[end_scan] != b'\n' {
                    end_scan += 1;
                }
                if end_scan < n && raw[end_scan] == b']' {
                    end_scan += 1;
                }
            }
            // Find end of line for deletion span
            let mut line_end = end_scan;
            while line_end < n && raw[line_end] != b'\n' {
                line_end += 1;
            }
            if line_end < n && raw[line_end] == b'\n' {
                line_end += 1;
            }
            let (vs, ve, quoted) = if raw.get(tok_start) == Some(&b'"') && tok_end >= tok_start + 2 {
                (tok_start + 1, tok_end - 1, true)
            } else {
                (tok_start, tok_end, false)
            };
            if let Some(cur) = stack.last_mut() {
                cur.values.push((k, k_line_start, line_end, vs, ve, quoted));
            }
        } else {
            let mut ls = tok_start;
            while ls > 0 && raw[ls - 1] != b'\n' {
                ls -= 1;
            }
            pending = Some((tok_str, ls));
        }
    }
    while stack.len() > 1 {
        let blk = stack.pop().unwrap();
        if let Some(parent) = stack.last_mut() {
            parent.children.push(blk);
        }
    }
    stack.pop()
}

fn extract_indent(raw: &[u8], line_start: usize) -> String {
    let mut p = line_start;
    let mut s = String::new();
    while p < raw.len() && (raw[p] == b'\t' || raw[p] == b' ') {
        s.push(raw[p] as char);
        p += 1;
    }
    s
}

fn find_span_block<'a>(root: &'a SpanBlock, path: &[&str]) -> Option<&'a SpanBlock> {
    let mut cur = root;
    for &seg in path {
        cur = cur
            .children
            .iter()
            .rev()
            .find(|c| c.key == seg)
            .or_else(|| cur.children.iter().rev().find(|c| c.key.eq_ignore_ascii_case(seg)))?;
    }
    Some(cur)
}

/// Byte-preserving edit: set (or insert) `"key" "value"` inside a nested block path.
/// If the last path block does not exist yet, inserts it inside its parent block.
pub fn edit_vdf_set_value(raw: &[u8], block_path: &[&str], key: &str, value: Option<&str>) -> Option<Vec<u8>> {
    if block_path.is_empty() {
        return None;
    }
    let root = scan_vdf_spans(raw)?;
    if let Some(blk) = find_span_block(&root, block_path) {
        if let Some((_, line_s, line_e, val_s, val_e, quoted)) = blk
            .values
            .iter()
            .rev()
            .find(|(k, _, _, _, _, _)| k.eq_ignore_ascii_case(key))
        {
            let mut out = Vec::with_capacity(raw.len() + 64);
            if let Some(v) = value {
                out.extend_from_slice(&raw[..*val_s]);
                if *quoted {
                    out.extend_from_slice(vdf_escape(v).as_bytes());
                } else {
                    out.push(b'"');
                    out.extend_from_slice(vdf_escape(v).as_bytes());
                    out.push(b'"');
                }
                out.extend_from_slice(&raw[*val_e..]);
            } else {
                // Delete key line cleanly
                out.extend_from_slice(&raw[..*line_s]);
                out.extend_from_slice(&raw[*line_e..]);
            }
            return Some(out);
        }
        // Key not present yet
        let v = value?;
        let child_ind = format!("{}\t", blk.indent);
        let insert_pos = blk.close_brace;
        // Insert before closing brace's line indent
        let mut ls = insert_pos;
        while ls > blk.open_brace && raw[ls - 1] != b'\n' {
            ls -= 1;
        }
        let mut out = Vec::with_capacity(raw.len() + 128);
        out.extend_from_slice(&raw[..ls]);
        let line = format!("{child_ind}\"{key}\"\t\t\"{}\"\n", vdf_escape(v));
        out.extend_from_slice(line.as_bytes());
        out.extend_from_slice(&raw[ls..]);
        return Some(out);
    }

    // Last block missing: try inserting under parent block
    let v = value?;
    let parent_path = &block_path[..block_path.len() - 1];
    let leaf = block_path[block_path.len() - 1];
    let parent = find_span_block(&root, parent_path)?;
    let blk_ind = format!("{}\t", parent.indent);
    let key_ind = format!("{blk_ind}\t");
    let mut ls = parent.close_brace;
    while ls > parent.open_brace && raw[ls - 1] != b'\n' {
        ls -= 1;
    }
    let mut out = Vec::with_capacity(raw.len() + 200);
    out.extend_from_slice(&raw[..ls]);
    let chunk = format!(
        "{blk_ind}\"{leaf}\"\n{blk_ind}{{\n{key_ind}\"{key}\"\t\t\"{}\"\n{blk_ind}}}\n",
        vdf_escape(v)
    );
    out.extend_from_slice(chunk.as_bytes());
    out.extend_from_slice(&raw[ls..]);
    Some(out)
}

#[cfg(test)]
mod chaos_tests {
    use super::*;

    /// Deterministic pseudo-random bytes (no external crates, reproducible failures).
    fn noise(seed: u64, len: usize, alphabet: &[u8]) -> Vec<u8> {
        let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                alphabet[(x % alphabet.len() as u64) as usize]
            })
            .collect()
    }

    #[test]
    fn text_parser_and_editor_survive_malformed_input() {
        let alpha = b"{}\"\\/ \n\tab\xc3\xbf0";
        let sample = b"\"Root\"\n{\n\t\"Apps\"\n\t{\n\t\t\"570\"\t\"x\"\n\t}\n}\n";
        let mut inputs: Vec<Vec<u8>> = (0..400).map(|s| noise(s, (s as usize * 7) % 300, alpha)).collect();
        for cut in 0..sample.len() {
            inputs.push(sample[..cut].to_vec());
        }
        inputs.push(b"\"unterminated".to_vec());
        // Regression: a truncated file ending in a backslash inside a quote used to hang.
        inputs.push(b"\"Root\" { \"k\" \"v\\".to_vec());
        inputs.push(b"\"\\".to_vec());
        let parsed = parse_vdf("\"Root\" { \"k\" \"ab\\");
        assert_eq!(parsed.get_path(&["Root", "k"]).and_then(|n| n.as_str()), Some("ab\\"));
        inputs.push(b"}}}}{{{{".to_vec());
        inputs.push("{".repeat(20_000).into_bytes());
        for raw in &inputs {
            let text = String::from_utf8_lossy(raw);
            let _ = parse_vdf(&text);
            for path in [&["Root"][..], &["Root", "Apps"], &["Root", "Missing"], &["a"]] {
                let _ = edit_vdf_set_value(raw, path, "LaunchOptions", Some("x \"y\" \\z"));
                let _ = edit_vdf_set_value(raw, path, "570", None);
            }
        }
        assert!(edit_vdf_set_value(sample, &[], "k", Some("v")).is_none());
        // Over-deep files are parsed flat and never edited.
        let deep = format!("\"Root\" {}{}", "{".repeat(5000), "}".repeat(5000));
        assert!(edit_vdf_set_value(deep.as_bytes(), &["Root"], "k", Some("v")).is_none());
        let flat = parse_vdf(&format!("\"a\" {} \"k\" \"v\" {} \"b\" \"c\"", "{".repeat(300), "}".repeat(300)));
        assert_eq!(flat.get_path(&["b"]).and_then(|n| n.as_str()), Some("c"));
    }

    #[test]
    fn binary_and_appinfo_parsers_survive_garbage() {
        let alpha: Vec<u8> = (0..=255).collect();
        for s in 0..300u64 {
            let data = noise(s, (s as usize * 13) % 512, &alpha);
            let _ = parse_binary_vdf(&data);
            let _ = parse_appinfo(&data);
            for magic in [0x0756_4427u32, 0x0756_4428, 0x0756_4429] {
                let mut d = magic.to_le_bytes().to_vec();
                d.extend_from_slice(&data);
                let _ = parse_appinfo(&d);
            }
        }
        // v29 with a string-table offset pointing far past the end.
        let mut d = 0x0756_4429u32.to_le_bytes().to_vec();
        d.extend_from_slice(&[0; 4]);
        d.extend_from_slice(&i64::MAX.to_le_bytes());
        assert!(parse_appinfo(&d).is_empty());
        // Deep binary nesting is depth-limited instead of overflowing the stack.
        let mut deep = Vec::new();
        for _ in 0..10_000 {
            deep.extend_from_slice(&[0, b'k', 0]);
        }
        let _ = parse_binary_vdf(&deep);
    }

    #[test]
    fn edit_vdf_handles_conditions_and_unquoted_values() {
        let src = b"\"Apps\"\n{\n\t\"570\" [$LINUX]\n\t{\n\t\tLaunchOptions foo [$LINUX]\n\t}\n}\n";
        let updated = edit_vdf_set_value(
            src,
            &["Apps", "570"],
            "LaunchOptions",
            Some("nfua-games --run %command%"),
        )
        .expect("updated vdf");
        let txt = String::from_utf8_lossy(&updated);
        assert!(
            txt.contains("\"nfua-games --run %command%\""),
            "unquoted value must be wrapped in quotes:\n{txt}"
        );
        let parsed = parse_vdf(&txt);
        assert_eq!(
            parsed
                .get_path(&["Apps", "570", "LaunchOptions"])
                .and_then(VdfNode::as_str),
            Some("nfua-games --run %command%")
        );
    }
}
