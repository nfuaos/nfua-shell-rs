//! Compact pure-Rust regular expression engine with full lookahead/lookbehind
//! support, covering all rules in `brand-banned.txt`, `brand-personal.txt`,
//! `licences`, and `nfua-shell` scanners.

#[derive(Debug, Clone)]
enum LiteralHint {
    None,
    /// Every match must contain this ASCII substring (lowercased if ignore_case).
    Required(String, bool),
    /// Every match must contain at least one of these ASCII substrings.
    AnyOf(Vec<String>, bool),
}

impl LiteralHint {
    fn maybe_matches(&self, text: &str) -> bool {
        match self {
            LiteralHint::None => true,
            LiteralHint::Required(needle, icase) => contains_str(text, needle, *icase),
            LiteralHint::AnyOf(needles, icase) => {
                needles.iter().any(|n| contains_str(text, n, *icase))
            }
        }
    }
}

fn contains_str(haystack: &str, needle: &str, icase: bool) -> bool {
    if needle.is_empty() {
        return true;
    }
    if !icase {
        return haystack.contains(needle);
    }
    let hb = haystack.as_bytes();
    let nb = needle.as_bytes();
    if nb.len() > hb.len() {
        return false;
    }
    let first = nb[0];
    let last_start = hb.len() - nb.len();
    let mut i = 0;
    while i <= last_start {
        if hb[i].to_ascii_lowercase() == first {
            let mut ok = true;
            for j in 1..nb.len() {
                if hb[i + j].to_ascii_lowercase() != nb[j] {
                    ok = false;
                    break;
                }
            }
            if ok {
                return true;
            }
        }
        i += 1;
    }
    false
}

fn extract_hint(node: &Node, flags: Flags) -> LiteralHint {
    match node {
        Node::Literal(c) if c.is_ascii() => {
            let s = if flags.ignore_case {
                c.to_ascii_lowercase().to_string()
            } else {
                c.to_string()
            };
            LiteralHint::Required(s, flags.ignore_case)
        }
        Node::Group { inner, flags: f } => extract_hint(inner, f.unwrap_or(flags)),
        Node::Repeat { inner, min, .. } if *min >= 1 => extract_hint(inner, flags),
        Node::Seq(nodes) => {
            // Find longest contiguous ASCII literal run first.
            let mut best = String::new();
            let mut cur = String::new();
            for n in nodes {
                if let Node::Literal(c) = n {
                    if c.is_ascii() {
                        cur.push(if flags.ignore_case {
                            c.to_ascii_lowercase()
                        } else {
                            *c
                        });
                        if cur.len() > best.len() {
                            best = cur.clone();
                        }
                        continue;
                    }
                }
                cur.clear();
            }
            if !best.is_empty() {
                return LiteralHint::Required(best, flags.ignore_case);
            }
            // Otherwise check if any child has a Required or AnyOf hint.
            for n in nodes {
                let h = extract_hint(n, flags);
                if !matches!(h, LiteralHint::None) {
                    return h;
                }
            }
            LiteralHint::None
        }
        Node::Alt(branches) => {
            let mut needles = Vec::new();
            for b in branches {
                match extract_hint(b, flags) {
                    LiteralHint::Required(s, ic) if ic == flags.ignore_case && !s.is_empty() => {
                        needles.push(s);
                    }
                    LiteralHint::AnyOf(vs, ic) if ic == flags.ignore_case && !vs.is_empty() => {
                        needles.extend(vs);
                    }
                    _ => return LiteralHint::None,
                }
            }
            if needles.is_empty() {
                LiteralHint::None
            } else {
                LiteralHint::AnyOf(needles, flags.ignore_case)
            }
        }
        _ => LiteralHint::None,
    }
}

#[derive(Debug, Clone)]
pub struct Regex {
    node: Node,
    flags: Flags,
    hint: LiteralHint,
}

#[derive(Debug, Clone, Copy, Default)]
struct Flags {
    ignore_case: bool,
    multiline: bool,
    dot_all: bool,
}

#[derive(Debug, Clone)]
enum CharItem {
    Literal(char),
    Range(char, char),
    Digit(bool),
    Word(bool),
    Space(bool),
}

#[derive(Debug, Clone)]
struct CharClass {
    negated: bool,
    items: Vec<CharItem>,
}

impl CharClass {
    fn matches(&self, c: char, ignore_case: bool) -> bool {
        let hit = self.items.iter().any(|it| match it {
            CharItem::Literal(x) => char_eq(c, *x, ignore_case),
            CharItem::Range(a, b) => {
                if ignore_case {
                    let lc = c.to_ascii_lowercase();
                    let la = a.to_ascii_lowercase();
                    let lb = b.to_ascii_lowercase();
                    (lc >= la && lc <= lb) || (c >= *a && c <= *b)
                } else {
                    c >= *a && c <= *b
                }
            }
            CharItem::Digit(pos) => c.is_ascii_digit() == *pos,
            CharItem::Word(pos) => is_word_char(c) == *pos,
            CharItem::Space(pos) => c.is_whitespace() == *pos,
        });
        if self.negated {
            !hit
        } else {
            hit
        }
    }
}

#[derive(Debug, Clone)]
enum Node {
    Empty,
    Literal(char),
    Any,
    Class(CharClass),
    AnchorStart,
    AnchorEnd,
    WordBoundary(bool),
    Seq(Vec<Node>),
    Alt(Vec<Node>),
    Repeat {
        inner: Box<Node>,
        min: usize,
        max: Option<usize>,
        lazy: bool,
    },
    Group {
        inner: Box<Node>,
        flags: Option<Flags>,
    },
    Lookahead {
        inner: Box<Node>,
        positive: bool,
    },
    Lookbehind {
        inner: Box<Node>,
        positive: bool,
    },
}

fn char_eq(a: char, b: char, ignore_case: bool) -> bool {
    if a == b {
        true
    } else if ignore_case {
        a.to_ascii_lowercase() == b.to_ascii_lowercase()
    } else {
        false
    }
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        if matches!(
            c,
            '\\' | '.' | '+' | '*' | '?' | '(' | ')' | '|' | '[' | ']' | '{' | '}' | '^' | '$'
        ) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

struct Compiler {
    chars: Vec<char>,
    pos: usize,
    flags: Flags,
}

impl Compiler {
    fn new(pat: &str, flags: Flags) -> Self {
        Self {
            chars: pat.chars().collect(),
            pos: 0,
            flags,
        }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn advance(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += 1;
        Some(c)
    }

    fn parse_alt(&mut self) -> Result<Node, String> {
        let mut branches = vec![self.parse_seq()?];
        while self.peek() == Some('|') {
            self.advance();
            branches.push(self.parse_seq()?);
        }
        if branches.len() == 1 {
            Ok(branches.pop().unwrap())
        } else {
            Ok(Node::Alt(branches))
        }
    }

    fn parse_seq(&mut self) -> Result<Node, String> {
        let mut items = Vec::new();
        while let Some(c) = self.peek() {
            if c == ')' || c == '|' {
                break;
            }
            let atom = self.parse_atom()?;
            let node = self.parse_quantifier(atom)?;
            if !matches!(node, Node::Empty) {
                items.push(node);
            }
        }
        if items.is_empty() {
            Ok(Node::Empty)
        } else if items.len() == 1 {
            Ok(items.pop().unwrap())
        } else {
            Ok(Node::Seq(items))
        }
    }

    fn parse_quantifier(&mut self, inner: Node) -> Result<Node, String> {
        let (min, max) = match self.peek() {
            Some('*') => {
                self.advance();
                (0, None)
            }
            Some('+') => {
                self.advance();
                (1, None)
            }
            Some('?') => {
                self.advance();
                (0, Some(1))
            }
            Some('{') => {
                let save = self.pos;
                self.advance();
                if let Some((lo, hi)) = self.try_parse_braces() {
                    (lo, hi)
                } else {
                    self.pos = save;
                    return Ok(inner);
                }
            }
            _ => return Ok(inner),
        };
        let lazy = if self.peek() == Some('?') {
            self.advance();
            true
        } else {
            false
        };
        Ok(Node::Repeat {
            inner: Box::new(inner),
            min,
            max,
            lazy,
        })
    }

    fn try_parse_braces(&mut self) -> Option<(usize, Option<usize>)> {
        let lo = self.parse_digits()?;
        match self.peek() {
            Some('}') => {
                self.advance();
                Some((lo, Some(lo)))
            }
            Some(',') => {
                self.advance();
                if self.peek() == Some('}') {
                    self.advance();
                    Some((lo, None))
                } else {
                    let hi = self.parse_digits()?;
                    if self.advance() == Some('}') && hi >= lo {
                        Some((lo, Some(hi)))
                    } else {
                        None
                    }
                }
            }
            _ => None,
        }
    }

    fn parse_digits(&mut self) -> Option<usize> {
        let start = self.pos;
        let mut val: usize = 0;
        while let Some(c) = self.peek() {
            if let Some(d) = c.to_digit(10) {
                val = val.checked_mul(10)?.checked_add(d as usize)?;
                self.advance();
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

    fn parse_atom(&mut self) -> Result<Node, String> {
        let c = self.advance().ok_or("unexpected end of pattern")?;
        match c {
            '.' => Ok(Node::Any),
            '^' => Ok(Node::AnchorStart),
            '$' => Ok(Node::AnchorEnd),
            '[' => self.parse_class(),
            '\\' => self.parse_escape(),
            '(' => self.parse_group(),
            '*' | '+' | '?' => Err(format!("nothing to repeat before '{}'", c)),
            other => Ok(Node::Literal(other)),
        }
    }

    fn parse_escape(&mut self) -> Result<Node, String> {
        let c = self.advance().ok_or("trailing backslash")?;
        match c {
            'd' => Ok(Node::Class(CharClass {
                negated: false,
                items: vec![CharItem::Digit(true)],
            })),
            'D' => Ok(Node::Class(CharClass {
                negated: false,
                items: vec![CharItem::Digit(false)],
            })),
            'w' => Ok(Node::Class(CharClass {
                negated: false,
                items: vec![CharItem::Word(true)],
            })),
            'W' => Ok(Node::Class(CharClass {
                negated: false,
                items: vec![CharItem::Word(false)],
            })),
            's' => Ok(Node::Class(CharClass {
                negated: false,
                items: vec![CharItem::Space(true)],
            })),
            'S' => Ok(Node::Class(CharClass {
                negated: false,
                items: vec![CharItem::Space(false)],
            })),
            'b' => Ok(Node::WordBoundary(true)),
            'B' => Ok(Node::WordBoundary(false)),
            'n' => Ok(Node::Literal('\n')),
            'r' => Ok(Node::Literal('\r')),
            't' => Ok(Node::Literal('\t')),
            'A' => Ok(Node::AnchorStart),
            'Z' | 'z' => Ok(Node::AnchorEnd),
            other => Ok(Node::Literal(other)),
        }
    }

    fn parse_class(&mut self) -> Result<Node, String> {
        let negated = if self.peek() == Some('^') {
            self.advance();
            true
        } else {
            false
        };
        let mut items = Vec::new();
        let mut first = true;
        while let Some(c) = self.advance() {
            if c == ']' && !first {
                return Ok(Node::Class(CharClass { negated, items }));
            }
            first = false;
            let item = if c == '\\' {
                self.parse_class_escape()?
            } else {
                CharItem::Literal(c)
            };
            if self.peek() == Some('-') && self.chars.get(self.pos + 1) != Some(&']') {
                if let CharItem::Literal(start_c) = item {
                    self.advance(); // '-'
                    let end_raw = self.advance().ok_or("unterminated character class")?;
                    let end_c = if end_raw == '\\' {
                        match self.parse_class_escape()? {
                            CharItem::Literal(ch) => ch,
                            _ => return Err("invalid range end in character class".into()),
                        }
                    } else {
                        end_raw
                    };
                    if end_c < start_c {
                        return Err("bad character range".into());
                    }
                    items.push(CharItem::Range(start_c, end_c));
                    continue;
                }
            }
            items.push(item);
        }
        Err("unterminated character class".into())
    }

    fn parse_class_escape(&mut self) -> Result<CharItem, String> {
        let c = self.advance().ok_or("unterminated escape in class")?;
        Ok(match c {
            'd' => CharItem::Digit(true),
            'D' => CharItem::Digit(false),
            'w' => CharItem::Word(true),
            'W' => CharItem::Word(false),
            's' => CharItem::Space(true),
            'S' => CharItem::Space(false),
            'n' => CharItem::Literal('\n'),
            'r' => CharItem::Literal('\r'),
            't' => CharItem::Literal('\t'),
            other => CharItem::Literal(other),
        })
    }

    fn parse_group(&mut self) -> Result<Node, String> {
        if self.peek() == Some('?') {
            self.advance();
            match self.peek() {
                Some(':') => {
                    self.advance();
                    let inner = self.parse_alt()?;
                    if self.advance() != Some(')') {
                        return Err("unclosed group".into());
                    }
                    return Ok(Node::Group {
                        inner: Box::new(inner),
                        flags: None,
                    });
                }
                Some('=') => {
                    self.advance();
                    let inner = self.parse_alt()?;
                    if self.advance() != Some(')') {
                        return Err("unclosed lookahead".into());
                    }
                    return Ok(Node::Lookahead {
                        inner: Box::new(inner),
                        positive: true,
                    });
                }
                Some('!') => {
                    self.advance();
                    let inner = self.parse_alt()?;
                    if self.advance() != Some(')') {
                        return Err("unclosed negative lookahead".into());
                    }
                    return Ok(Node::Lookahead {
                        inner: Box::new(inner),
                        positive: false,
                    });
                }
                Some('<') => {
                    self.advance();
                    let positive = match self.advance() {
                        Some('=') => true,
                        Some('!') => false,
                        _ => return Err("unsupported (?<...) syntax".into()),
                    };
                    let inner = self.parse_alt()?;
                    if self.advance() != Some(')') {
                        return Err("unclosed lookbehind".into());
                    }
                    return Ok(Node::Lookbehind {
                        inner: Box::new(inner),
                        positive,
                    });
                }
                Some('i' | 'm' | 's' | '-') => {
                    let mut f = self.flags;
                    let mut neg = false;
                    while let Some(ch) = self.peek() {
                        match ch {
                            'i' => {
                                f.ignore_case = !neg;
                                self.advance();
                            }
                            'm' => {
                                f.multiline = !neg;
                                self.advance();
                            }
                            's' => {
                                f.dot_all = !neg;
                                self.advance();
                            }
                            '-' => {
                                neg = true;
                                self.advance();
                            }
                            ':' => {
                                self.advance();
                                let inner = self.parse_alt()?;
                                if self.advance() != Some(')') {
                                    return Err("unclosed flag group".into());
                                }
                                return Ok(Node::Group {
                                    inner: Box::new(inner),
                                    flags: Some(f),
                                });
                            }
                            ')' => {
                                self.advance();
                                self.flags = f;
                                return Ok(Node::Empty);
                            }
                            _ => return Err(format!("unknown regex flag '{}'", ch)),
                        }
                    }
                    return Err("unclosed inline flag".into());
                }
                _ => return Err("unsupported (?...) syntax".into()),
            }
        }
        let inner = self.parse_alt()?;
        if self.advance() != Some(')') {
            return Err("unclosed group".into());
        }
        Ok(Node::Group {
            inner: Box::new(inner),
            flags: None,
        })
    }
}

impl Regex {
    pub fn new(pat: &str) -> Result<Self, String> {
        Self::with_flags(pat, false, false)
    }

    pub fn new_icase(pat: &str) -> Result<Self, String> {
        Self::with_flags(pat, true, false)
    }

    pub fn with_flags(pat: &str, ignore_case: bool, multiline: bool) -> Result<Self, String> {
        let mut c = Compiler::new(
            pat,
            Flags {
                ignore_case,
                multiline,
                dot_all: false,
            },
        );
        let node = c.parse_alt()?;
        if c.pos != c.chars.len() {
            return Err("unexpected ')' in regex".into());
        }
        let hint = extract_hint(&node, c.flags);
        Ok(Self {
            node,
            flags: c.flags,
            hint,
        })
    }

    pub fn maybe_matches(&self, text: &str) -> bool {
        self.hint.maybe_matches(text)
    }

    pub fn is_match(&self, text: &str) -> bool {
        self.find(text).is_some()
    }

    pub fn find(&self, text: &str) -> Option<(usize, usize)> {
        if !self.hint.maybe_matches(text) {
            return None;
        }
        let chars: Vec<(usize, char)> = text.char_indices().collect();
        let len = chars.len();
        for start in 0..=len {
            if let Some(end) = match_node(&self.node, &chars, start, self.flags) {
                let b_start = if start < len { chars[start].0 } else { text.len() };
                let b_end = if end < len { chars[end].0 } else { text.len() };
                return Some((b_start, b_end));
            }
        }
        None
    }

    pub fn find_all(&self, text: &str) -> Vec<(usize, usize)> {
        if !self.hint.maybe_matches(text) {
            return Vec::new();
        }
        let chars: Vec<(usize, char)> = text.char_indices().collect();
        let len = chars.len();
        let mut out = Vec::new();
        let mut pos = 0;
        while pos <= len {
            if let Some(end) = match_node(&self.node, &chars, pos, self.flags) {
                let b_start = if pos < len { chars[pos].0 } else { text.len() };
                let b_end = if end < len { chars[end].0 } else { text.len() };
                out.push((b_start, b_end));
                pos = if end > pos { end } else { pos + 1 };
            } else {
                pos += 1;
            }
        }
        out
    }

    pub fn blank_matches(&self, text: &str) -> String {
        if !self.hint.maybe_matches(text) {
            return text.to_string();
        }
        let matches = self.find_all(text);
        if matches.is_empty() {
            return text.to_string();
        }
        let mut out = String::with_capacity(text.len());
        let mut last = 0;
        for (s, e) in matches {
            if s >= last {
                out.push_str(&text[last..s]);
                let char_count = text[s..e].chars().count();
                for _ in 0..char_count {
                    out.push(' ');
                }
                last = e;
            }
        }
        out.push_str(&text[last..]);
        out
    }
}

fn match_node(
    node: &Node,
    chars: &[(usize, char)],
    pos: usize,
    flags: Flags,
) -> Option<usize> {
    let mut ends = Vec::new();
    collect_matches(node, chars, pos, flags, &mut ends, 0);
    ends.into_iter().next()
}

fn collect_matches(
    node: &Node,
    chars: &[(usize, char)],
    pos: usize,
    flags: Flags,
    out: &mut Vec<usize>,
    depth: usize,
) {
    if depth > 256 || out.len() > 64 {
        return;
    }
    match node {
        Node::Empty => out.push(pos),
        Node::Literal(ch) => {
            if let Some(&(_, c)) = chars.get(pos) {
                if char_eq(c, *ch, flags.ignore_case) {
                    out.push(pos + 1);
                }
            }
        }
        Node::Any => {
            if let Some(&(_, c)) = chars.get(pos) {
                if flags.dot_all || c != '\n' {
                    out.push(pos + 1);
                }
            }
        }
        Node::Class(cls) => {
            if let Some(&(_, c)) = chars.get(pos) {
                if cls.matches(c, flags.ignore_case) {
                    out.push(pos + 1);
                }
            }
        }
        Node::AnchorStart => {
            if pos == 0 || (flags.multiline && pos > 0 && chars[pos - 1].1 == '\n') {
                out.push(pos);
            }
        }
        Node::AnchorEnd => {
            if pos == chars.len() || (flags.multiline && pos < chars.len() && chars[pos].1 == '\n')
            {
                out.push(pos);
            }
        }
        Node::WordBoundary(positive) => {
            let left = pos > 0 && is_word_char(chars[pos - 1].1);
            let right = pos < chars.len() && is_word_char(chars[pos].1);
            if (left != right) == *positive {
                out.push(pos);
            }
        }
        Node::Seq(nodes) => {
            match_seq(nodes, chars, pos, flags, out, depth + 1);
        }
        Node::Alt(branches) => {
            for b in branches {
                collect_matches(b, chars, pos, flags, out, depth + 1);
                if out.len() > 64 {
                    break;
                }
            }
        }
        Node::Group { inner, flags: f } => {
            collect_matches(inner, chars, pos, f.unwrap_or(flags), out, depth + 1);
        }
        Node::Lookahead { inner, positive } => {
            let mut sub = Vec::new();
            collect_matches(inner, chars, pos, flags, &mut sub, depth + 1);
            if !sub.is_empty() == *positive {
                out.push(pos);
            }
        }
        Node::Lookbehind { inner, positive } => {
            let mut matched = false;
            // Try ending exactly at `pos`, scanning backward up to 64 chars.
            let lo = pos.saturating_sub(64);
            for start in (lo..=pos).rev() {
                let mut sub = Vec::new();
                collect_matches(inner, chars, start, flags, &mut sub, depth + 1);
                if sub.contains(&pos) {
                    matched = true;
                    break;
                }
            }
            if matched == *positive {
                out.push(pos);
            }
        }
        Node::Repeat {
            inner,
            min,
            max,
            lazy,
        } => {
            match_repeat(inner, *min, *max, *lazy, chars, pos, flags, out, depth + 1);
        }
    }
}

fn match_seq(
    nodes: &[Node],
    chars: &[(usize, char)],
    pos: usize,
    flags: Flags,
    out: &mut Vec<usize>,
    depth: usize,
) {
    if nodes.is_empty() {
        out.push(pos);
        return;
    }
    let mut step = Vec::new();
    collect_matches(&nodes[0], chars, pos, flags, &mut step, depth + 1);
    for p in step {
        match_seq(&nodes[1..], chars, p, flags, out, depth + 1);
        if out.len() > 64 {
            break;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn match_repeat(
    inner: &Node,
    min: usize,
    max: Option<usize>,
    lazy: bool,
    chars: &[(usize, char)],
    pos: usize,
    flags: Flags,
    out: &mut Vec<usize>,
    depth: usize,
) {
    // Collect reachable positions after 0, 1, 2, ... iterations.
    let limit = max.unwrap_or(chars.len().saturating_sub(pos) + 1);
    let mut states: Vec<Vec<usize>> = vec![vec![pos]];
    for _ in 0..limit {
        let mut next = Vec::new();
        for &p in states.last().unwrap() {
            let mut step = Vec::new();
            collect_matches(inner, chars, p, flags, &mut step, depth + 1);
            for np in step {
                if np > p && !next.contains(&np) {
                    next.push(np);
                }
            }
        }
        if next.is_empty() {
            break;
        }
        states.push(next);
    }

    if lazy {
        for level in states.iter().skip(min) {
            for &p in level {
                if !out.contains(&p) {
                    out.push(p);
                }
            }
        }
    } else {
        for level in states.iter().skip(min).rev() {
            for &p in level {
                if !out.contains(&p) {
                    out.push(p);
                }
            }
        }
    }
}
