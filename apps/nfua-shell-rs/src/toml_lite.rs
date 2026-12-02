//! Zero-dependency TOML parser covering all syntax used by `apps.toml`,
//! `units.toml`, `config.toml`, and `package.toml`.

use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Str(String),
    Int(i64),
    Float(f64),
    Bool(bool),
    Array(Vec<Value>),
    Table(BTreeMap<String, Value>),
}

impl Value {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Value::Int(i) => Some(*i),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Float(f) => Some(*f),
            Value::Int(i) => Some(*i as f64),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[Value]> {
        match self {
            Value::Array(a) => Some(a.as_slice()),
            _ => None,
        }
    }

    pub fn as_table(&self) -> Option<&BTreeMap<String, Value>> {
        match self {
            Value::Table(t) => Some(t),
            _ => None,
        }
    }

    #[cfg(test)]
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.as_table().and_then(|t| t.get(key))
    }

    pub fn str_vec(&self) -> Vec<String> {
        match self {
            Value::Array(a) => a.iter().filter_map(|v| v.as_str().map(String::from)).collect(),
            Value::Str(s) => vec![s.clone()],
            _ => Vec::new(),
        }
    }
}

pub type Table = BTreeMap<String, Value>;

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
    line: usize,
}

impl<'a> Parser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
            line: 1,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<u8> {
        self.bytes.get(self.pos + offset).copied()
    }

    fn advance(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.pos += 1;
        if b == b'\n' {
            self.line += 1;
        }
        Some(b)
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            if b == b' ' || b == b'\t' || b == b'\r' {
                self.advance();
            } else {
                break;
            }
        }
    }

    fn skip_ws_and_comments(&mut self) {
        loop {
            match self.peek() {
                Some(b' ' | b'\t' | b'\r' | b'\n') => {
                    self.advance();
                }
                Some(b'#') => {
                    while let Some(b) = self.advance() {
                        if b == b'\n' {
                            break;
                        }
                    }
                }
                _ => break,
            }
        }
    }

    fn skip_line_rest(&mut self) -> Result<(), String> {
        self.skip_ws();
        match self.peek() {
            None => Ok(()),
            Some(b'\n') => {
                self.advance();
                Ok(())
            }
            Some(b'#') => {
                while let Some(b) = self.advance() {
                    if b == b'\n' {
                        break;
                    }
                }
                Ok(())
            }
            Some(c) => Err(format!("line {}: unexpected char '{}'", self.line, c as char)),
        }
    }

    fn parse_basic_string(&mut self, multiline: bool) -> Result<String, String> {
        if multiline && self.peek() == Some(b'\n') {
            self.advance();
        } else if multiline && self.peek() == Some(b'\r') && self.peek_at(1) == Some(b'\n') {
            self.advance();
            self.advance();
        }
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            if multiline
                && self.peek() == Some(b'"')
                && self.peek_at(1) == Some(b'"')
                && self.peek_at(2) == Some(b'"')
            {
                self.advance();
                self.advance();
                self.advance();
                while self.peek() == Some(b'"') {
                    out.push('"');
                    self.advance();
                }
                return Ok(out);
            }
            let b = self.advance().unwrap();
            if !multiline && b == b'"' {
                return Ok(out);
            }
            if !multiline && b == b'\n' {
                return Err(format!("line {}: unterminated string", self.line));
            }
            if b == b'\\' {
                let esc = self
                    .advance()
                    .ok_or_else(|| format!("line {}: unterminated escape", self.line))?;
                match esc {
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000c}'),
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'u' | b'U' => {
                        let n = if esc == b'u' { 4 } else { 8 };
                        if self.pos + n > self.bytes.len() {
                            return Err(format!("line {}: truncated unicode escape", self.line));
                        }
                        let hex = std::str::from_utf8(&self.bytes[self.pos..self.pos + n])
                            .map_err(|_| format!("line {}: invalid unicode escape", self.line))?;
                        let cp = u32::from_str_radix(hex, 16)
                            .map_err(|_| format!("line {}: invalid hex escape", self.line))?;
                        let ch = char::from_u32(cp)
                            .ok_or_else(|| format!("line {}: invalid codepoint", self.line))?;
                        self.pos += n;
                        out.push(ch);
                    }
                    b'\n' | b'\r' | b' ' | b'\t' if multiline => {
                        while let Some(c) = self.peek() {
                            if matches!(c, b' ' | b'\t' | b'\r' | b'\n') {
                                self.advance();
                            } else {
                                break;
                            }
                        }
                    }
                    other => {
                        return Err(format!(
                            "line {}: unknown escape \\{}",
                            self.line, other as char
                        ));
                    }
                }
            } else {
                // Handle UTF-8 multi-byte characters cleanly.
                let start = self.pos - 1;
                let width = utf8_width(b);
                if start + width > self.bytes.len() {
                    return Err(format!("line {}: truncated utf-8", self.line));
                }
                let s = std::str::from_utf8(&self.bytes[start..start + width])
                    .map_err(|_| format!("line {}: invalid utf-8", self.line))?;
                self.pos = start + width;
                out.push_str(s);
            }
        }
        Err(format!("line {}: unterminated string", self.line))
    }

    fn parse_literal_string(&mut self, multiline: bool) -> Result<String, String> {
        if multiline && self.peek() == Some(b'\n') {
            self.advance();
        } else if multiline && self.peek() == Some(b'\r') && self.peek_at(1) == Some(b'\n') {
            self.advance();
            self.advance();
        }
        let start = self.pos;
        while self.pos < self.bytes.len() {
            if multiline
                && self.peek() == Some(b'\'')
                && self.peek_at(1) == Some(b'\'')
                && self.peek_at(2) == Some(b'\'')
            {
                let s = std::str::from_utf8(&self.bytes[start..self.pos])
                    .map_err(|_| format!("line {}: invalid utf-8", self.line))?
                    .to_string();
                self.advance();
                self.advance();
                self.advance();
                return Ok(s);
            }
            let b = self.advance().unwrap();
            if !multiline && b == b'\'' {
                let s = std::str::from_utf8(&self.bytes[start..self.pos - 1])
                    .map_err(|_| format!("line {}: invalid utf-8", self.line))?
                    .to_string();
                return Ok(s);
            }
            if !multiline && b == b'\n' {
                return Err(format!("line {}: unterminated literal string", self.line));
            }
        }
        Err(format!("line {}: unterminated literal string", self.line))
    }

    fn parse_string(&mut self) -> Result<String, String> {
        match self.peek() {
            Some(b'"') => {
                if self.peek_at(1) == Some(b'"') && self.peek_at(2) == Some(b'"') {
                    self.advance();
                    self.advance();
                    self.advance();
                    self.parse_basic_string(true)
                } else {
                    self.advance();
                    self.parse_basic_string(false)
                }
            }
            Some(b'\'') => {
                if self.peek_at(1) == Some(b'\'') && self.peek_at(2) == Some(b'\'') {
                    self.advance();
                    self.advance();
                    self.advance();
                    self.parse_literal_string(true)
                } else {
                    self.advance();
                    self.parse_literal_string(false)
                }
            }
            _ => Err(format!("line {}: expected string", self.line)),
        }
    }

    fn parse_key_part(&mut self) -> Result<String, String> {
        self.skip_ws();
        match self.peek() {
            Some(b'"') | Some(b'\'') => self.parse_string(),
            Some(_) => {
                let start = self.pos;
                while let Some(b) = self.peek() {
                    if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' {
                        self.advance();
                    } else {
                        break;
                    }
                }
                if self.pos == start {
                    return Err(format!("line {}: expected key", self.line));
                }
                Ok(std::str::from_utf8(&self.bytes[start..self.pos])
                    .unwrap()
                    .to_string())
            }
            None => Err(format!("line {}: unexpected eof in key", self.line)),
        }
    }

    fn parse_dotted_key(&mut self) -> Result<Vec<String>, String> {
        let mut parts = vec![self.parse_key_part()?];
        loop {
            self.skip_ws();
            if self.peek() == Some(b'.') {
                self.advance();
                parts.push(self.parse_key_part()?);
            } else {
                break;
            }
        }
        Ok(parts)
    }

    fn parse_value(&mut self) -> Result<Value, String> {
        self.skip_ws();
        match self.peek() {
            Some(b'"') | Some(b'\'') => Ok(Value::Str(self.parse_string()?)),
            Some(b'[') => self.parse_array(),
            Some(b'{') => self.parse_inline_table(),
            Some(_) => self.parse_bare_value(),
            None => Err(format!("line {}: expected value", self.line)),
        }
    }

    fn parse_array(&mut self) -> Result<Value, String> {
        self.advance(); // '['
        let mut items = Vec::new();
        loop {
            self.skip_ws_and_comments();
            if self.peek() == Some(b']') {
                self.advance();
                return Ok(Value::Array(items));
            }
            let val = self.parse_value()?;
            items.push(val);
            self.skip_ws_and_comments();
            match self.peek() {
                Some(b',') => {
                    self.advance();
                }
                Some(b']') => {
                    self.advance();
                    return Ok(Value::Array(items));
                }
                _ => {
                    return Err(format!(
                        "line {}: expected ',' or ']' in array",
                        self.line
                    ));
                }
            }
        }
    }

    fn parse_inline_table(&mut self) -> Result<Value, String> {
        self.advance(); // '{'
        let mut tbl = BTreeMap::new();
        loop {
            self.skip_ws_and_comments();
            if self.peek() == Some(b'}') {
                self.advance();
                return Ok(Value::Table(tbl));
            }
            let key = self.parse_dotted_key()?;
            self.skip_ws();
            if self.advance() != Some(b'=') {
                return Err(format!("line {}: expected '=' in inline table", self.line));
            }
            let val = self.parse_value()?;
            insert_dotted(&mut tbl, &key, val)?;
            self.skip_ws_and_comments();
            match self.peek() {
                Some(b',') => {
                    self.advance();
                }
                Some(b'}') => {
                    self.advance();
                    return Ok(Value::Table(tbl));
                }
                _ => {
                    return Err(format!(
                        "line {}: expected ',' or '}}' in inline table",
                        self.line
                    ));
                }
            }
        }
    }

    fn parse_bare_value(&mut self) -> Result<Value, String> {
        let start = self.pos;
        while let Some(b) = self.peek() {
            if matches!(
                b,
                b' ' | b'\t' | b'\r' | b'\n' | b'#' | b',' | b']' | b'}'
            ) {
                break;
            }
            self.advance();
        }
        let raw = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| format!("line {}: invalid utf-8", self.line))?;
        match raw {
            "true" => Ok(Value::Bool(true)),
            "false" => Ok(Value::Bool(false)),
            _ => {
                let clean: String = raw.chars().filter(|&c| c != '_').collect();
                if let Some(hex) = clean.strip_prefix("0x") {
                    i64::from_str_radix(hex, 16)
                        .map(Value::Int)
                        .map_err(|_| format!("line {}: bad hex int '{}'", self.line, raw))
                } else if let Some(oct) = clean.strip_prefix("0o") {
                    i64::from_str_radix(oct, 8)
                        .map(Value::Int)
                        .map_err(|_| format!("line {}: bad octal int '{}'", self.line, raw))
                } else if let Some(bin) = clean.strip_prefix("0b") {
                    i64::from_str_radix(bin, 2)
                        .map(Value::Int)
                        .map_err(|_| format!("line {}: bad bin int '{}'", self.line, raw))
                } else if clean.contains('.') || clean.contains('e') || clean.contains('E') {
                    clean
                        .parse::<f64>()
                        .map(Value::Float)
                        .map_err(|_| format!("line {}: bad float '{}'", self.line, raw))
                } else {
                    clean
                        .parse::<i64>()
                        .map(Value::Int)
                        .map_err(|_| format!("line {}: bad value '{}'", self.line, raw))
                }
            }
        }
    }
}

fn utf8_width(first: u8) -> usize {
    if first < 0x80 {
        1
    } else if first & 0xE0 == 0xC0 {
        2
    } else if first & 0xF0 == 0xE0 {
        3
    } else {
        4
    }
}

fn insert_dotted(tbl: &mut Table, keys: &[String], val: Value) -> Result<(), String> {
    if keys.is_empty() {
        return Err("empty key".into());
    }
    if keys.len() == 1 {
        tbl.insert(keys[0].clone(), val);
        return Ok(());
    }
    let entry = tbl
        .entry(keys[0].clone())
        .or_insert_with(|| Value::Table(BTreeMap::new()));
    match entry {
        Value::Table(sub) => insert_dotted(sub, &keys[1..], val),
        Value::Array(arr) => {
            if let Some(Value::Table(sub)) = arr.last_mut() {
                insert_dotted(sub, &keys[1..], val)
            } else {
                Err(format!("cannot index into non-table '{}'", keys[0]))
            }
        }
        _ => Err(format!("key '{}' is not a table", keys[0])),
    }
}

#[derive(Clone)]
enum PathSeg {
    Key(String),
    ArrayLast(String),
}

fn resolve_mut<'a>(root: &'a mut Table, path: &[PathSeg]) -> Result<&'a mut Table, String> {
    let mut cur = root;
    for seg in path {
        match seg {
            PathSeg::Key(k) => {
                let entry = cur
                    .entry(k.clone())
                    .or_insert_with(|| Value::Table(BTreeMap::new()));
                cur = match entry {
                    Value::Table(t) => t,
                    Value::Array(a) => match a.last_mut() {
                        Some(Value::Table(t)) => t,
                        _ => return Err(format!("'{}' is not a table", k)),
                    },
                    _ => return Err(format!("'{}' is not a table", k)),
                };
            }
            PathSeg::ArrayLast(k) => {
                let entry = cur
                    .get_mut(k)
                    .ok_or_else(|| format!("missing array '{}'", k))?;
                cur = match entry {
                    Value::Array(a) => match a.last_mut() {
                        Some(Value::Table(t)) => t,
                        _ => return Err(format!("array '{}' last item not table", k)),
                    },
                    _ => return Err(format!("'{}' is not an array", k)),
                };
            }
        }
    }
    Ok(cur)
}

pub fn parse(input: &str) -> Result<Table, String> {
    let mut p = Parser::new(input);
    let mut root: Table = BTreeMap::new();
    let mut cur_path: Vec<PathSeg> = Vec::new();

    loop {
        p.skip_ws_and_comments();
        let Some(b) = p.peek() else {
            break;
        };
        if b == b'[' {
            let is_array = p.peek_at(1) == Some(b'[');
            p.advance();
            if is_array {
                p.advance();
            }
            let keys = p.parse_dotted_key()?;
            p.skip_ws();
            if is_array {
                if p.advance() != Some(b']') || p.advance() != Some(b']') {
                    return Err(format!("line {}: expected ']]'", p.line));
                }
            } else if p.advance() != Some(b']') {
                return Err(format!("line {}: expected ']'", p.line));
            }
            p.skip_line_rest()?;

            if is_array {
                // Walk parents; last element appends a new table to the array.
                let mut new_path = Vec::new();
                let mut cur = &mut root;
                for k in &keys[..keys.len() - 1] {
                    let entry = cur
                        .entry(k.clone())
                        .or_insert_with(|| Value::Table(BTreeMap::new()));
                    match entry {
                        Value::Table(t) => {
                            new_path.push(PathSeg::Key(k.clone()));
                            cur = t;
                        }
                        Value::Array(a) => {
                            new_path.push(PathSeg::ArrayLast(k.clone()));
                            cur = match a.last_mut() {
                                Some(Value::Table(t)) => t,
                                _ => return Err(format!("'{}' is not a table array", k)),
                            };
                        }
                        _ => return Err(format!("'{}' is not a table", k)),
                    }
                }
                let last = keys.last().unwrap();
                let arr_val = cur
                    .entry(last.clone())
                    .or_insert_with(|| Value::Array(Vec::new()));
                match arr_val {
                    Value::Array(a) => a.push(Value::Table(BTreeMap::new())),
                    _ => return Err(format!("'{}' is not an array of tables", last)),
                }
                new_path.push(PathSeg::ArrayLast(last.clone()));
                cur_path = new_path;
            } else {
                let mut new_path = Vec::new();
                let mut cur = &mut root;
                for k in &keys {
                    let entry = cur
                        .entry(k.clone())
                        .or_insert_with(|| Value::Table(BTreeMap::new()));
                    match entry {
                        Value::Table(t) => {
                            new_path.push(PathSeg::Key(k.clone()));
                            cur = t;
                        }
                        Value::Array(a) => {
                            new_path.push(PathSeg::ArrayLast(k.clone()));
                            cur = match a.last_mut() {
                                Some(Value::Table(t)) => t,
                                _ => return Err(format!("'{}' is not a table", k)),
                            };
                        }
                        _ => return Err(format!("'{}' is not a table", k)),
                    }
                }
                cur_path = new_path;
            }
        } else {
            let keys = p.parse_dotted_key()?;
            p.skip_ws();
            if p.advance() != Some(b'=') {
                return Err(format!("line {}: expected '='", p.line));
            }
            let val = p.parse_value()?;
            p.skip_line_rest()?;
            let target = resolve_mut(&mut root, &cur_path)?;
            insert_dotted(target, &keys, val)?;
        }
    }

    Ok(root)
}
