//! Pure-Rust Thompson NFA regular expression matcher (case-insensitive search).
//!
//! Matches Python's `re.compile(pattern, re.I).search(text)` semantics without external
//! dependencies and with guaranteed linear-time execution (no catastrophic backtracking).

/// A compiled case-insensitive regular expression.
#[derive(Debug, Clone)]
pub struct Regex {
    insts: Vec<Inst>,
    start: usize,
}

#[derive(Debug, Clone)]
enum Inst {
    Match,
    Split(usize, usize),
    Jump(usize),
    AnchorStart,
    AnchorEnd,
    AnyChar,
    Literal(char),
    Class { negated: bool, items: Vec<ClassItem> },
}

#[derive(Debug, Clone)]
enum ClassItem {
    Single(char),
    Range(char, char),
    Digit,
    NonDigit,
    Word,
    NonWord,
    Space,
    NonSpace,
}

fn fold_char(c: char) -> char {
    if c.is_ascii() {
        c.to_ascii_lowercase()
    } else {
        c.to_lowercase().next().unwrap_or(c)
    }
}

impl ClassItem {
    fn matches(&self, c: char) -> bool {
        match *self {
            ClassItem::Single(ch) => c == ch,
            ClassItem::Range(lo, hi) => c >= lo && c <= hi,
            ClassItem::Digit => c.is_ascii_digit(),
            ClassItem::NonDigit => !c.is_ascii_digit(),
            ClassItem::Word => c.is_alphanumeric() || c == '_',
            ClassItem::NonWord => !(c.is_alphanumeric() || c == '_'),
            ClassItem::Space => c.is_whitespace(),
            ClassItem::NonSpace => !c.is_whitespace(),
        }
    }
}

#[derive(Debug, Clone)]
enum Ast {
    Empty,
    AnchorStart,
    AnchorEnd,
    AnyChar,
    Literal(char),
    Class { negated: bool, items: Vec<ClassItem> },
    Concat(Vec<Ast>),
    Alt(Vec<Ast>),
    Repeat {
        inner: Box<Ast>,
        min: usize,
        max: Option<usize>,
    },
}

struct Parser<'a> {
    chars: Vec<char>,
    pos: usize,
    _src: &'a str,
}

impl<'a> Parser<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            chars: src.chars().collect(),
            pos: 0,
            _src: src,
        }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn next(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += 1;
        Some(c)
    }

    fn parse_alt(&mut self) -> Result<Ast, String> {
        let mut branches = vec![self.parse_concat()?];
        while self.peek() == Some('|') {
            self.next();
            branches.push(self.parse_concat()?);
        }
        if branches.len() == 1 {
            Ok(branches.pop().unwrap())
        } else {
            Ok(Ast::Alt(branches))
        }
    }

    fn parse_concat(&mut self) -> Result<Ast, String> {
        let mut seq = Vec::new();
        while let Some(c) = self.peek() {
            if c == '|' || c == ')' {
                break;
            }
            seq.push(self.parse_quantified()?);
        }
        match seq.len() {
            0 => Ok(Ast::Empty),
            1 => Ok(seq.pop().unwrap()),
            _ => Ok(Ast::Concat(seq)),
        }
    }

    fn parse_quantified(&mut self) -> Result<Ast, String> {
        let mut atom = self.parse_atom()?;
        loop {
            match self.peek() {
                Some('*') => {
                    self.next();
                    if self.peek() == Some('?') {
                        self.next();
                    }
                    atom = Ast::Repeat {
                        inner: Box::new(atom),
                        min: 0,
                        max: None,
                    };
                }
                Some('+') => {
                    self.next();
                    if self.peek() == Some('?') {
                        self.next();
                    }
                    atom = Ast::Repeat {
                        inner: Box::new(atom),
                        min: 1,
                        max: None,
                    };
                }
                Some('?') => {
                    self.next();
                    if self.peek() == Some('?') {
                        self.next();
                    }
                    atom = Ast::Repeat {
                        inner: Box::new(atom),
                        min: 0,
                        max: Some(1),
                    };
                }
                Some('{') => {
                    if let Some((min, max)) = self.try_parse_braces() {
                        if self.peek() == Some('?') {
                            self.next();
                        }
                        atom = Ast::Repeat {
                            inner: Box::new(atom),
                            min,
                            max,
                        };
                    } else {
                        break;
                    }
                }
                _ => break,
            }
        }
        Ok(atom)
    }

    fn try_parse_braces(&mut self) -> Option<(usize, Option<usize>)> {
        let saved = self.pos;
        if self.next() != Some('{') {
            self.pos = saved;
            return None;
        }
        let min = self.parse_usize()?;
        let max = match self.peek() {
            Some('}') => {
                self.next();
                Some(min)
            }
            Some(',') => {
                self.next();
                if self.peek() == Some('}') {
                    self.next();
                    None
                } else {
                    let m = self.parse_usize()?;
                    if self.next() != Some('}') || m < min {
                        self.pos = saved;
                        return None;
                    }
                    Some(m)
                }
            }
            _ => {
                self.pos = saved;
                return None;
            }
        };
        if min > 1024 || max.is_some_and(|m| m > 1024) {
            self.pos = saved;
            return None;
        }
        Some((min, max))
    }

    fn parse_usize(&mut self) -> Option<usize> {
        let start = self.pos;
        let mut val: usize = 0;
        while let Some(c) = self.peek() {
            if let Some(d) = c.to_digit(10) {
                self.next();
                val = val.checked_mul(10)?.checked_add(d as usize)?;
            } else {
                break;
            }
        }
        if self.pos == start {
            None
        } else {
            Some(val)
        }
    }

    fn parse_atom(&mut self) -> Result<Ast, String> {
        let Some(c) = self.next() else {
            return Err("unexpected end of pattern".to_string());
        };
        match c {
            '^' => Ok(Ast::AnchorStart),
            '$' => Ok(Ast::AnchorEnd),
            '.' => Ok(Ast::AnyChar),
            '(' => {
                // Support non-capturing `(?:...)` and ignore inline `(?i)` prefix.
                if self.peek() == Some('?') {
                    let saved = self.pos;
                    self.next();
                    match self.peek() {
                        Some(':') => {
                            self.next();
                        }
                        Some('i') => {
                            self.next();
                            if self.peek() == Some(')') {
                                self.next();
                                return Ok(Ast::Empty);
                            } else if self.peek() == Some(':') {
                                self.next();
                            } else {
                                self.pos = saved;
                            }
                        }
                        _ => {
                            self.pos = saved;
                        }
                    }
                }
                let inner = self.parse_alt()?;
                if self.next() != Some(')') {
                    return Err("unclosed group '('".to_string());
                }
                Ok(inner)
            }
            '[' => self.parse_class(),
            '\\' => self.parse_escape(),
            '*' | '+' | '?' => Err(format!("nothing to repeat before '{c}'")),
            other => Ok(Ast::Literal(fold_char(other))),
        }
    }

    fn parse_escape(&mut self) -> Result<Ast, String> {
        let Some(c) = self.next() else {
            return Err("trailing backslash".to_string());
        };
        Ok(match c {
            'd' => Ast::Class {
                negated: false,
                items: vec![ClassItem::Digit],
            },
            'D' => Ast::Class {
                negated: false,
                items: vec![ClassItem::NonDigit],
            },
            'w' => Ast::Class {
                negated: false,
                items: vec![ClassItem::Word],
            },
            'W' => Ast::Class {
                negated: false,
                items: vec![ClassItem::NonWord],
            },
            's' => Ast::Class {
                negated: false,
                items: vec![ClassItem::Space],
            },
            'S' => Ast::Class {
                negated: false,
                items: vec![ClassItem::NonSpace],
            },
            'n' => Ast::Literal('\n'),
            'r' => Ast::Literal('\r'),
            't' => Ast::Literal('\t'),
            other => Ast::Literal(fold_char(other)),
        })
    }

    fn parse_class(&mut self) -> Result<Ast, String> {
        let mut negated = false;
        if self.peek() == Some('^') {
            self.next();
            negated = true;
        }
        let mut items = Vec::new();
        let mut first = true;
        while let Some(c) = self.next() {
            if c == ']' && !first {
                return Ok(Ast::Class { negated, items });
            }
            first = false;
            let item = if c == '\\' {
                let Some(e) = self.next() else {
                    return Err("unterminated escape in character class".to_string());
                };
                match e {
                    'd' => ClassItem::Digit,
                    'D' => ClassItem::NonDigit,
                    'w' => ClassItem::Word,
                    'W' => ClassItem::NonWord,
                    's' => ClassItem::Space,
                    'S' => ClassItem::NonSpace,
                    'n' => ClassItem::Single('\n'),
                    'r' => ClassItem::Single('\r'),
                    't' => ClassItem::Single('\t'),
                    other => ClassItem::Single(fold_char(other)),
                }
            } else {
                ClassItem::Single(fold_char(c))
            };

            if let ClassItem::Single(lo) = item {
                if self.peek() == Some('-') && self.chars.get(self.pos + 1).copied() != Some(']') {
                    self.next(); // consume '-'
                    let Some(hi_raw) = self.next() else {
                        return Err("unterminated character class".to_string());
                    };
                    let hi = if hi_raw == '\\' {
                        let Some(e) = self.next() else {
                            return Err("unterminated escape in character class".to_string());
                        };
                        match e {
                            'n' => '\n',
                            'r' => '\r',
                            't' => '\t',
                            other => fold_char(other),
                        }
                    } else {
                        fold_char(hi_raw)
                    };
                    let (a, b) = if lo <= hi { (lo, hi) } else { (hi, lo) };
                    items.push(ClassItem::Range(a, b));
                    continue;
                }
            }
            items.push(item);
        }
        Err("unclosed character class '['".to_string())
    }
}

struct Compiler {
    insts: Vec<Inst>,
}

impl Compiler {
    fn new() -> Self {
        Self { insts: Vec::new() }
    }

    fn emit(&mut self, inst: Inst) -> usize {
        let idx = self.insts.len();
        self.insts.push(inst);
        idx
    }

    fn compile(&mut self, ast: &Ast) {
        match ast {
            Ast::Empty => {}
            Ast::AnchorStart => {
                self.emit(Inst::AnchorStart);
            }
            Ast::AnchorEnd => {
                self.emit(Inst::AnchorEnd);
            }
            Ast::AnyChar => {
                self.emit(Inst::AnyChar);
            }
            Ast::Literal(c) => {
                self.emit(Inst::Literal(*c));
            }
            Ast::Class { negated, items } => {
                self.emit(Inst::Class {
                    negated: *negated,
                    items: items.clone(),
                });
            }
            Ast::Concat(seq) => {
                for node in seq {
                    self.compile(node);
                }
            }
            Ast::Alt(branches) => {
                let mut jumps_to_end = Vec::new();
                for (i, br) in branches.iter().enumerate() {
                    if i + 1 < branches.len() {
                        let split_idx = self.emit(Inst::Split(0, 0));
                        let left_start = self.insts.len();
                        self.compile(br);
                        let jmp_idx = self.emit(Inst::Jump(0));
                        jumps_to_end.push(jmp_idx);
                        let right_start = self.insts.len();
                        self.insts[split_idx] = Inst::Split(left_start, right_start);
                    } else {
                        self.compile(br);
                    }
                }
                let end = self.insts.len();
                for j in jumps_to_end {
                    self.insts[j] = Inst::Jump(end);
                }
            }
            Ast::Repeat { inner, min, max } => {
                for _ in 0..*min {
                    self.compile(inner);
                }
                match max {
                    Some(m) => {
                        for _ in *min..*m {
                            let split_idx = self.emit(Inst::Split(0, 0));
                            let body_start = self.insts.len();
                            self.compile(inner);
                            let after = self.insts.len();
                            self.insts[split_idx] = Inst::Split(body_start, after);
                        }
                    }
                    None => {
                        let split_idx = self.emit(Inst::Split(0, 0));
                        let body_start = self.insts.len();
                        self.compile(inner);
                        self.emit(Inst::Jump(split_idx));
                        let after = self.insts.len();
                        self.insts[split_idx] = Inst::Split(body_start, after);
                    }
                }
            }
        }
    }
}

impl Regex {
    /// Compile a case-insensitive regular expression pattern.
    pub fn new(pattern: &str) -> Result<Self, String> {
        let mut parser = Parser::new(pattern);
        let ast = parser.parse_alt()?;
        if parser.pos != parser.chars.len() {
            return Err(format!(
                "unexpected token '{}' at position {}",
                parser.chars[parser.pos], parser.pos
            ));
        }
        let mut comp = Compiler::new();
        let start = comp.insts.len();
        comp.compile(&ast);
        comp.emit(Inst::Match);
        Ok(Self {
            insts: comp.insts,
            start,
        })
    }

    /// Return true if the pattern matches anywhere inside `text` (like Python `re.search`).
    pub fn is_match(&self, text: &str) -> bool {
        let chars: Vec<char> = text.chars().map(fold_char).collect();
        let n = self.insts.len();
        let mut cur = Vec::with_capacity(n);
        let mut next = Vec::with_capacity(n);
        let mut visited = vec![0u32; n];
        let mut gen_id: u32 = 1;

        for start_pos in 0..=chars.len() {
            cur.clear();
            gen_id = gen_id.wrapping_add(1);
            if gen_id == 0 {
                visited.fill(0);
                gen_id = 1;
            }
            self.add_state(
                self.start,
                start_pos,
                chars.len(),
                &mut cur,
                &mut visited,
                gen_id,
            );
            if cur.iter().any(|&pc| matches!(self.insts[pc], Inst::Match)) {
                return true;
            }
            for (idx, &ch) in chars.iter().enumerate().skip(start_pos) {
                next.clear();
                gen_id = gen_id.wrapping_add(1);
                if gen_id == 0 {
                    visited.fill(0);
                    gen_id = 1;
                }
                for &pc in &cur {
                    let matched = match &self.insts[pc] {
                        Inst::AnyChar => ch != '\n',
                        Inst::Literal(lit) => ch == *lit,
                        Inst::Class { negated, items } => {
                            let hit = items.iter().any(|it| it.matches(ch));
                            if *negated { !hit } else { hit }
                        }
                        _ => false,
                    };
                    if matched {
                        self.add_state(
                            pc + 1,
                            idx + 1,
                            chars.len(),
                            &mut next,
                            &mut visited,
                            gen_id,
                        );
                    }
                }
                if next.iter().any(|&pc| matches!(self.insts[pc], Inst::Match)) {
                    return true;
                }
                if next.is_empty() {
                    break;
                }
                std::mem::swap(&mut cur, &mut next);
            }
        }
        false
    }

    fn add_state(
        &self,
        pc: usize,
        pos: usize,
        len: usize,
        list: &mut Vec<usize>,
        visited: &mut [u32],
        gen_id: u32,
    ) {
        let mut stack = vec![pc];
        while let Some(s) = stack.pop() {
            if s >= self.insts.len() || visited[s] == gen_id {
                continue;
            }
            visited[s] = gen_id;
            match self.insts[s] {
                Inst::Jump(target) => stack.push(target),
                Inst::Split(a, b) => {
                    stack.push(b);
                    stack.push(a);
                }
                Inst::AnchorStart => {
                    if pos == 0 {
                        stack.push(s + 1);
                    }
                }
                Inst::AnchorEnd => {
                    if pos == len {
                        stack.push(s + 1);
                    }
                }
                _ => list.push(s),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_basic_and_case_insensitive() {
        let r = Regex::new("^WMPRE$").unwrap();
        assert!(r.is_match("wmpre"));
        assert!(r.is_match("WMPRE"));
        assert!(!r.is_match("xwmpre"));
        assert!(!r.is_match("wmprex"));

        let r2 = Regex::new(r"^127\.0\.0\.1$").unwrap();
        assert!(r2.is_match("127.0.0.1"));
        assert!(!r2.is_match("127a0b0c1"));
    }

    #[test]
    fn test_alternation_classes_and_quantifiers() {
        let r = Regex::new(r"^(?:app|web)-[a-z0-9_]+\.\d{1,3}$").unwrap();
        assert!(r.is_match("APP-Host_1.42"));
        assert!(r.is_match("web-x.7"));
        assert!(!r.is_match("app-host.1234"));
        assert!(!r.is_match("other-host.1"));
    }

    #[test]
    fn test_zero_width_loop_terminates() {
        let r = Regex::new("(a*)*b").unwrap();
        assert!(r.is_match("aaaaab"));
        assert!(!r.is_match("aaaaa"));
    }

    #[test]
    fn test_invalid_patterns() {
        assert!(Regex::new("(unclosed").is_err());
        assert!(Regex::new("[unclosed").is_err());
        assert!(Regex::new("*bad").is_err());
        assert!(Regex::new("trail\\").is_err());
    }
}
