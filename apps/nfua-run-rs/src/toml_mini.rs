//! Minimal zero-dependency TOML parser for `names.toml` (and user overrides in
//! `~/.config/nfua/run/names.toml`).
//!
//! Supports `[section]` tables, quoted/bare keys, strings (with escapes), booleans,
//! nested arrays (multiline), inline tables `{ k = v, ... }`, and `#` comments.
//! Outputs `serde_json::Map<String, serde_json::Value>` so it integrates seamlessly
//! with `--table` JSON output and recursive table merging.

use serde_json::{Map, Value};

/// Parse a TOML document into a JSON object map.
pub fn parse_toml(input: &str) -> Result<Map<String, Value>, String> {
    let mut root = Map::new();
    let mut section: Option<String> = None;

    let bytes = input.as_bytes();
    let mut pos = 0usize;

    while pos < bytes.len() {
        skip_ws_and_comments(bytes, &mut pos);
        if pos >= bytes.len() {
            break;
        }
        if bytes[pos] == b'[' {
            pos += 1;
            skip_inline_ws(bytes, &mut pos);
            let name = parse_key(bytes, &mut pos)?;
            skip_inline_ws(bytes, &mut pos);
            if pos >= bytes.len() || bytes[pos] != b']' {
                return Err(format!("expected ']' at byte {pos}"));
            }
            pos += 1;
            skip_to_eol(bytes, &mut pos);
            section = Some(name.clone());
            root.entry(name).or_insert_with(|| Value::Object(Map::new()));
            continue;
        }

        let key = parse_key(bytes, &mut pos)?;
        skip_inline_ws(bytes, &mut pos);
        if pos >= bytes.len() || bytes[pos] != b'=' {
            return Err(format!("expected '=' after key {key:?} at byte {pos}"));
        }
        pos += 1;
        skip_inline_ws(bytes, &mut pos);
        let val = parse_value(bytes, &mut pos)?;
        skip_to_eol(bytes, &mut pos);

        if let Some(ref sec) = section {
            if let Some(Value::Object(map)) = root.get_mut(sec) {
                map.insert(key, val);
            }
        } else {
            root.insert(key, val);
        }
    }

    Ok(root)
}

/// Recursively merge `over` on top of `base` (tables merge key-by-key; scalars/arrays replace).
pub fn merge_tables(base: &mut Map<String, Value>, over: Map<String, Value>) {
    for (k, v) in over {
        if let Value::Object(over_obj) = v {
            if let Some(Value::Object(base_obj)) = base.get_mut(&k) {
                merge_tables(base_obj, over_obj);
                continue;
            }
            base.insert(k, Value::Object(over_obj));
        } else {
            base.insert(k, v);
        }
    }
}

fn skip_inline_ws(b: &[u8], pos: &mut usize) {
    while *pos < b.len() && matches!(b[*pos], b' ' | b'\t') {
        *pos += 1;
    }
}

fn skip_ws_and_comments(b: &[u8], pos: &mut usize) {
    loop {
        while *pos < b.len() && matches!(b[*pos], b' ' | b'\t' | b'\r' | b'\n') {
            *pos += 1;
        }
        if *pos < b.len() && b[*pos] == b'#' {
            while *pos < b.len() && b[*pos] != b'\n' {
                *pos += 1;
            }
        } else {
            break;
        }
    }
}

fn skip_to_eol(b: &[u8], pos: &mut usize) {
    skip_inline_ws(b, pos);
    if *pos < b.len() && b[*pos] == b'#' {
        while *pos < b.len() && b[*pos] != b'\n' {
            *pos += 1;
        }
    }
    if *pos < b.len() && b[*pos] == b'\r' {
        *pos += 1;
    }
    if *pos < b.len() && b[*pos] == b'\n' {
        *pos += 1;
    }
}

fn parse_key(b: &[u8], pos: &mut usize) -> Result<String, String> {
    if *pos >= b.len() {
        return Err("unexpected EOF while parsing key".into());
    }
    if b[*pos] == b'"' || b[*pos] == b'\'' {
        return parse_string(b, pos);
    }
    let start = *pos;
    while *pos < b.len() {
        let c = b[*pos];
        if c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-') {
            *pos += 1;
        } else {
            break;
        }
    }
    if *pos == start {
        return Err(format!("empty key at byte {start}"));
    }
    Ok(String::from_utf8_lossy(&b[start..*pos]).into_owned())
}

fn parse_string(b: &[u8], pos: &mut usize) -> Result<String, String> {
    let quote = b[*pos];
    *pos += 1;
    let mut out = String::new();
    if quote == b'\'' {
        while *pos < b.len() && b[*pos] != b'\'' {
            out.push(b[*pos] as char);
            *pos += 1;
        }
        if *pos >= b.len() {
            return Err("unterminated literal string".into());
        }
        *pos += 1;
        return Ok(out);
    }
    let start_pos = *pos;
    while *pos < b.len() {
        let c = b[*pos];
        if c == b'"' {
            *pos += 1;
            return Ok(out);
        }
        if c == b'\\' {
            *pos += 1;
            if *pos >= b.len() {
                return Err("unterminated escape".into());
            }
            match b[*pos] {
                b'"' => out.push('"'),
                b'\\' => out.push('\\'),
                b'n' => out.push('\n'),
                b'r' => out.push('\r'),
                b't' => out.push('\t'),
                other => out.push(other as char),
            }
            *pos += 1;
        } else {
            // Preserve UTF-8 sequences cleanly
            let rest = &b[*pos..];
            let s = std::str::from_utf8(rest)
                .map_err(|_| format!("invalid UTF-8 in string near byte {start_pos}"))?;
            let ch = s.chars().next().unwrap();
            out.push(ch);
            *pos += ch.len_utf8();
        }
    }
    Err("unterminated double-quoted string".into())
}

fn parse_value(b: &[u8], pos: &mut usize) -> Result<Value, String> {
    skip_inline_ws(b, pos);
    if *pos >= b.len() {
        return Err("unexpected EOF while parsing value".into());
    }
    match b[*pos] {
        b'"' | b'\'' => Ok(Value::String(parse_string(b, pos)?)),
        b'[' => parse_array(b, pos),
        b'{' => parse_inline_table(b, pos),
        _ => {
            let start = *pos;
            while *pos < b.len()
                && !matches!(b[*pos], b',' | b']' | b'}' | b'#' | b'\r' | b'\n' | b' ' | b'\t')
            {
                *pos += 1;
            }
            let tok = std::str::from_utf8(&b[start..*pos])
                .map_err(|_| "invalid utf8 token".to_string())?;
            match tok {
                "true" => Ok(Value::Bool(true)),
                "false" => Ok(Value::Bool(false)),
                _ => {
                    if let Ok(n) = tok.parse::<i64>() {
                        Ok(Value::Number(n.into()))
                    } else if let Ok(f) = tok.parse::<f64>() {
                        Ok(serde_json::Number::from_f64(f)
                            .map(Value::Number)
                            .unwrap_or_else(|| Value::String(tok.to_string())))
                    } else {
                        Ok(Value::String(tok.to_string()))
                    }
                }
            }
        }
    }
}

fn parse_array(b: &[u8], pos: &mut usize) -> Result<Value, String> {
    *pos += 1; // skip '['
    let mut items = Vec::new();
    loop {
        skip_ws_and_comments(b, pos);
        if *pos >= b.len() {
            return Err("unterminated array".into());
        }
        if b[*pos] == b']' {
            *pos += 1;
            return Ok(Value::Array(items));
        }
        items.push(parse_value(b, pos)?);
        skip_ws_and_comments(b, pos);
        if *pos < b.len() && b[*pos] == b',' {
            *pos += 1;
        }
    }
}

fn parse_inline_table(b: &[u8], pos: &mut usize) -> Result<Value, String> {
    *pos += 1; // skip '{'
    let mut map = Map::new();
    loop {
        skip_ws_and_comments(b, pos);
        if *pos >= b.len() {
            return Err("unterminated inline table".into());
        }
        if b[*pos] == b'}' {
            *pos += 1;
            return Ok(Value::Object(map));
        }
        let key = parse_key(b, pos)?;
        skip_inline_ws(b, pos);
        if *pos >= b.len() || b[*pos] != b'=' {
            return Err(format!("expected '=' in inline table for {key:?}"));
        }
        *pos += 1;
        let val = parse_value(b, pos)?;
        map.insert(key, val);
        skip_ws_and_comments(b, pos);
        if *pos < b.len() && b[*pos] == b',' {
            *pos += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_shipped_names_toml() {
        let raw = include_str!("../assets/names.toml");
        let parsed = parse_toml(raw).expect("shipped names.toml must parse cleanly");
        assert!(parsed.get("apps").and_then(Value::as_object).is_some());
        assert!(parsed.get("names").and_then(Value::as_object).is_some());
        assert!(parsed.get("control").and_then(Value::as_object).is_some());
        assert!(parsed.get("ms_settings").and_then(Value::as_object).is_some());
        assert!(parsed.get("settings").and_then(Value::as_object).is_some());
        assert!(parsed.get("shell").and_then(Value::as_object).is_some());
        assert!(parsed.get("variables").and_then(Value::as_object).is_some());
        assert!(parsed.get("url").and_then(Value::as_object).is_some());
        assert!(parsed.get("gui").and_then(Value::as_object).is_some());

        let perfmon = parsed["names"]["perfmon"].as_object().unwrap();
        assert_eq!(perfmon["app"].as_str(), Some("perfmon"));
        assert_eq!(perfmon["with"]["/res"].as_str(), Some("resmon"));
        assert_eq!(
            parsed["names"]["gpedit"]["unavailable"].as_str(),
            Some("There is no Group Policy here.")
        );
    }
}
