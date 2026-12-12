//! Safe bounded arithmetic, base conversion, unit conversion, and offline/cached
//! currency converter mirroring `nfua-search/calc_ast.py`.
//!
//! Zero `eval`, strict node/depth/exponent/magnitude limits so adversarial inputs
//! such as `9**9**9` cannot DoS the search daemon.

use crate::config::{env_override, SearchPaths};
use nfua_common_rs::paths;
use serde_json::Value;
use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::UNIX_EPOCH;

const MAX_EXPR_LEN: usize = 160;
const MAX_NODES: usize = 80;
const MAX_DEPTH: usize = 24;
const MAX_EXP: f64 = 1000.0;
const MAX_LOG10: f64 = 300.0;
const MAX_MAGNITUDE: f64 = 1e300;
const MAX_BASE_INT: i128 = 1i128 << 64;

#[derive(Debug, Clone)]
pub struct CalcResult {
    pub value: String,
    pub num_value: String,
    pub unit: String,
    pub name: String,
    pub sub: String,
    pub expr: Option<String>,
    pub confident: bool,
}

#[derive(Debug, Clone, Copy)]
enum Num {
    Int(i128),
    Float(f64),
}

impl Num {
    fn as_f64(self) -> f64 {
        match self {
            Num::Int(i) => i as f64,
            Num::Float(f) => f,
        }
    }

    fn as_exact_i128(self) -> Option<i128> {
        match self {
            Num::Int(i) => Some(i),
            Num::Float(f) => {
                if f.is_finite() && f.fract() == 0.0 && f.abs() < 1e15 {
                    Some(f as i128)
                } else {
                    None
                }
            }
        }
    }
}

fn check_num(n: Num) -> Option<Num> {
    let f = n.as_f64();
    if !f.is_finite() || f.abs() > MAX_MAGNITUDE {
        return None;
    }
    Some(n)
}

fn safe_mul(a: Num, b: Num) -> Option<Num> {
    let af = a.as_f64();
    let bf = b.as_f64();
    if !af.is_finite() || !bf.is_finite() {
        return None;
    }
    if af != 0.0 && bf != 0.0 && (af.abs().log10() + bf.abs().log10()) > MAX_LOG10 {
        return None;
    }
    if let (Num::Int(ai), Num::Int(bi)) = (a, b) {
        if let Some(prod) = ai.checked_mul(bi) {
            return check_num(Num::Int(prod));
        }
    }
    check_num(Num::Float(af * bf))
}

fn safe_pow(base: Num, exp: Num) -> Option<Num> {
    let bf = base.as_f64();
    let ef = exp.as_f64();
    if !bf.is_finite() || !ef.is_finite() || ef.abs() > MAX_EXP {
        return None;
    }
    if bf == 0.0 {
        if ef < 0.0 {
            return None;
        }
        return if ef == 0.0 {
            match (base, exp) {
                (Num::Int(_), Num::Int(_)) => Some(Num::Int(1)),
                _ => Some(Num::Float(1.0)),
            }
        } else {
            Some(Num::Int(0))
        };
    }
    let ab = bf.abs();
    if ab > 1.0 && ef.abs() * ab.log10() > MAX_LOG10 {
        return None;
    }
    if let (Num::Int(bi), Num::Int(ei)) = (base, exp) {
        if (0..=1000).contains(&ei) {
            if let Ok(e_u32) = u32::try_from(ei) {
                if let Some(p) = bi.checked_pow(e_u32) {
                    return check_num(Num::Int(p));
                }
            }
        }
    }
    if bf < 0.0 && ef.fract() != 0.0 {
        return None;
    }
    check_num(Num::Float(bf.powf(ef)))
}

#[derive(Debug, Clone)]
enum Tok {
    Num(Num),
    Ident(String),
    Plus,
    Minus,
    Star,
    Slash,
    FloorDiv,
    Percent,
    Pow,
    LParen,
    RParen,
    Comma,
}

fn tokenize(s: &str) -> Option<Vec<Tok>> {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    let mut out = Vec::new();
    while i < bytes.len() {
        let ch = s[i..].chars().next()?;
        if ch.is_whitespace() {
            i += ch.len_utf8();
            continue;
        }
        if ch == '(' {
            out.push(Tok::LParen);
            i += 1;
        } else if ch == ')' {
            out.push(Tok::RParen);
            i += 1;
        } else if ch == ',' {
            out.push(Tok::Comma);
            i += 1;
        } else if ch == '+' {
            out.push(Tok::Plus);
            i += 1;
        } else if ch == '-' {
            out.push(Tok::Minus);
            i += 1;
        } else if ch == '%' {
            out.push(Tok::Percent);
            i += 1;
        } else if ch == '^' {
            out.push(Tok::Pow);
            i += 1;
        } else if ch == '*' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                out.push(Tok::Pow);
                i += 2;
            } else {
                out.push(Tok::Star);
                i += 1;
            }
        } else if ch == '/' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                out.push(Tok::FloorDiv);
                i += 2;
            } else {
                out.push(Tok::Slash);
                i += 1;
            }
        } else if ch.is_ascii_digit() || ch == '.' {
            let start = i;
            if ch == '0' && i + 1 < bytes.len() {
                let next = bytes[i + 1].to_ascii_lowercase();
                if matches!(next, b'x' | b'b' | b'o') {
                    let radix = match next {
                        b'x' => 16,
                        b'b' => 2,
                        _ => 8,
                    };
                    i += 2;
                    let dig_start = i;
                    while i < bytes.len() {
                        let b = bytes[i];
                        if b == b'_' || (b as char).is_digit(radix) {
                            i += 1;
                        } else {
                            break;
                        }
                    }
                    let raw = s[dig_start..i].replace('_', "");
                    if raw.is_empty() {
                        return None;
                    }
                    let val = i128::from_str_radix(&raw, radix).ok()?;
                    out.push(Tok::Num(Num::Int(val)));
                    continue;
                }
            }
            let mut is_float = false;
            while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b'.' {
                is_float = true;
                i += 1;
                while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
                    i += 1;
                }
            }
            if i < bytes.len() && matches!(bytes[i], b'e' | b'E') {
                let save = i;
                i += 1;
                if i < bytes.len() && matches!(bytes[i], b'+' | b'-') {
                    i += 1;
                }
                let exp_start = i;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                if i > exp_start {
                    is_float = true;
                } else {
                    i = save;
                }
            }
            let raw = s[start..i].replace('_', "");
            if raw.is_empty() || raw == "." {
                return None;
            }
            if is_float {
                let v = raw.parse::<f64>().ok()?;
                out.push(Tok::Num(Num::Float(v)));
            } else if let Ok(iv) = raw.parse::<i128>() {
                out.push(Tok::Num(Num::Int(iv)));
            } else {
                let fv = raw.parse::<f64>().ok()?;
                out.push(Tok::Num(Num::Float(fv)));
            }
        } else if ch.is_alphabetic() || ch == '_' {
            let start = i;
            i += ch.len_utf8();
            while i < bytes.len() {
                let c = s[i..].chars().next()?;
                if c.is_alphanumeric() || c == '_' {
                    i += c.len_utf8();
                } else {
                    break;
                }
            }
            out.push(Tok::Ident(s[start..i].to_lowercase()));
        } else {
            return None;
        }
        if out.len() > MAX_NODES {
            return None;
        }
    }
    Some(out)
}

struct Parser<'a> {
    toks: &'a [Tok],
    pos: usize,
    nodes: usize,
}

impl<'a> Parser<'a> {
    fn bump_node(&mut self) -> Option<()> {
        self.nodes += 1;
        if self.nodes > MAX_NODES {
            None
        } else {
            Some(())
        }
    }

    fn peek(&self) -> Option<&'a Tok> {
        self.toks.get(self.pos)
    }

    fn parse_add(&mut self, depth: usize) -> Option<Num> {
        if depth > MAX_DEPTH {
            return None;
        }
        let mut left = self.parse_mul(depth + 1)?;
        while let Some(tok) = self.peek() {
            match tok {
                Tok::Plus => {
                    self.pos += 1;
                    self.bump_node()?;
                    let right = self.parse_mul(depth + 1)?;
                    left = match (left, right) {
                        (Num::Int(a), Num::Int(b)) => a
                            .checked_add(b)
                            .map(Num::Int)
                            .unwrap_or_else(|| Num::Float(a as f64 + b as f64)),
                        _ => Num::Float(left.as_f64() + right.as_f64()),
                    };
                    left = check_num(left)?;
                }
                Tok::Minus => {
                    self.pos += 1;
                    self.bump_node()?;
                    let right = self.parse_mul(depth + 1)?;
                    left = match (left, right) {
                        (Num::Int(a), Num::Int(b)) => a
                            .checked_sub(b)
                            .map(Num::Int)
                            .unwrap_or_else(|| Num::Float(a as f64 - b as f64)),
                        _ => Num::Float(left.as_f64() - right.as_f64()),
                    };
                    left = check_num(left)?;
                }
                _ => break,
            }
        }
        Some(left)
    }

    fn parse_mul(&mut self, depth: usize) -> Option<Num> {
        if depth > MAX_DEPTH {
            return None;
        }
        let mut left = self.parse_unary(depth + 1)?;
        while let Some(tok) = self.peek() {
            match tok {
                Tok::Star => {
                    self.pos += 1;
                    self.bump_node()?;
                    let right = self.parse_unary(depth + 1)?;
                    left = safe_mul(left, right)?;
                }
                Tok::Slash => {
                    self.pos += 1;
                    self.bump_node()?;
                    let right = self.parse_unary(depth + 1)?;
                    let rf = right.as_f64();
                    if rf == 0.0 {
                        return None;
                    }
                    left = check_num(Num::Float(left.as_f64() / rf))?;
                }
                Tok::FloorDiv => {
                    self.pos += 1;
                    self.bump_node()?;
                    let right = self.parse_unary(depth + 1)?;
                    let rf = right.as_f64();
                    if rf == 0.0 {
                        return None;
                    }
                    left = match (left, right) {
                        // `checked_*`: `i128::MIN // -1` overflows and `div_euclid` panics
                        // even in release builds (panic = abort would kill the daemon).
                        (Num::Int(a), Num::Int(b)) if b != 0 => {
                            match (a.checked_div_euclid(b), a.checked_rem(b)) {
                                (Some(q), Some(r)) => Num::Int(q - i128::from(b < 0 && r != 0)),
                                _ => Num::Float((left.as_f64() / rf).floor()),
                            }
                        }
                        _ => Num::Float((left.as_f64() / rf).floor()),
                    };
                    left = check_num(left)?;
                }
                Tok::Percent => {
                    self.pos += 1;
                    self.bump_node()?;
                    let right = self.parse_unary(depth + 1)?;
                    let rf = right.as_f64();
                    if rf == 0.0 {
                        return None;
                    }
                    let lf = left.as_f64();
                    let rem = ((lf % rf) + rf) % rf;
                    left = match (left, right) {
                        (Num::Int(a), Num::Int(b)) if b > 0 => Num::Int(a.rem_euclid(b)),
                        _ => Num::Float(rem),
                    };
                    left = check_num(left)?;
                }
                _ => break,
            }
        }
        Some(left)
    }

    fn parse_unary(&mut self, depth: usize) -> Option<Num> {
        if depth > MAX_DEPTH {
            return None;
        }
        match self.peek() {
            Some(Tok::Plus) => {
                self.pos += 1;
                self.bump_node()?;
                self.parse_unary(depth + 1)
            }
            Some(Tok::Minus) => {
                self.pos += 1;
                self.bump_node()?;
                let v = self.parse_unary(depth + 1)?;
                let neg = match v {
                    Num::Int(i) => i
                        .checked_neg()
                        .map(Num::Int)
                        .unwrap_or(Num::Float(-(i as f64))),
                    Num::Float(f) => Num::Float(-f),
                };
                check_num(neg)
            }
            _ => self.parse_pow(depth + 1),
        }
    }

    fn parse_pow(&mut self, depth: usize) -> Option<Num> {
        if depth > MAX_DEPTH {
            return None;
        }
        let base = self.parse_primary(depth + 1)?;
        if matches!(self.peek(), Some(Tok::Pow)) {
            self.pos += 1;
            self.bump_node()?;
            // Right-associative like Python (`2**3**2 == 2**(3**2)`).
            let exp = self.parse_unary(depth + 1)?;
            return safe_pow(base, exp);
        }
        Some(base)
    }

    fn parse_primary(&mut self, depth: usize) -> Option<Num> {
        if depth > MAX_DEPTH {
            return None;
        }
        self.bump_node()?;
        match self.peek()? {
            Tok::Num(n) => {
                let v = *n;
                self.pos += 1;
                check_num(v)
            }
            Tok::LParen => {
                self.pos += 1;
                let v = self.parse_add(depth + 1)?;
                if !matches!(self.peek(), Some(Tok::RParen)) {
                    return None;
                }
                self.pos += 1;
                Some(v)
            }
            Tok::Ident(name) => {
                let fname = name.clone();
                self.pos += 1;
                if matches!(self.peek(), Some(Tok::LParen)) {
                    self.pos += 1;
                    let mut args = Vec::new();
                    if !matches!(self.peek(), Some(Tok::RParen)) {
                        loop {
                            args.push(self.parse_add(depth + 1)?);
                            if args.len() > 8 {
                                return None;
                            }
                            if matches!(self.peek(), Some(Tok::Comma)) {
                                self.pos += 1;
                            } else {
                                break;
                            }
                        }
                    }
                    if !matches!(self.peek(), Some(Tok::RParen)) {
                        return None;
                    }
                    self.pos += 1;
                    eval_func(&fname, &args)
                } else {
                    match fname.as_str() {
                        "pi" => Some(Num::Float(std::f64::consts::PI)),
                        "tau" => Some(Num::Float(std::f64::consts::TAU)),
                        "e" => Some(Num::Float(std::f64::consts::E)),
                        _ => None,
                    }
                }
            }
            _ => None,
        }
    }
}

fn eval_func(name: &str, args: &[Num]) -> Option<Num> {
    let val = match name {
        "sqrt" if args.len() == 1 => {
            let x = args[0].as_f64();
            if x < 0.0 {
                return None;
            }
            Num::Float(x.sqrt())
        }
        "sin" if args.len() == 1 => Num::Float(args[0].as_f64().sin()),
        "cos" if args.len() == 1 => Num::Float(args[0].as_f64().cos()),
        "tan" if args.len() == 1 => Num::Float(args[0].as_f64().tan()),
        "asin" if args.len() == 1 => Num::Float(args[0].as_f64().asin()),
        "acos" if args.len() == 1 => Num::Float(args[0].as_f64().acos()),
        "atan" if args.len() == 1 => Num::Float(args[0].as_f64().atan()),
        "log" | "log10" if args.len() == 1 => Num::Float(args[0].as_f64().log10()),
        "ln" if args.len() == 1 => Num::Float(args[0].as_f64().ln()),
        "log2" if args.len() == 1 => Num::Float(args[0].as_f64().log2()),
        "exp" if args.len() == 1 => Num::Float(args[0].as_f64().exp()),
        "abs" if args.len() == 1 => match args[0] {
            Num::Int(i) => i
                .checked_abs()
                .map(Num::Int)
                .unwrap_or(Num::Float((i as f64).abs())),
            Num::Float(f) => Num::Float(f.abs()),
        },
        "floor" if args.len() == 1 => Num::Float(args[0].as_f64().floor()),
        "ceil" if args.len() == 1 => Num::Float(args[0].as_f64().ceil()),
        "round" if args.len() == 1 => Num::Float(args[0].as_f64().round()),
        "round" if args.len() == 2 => {
            let digits = args[1].as_exact_i128()?;
            if !(-12..=12).contains(&digits) {
                return None;
            }
            let factor = 10f64.powi(digits as i32);
            Num::Float((args[0].as_f64() * factor).round() / factor)
        }
        "min" if (1..=8).contains(&args.len()) => {
            let mut best = args[0];
            for &a in &args[1..] {
                if a.as_f64() < best.as_f64() {
                    best = a;
                }
            }
            best
        }
        "max" if (1..=8).contains(&args.len()) => {
            let mut best = args[0];
            for &a in &args[1..] {
                if a.as_f64() > best.as_f64() {
                    best = a;
                }
            }
            best
        }
        _ => return None,
    };
    check_num(val)
}

fn is_date_or_range(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() || !t.contains('-') {
        return false;
    }
    let parts: Vec<&str> = t.split('-').collect();
    parts.len() >= 2 && parts.iter().all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

fn preprocess(expr: &str) -> Option<String> {
    let s = expr.trim();
    if s.is_empty() || s.len() > MAX_EXPR_LEN || is_date_or_range(s) {
        return None;
    }
    let mut s = s
        .replace('×', "*")
        .replace('÷', "/")
        .replace('−', "-")
        .replace('π', "pi")
        .replace('^', "**");

    // Rewrite "<num>% of|від|от <rest>" -> "(<num>*0.01)*<rest>"
    s = rewrite_percent_of(&s);
    // Rewrite trailing "<num>%" before end or operator/+,-,*,/,^,) -> "(<num>*0.01)"
    s = rewrite_trailing_percent(&s);
    Some(s)
}

fn rewrite_percent_of(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 16);
    let bytes = input.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let num_start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b'.' {
                i += 1;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
            }
            let num = &input[num_start..i];
            let mut j = i;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'%' {
                j += 1;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                let rest = &input[j..];
                let kw_len = if rest.get(..2).is_some_and(|s| s.eq_ignore_ascii_case("of")) {
                    Some(2)
                } else if rest.starts_with("від") || rest.starts_with("ВІД") || rest.starts_with("Від") {
                    Some("від".len())
                } else if rest.starts_with("от") || rest.starts_with("ОТ") || rest.starts_with("От") {
                    Some("от".len())
                } else {
                    None
                };
                if let Some(kl) = kw_len {
                    let after_kw = &rest[kl..];
                    if after_kw.starts_with(char::is_whitespace) {
                        let ws_len: usize = after_kw
                            .chars()
                            .take_while(|c| c.is_whitespace())
                            .map(char::len_utf8)
                            .sum();
                        out.push('(');
                        out.push_str(num);
                        out.push_str("*0.01)*");
                        i = j + kl + ws_len;
                        continue;
                    }
                }
            }
            out.push_str(num);
        } else if let Some(ch) = input[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn rewrite_trailing_percent(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 16);
    let bytes = input.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let num_start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b'.' {
                i += 1;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
            }
            let num = &input[num_start..i];
            let mut j = i;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'%' {
                let mut k = j + 1;
                while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                    k += 1;
                }
                let ok_after = k == bytes.len()
                    || matches!(bytes[k], b'+' | b'-' | b'*' | b'/' | b'^' | b')');
                if ok_after {
                    out.push('(');
                    out.push_str(num);
                    out.push_str("*0.01)");
                    i = j + 1;
                    continue;
                }
            }
            out.push_str(num);
        } else if let Some(ch) = input[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn eval_ast(expr: &str) -> Option<Num> {
    let pre = preprocess(expr)?;
    let toks = tokenize(&pre)?;
    if toks.is_empty() {
        return None;
    }
    let mut parser = Parser {
        toks: &toks,
        pos: 0,
        nodes: 0,
    };
    let val = parser.parse_add(0)?;
    if parser.pos != toks.len() {
        return None;
    }
    if let Num::Float(f) = val {
        if f.is_finite() && f.fract() == 0.0 && f.abs() < 1e15 {
            return Some(Num::Int(f as i128));
        }
    }
    Some(val)
}

/// Format a number matching Python's `fmt_num(v, sig)`.
fn fmt_num(v: Num, sig: usize) -> String {
    if let Some(i) = v.as_exact_i128() {
        return i.to_string();
    }
    fmt_f64_sig(v.as_f64(), sig)
}

fn fmt_f64_sig(v: f64, sig: usize) -> String {
    if !v.is_finite() {
        return String::new();
    }
    if v == 0.0 {
        return "0".into();
    }
    let abs = v.abs();
    let exp = abs.log10().floor() as i32;
    if exp >= -4 && exp < sig as i32 {
        let dec = ((sig as i32) - 1 - exp).max(0) as usize;
        let s = format!("{v:.dec$}");
        if s.contains('.') {
            s.trim_end_matches('0').trim_end_matches('.').to_string()
        } else {
            s
        }
    } else {
        let dec = sig.saturating_sub(1);
        let raw = format!("{v:.dec$e}");
        if let Some((mant, ex)) = raw.split_once('e') {
            let m = if mant.contains('.') {
                mant.trim_end_matches('0').trim_end_matches('.')
            } else {
                mant
            };
            let exp_i: i32 = ex.parse().unwrap_or(0);
            format!("{m}e{exp_i:+03}")
        } else {
            raw
        }
    }
}

fn fmt_base(n: i128, base: &str) -> String {
    let neg = n < 0;
    let abs = n.unsigned_abs();
    let prefix = if neg { "-" } else { "" };
    match base {
        "hex" => format!("{prefix}0x{abs:x}"),
        "bin" => format!("{prefix}0b{abs:b}"),
        "oct" => format!("{prefix}0o{abs:o}"),
        _ => n.to_string(),
    }
}

fn format_bases_summary(n: i128) -> String {
    let mut parts = vec![format!("hex {}", fmt_base(n, "hex"))];
    if n.unsigned_abs() <= 0xFFFF_FFFF {
        parts.push(format!("bin {}", fmt_base(n, "bin")));
    }
    parts.push(format!("oct {}", fmt_base(n, "oct")));
    parts.join(" · ")
}

fn split_conversion_last(s: &str) -> Option<(&str, &str)> {
    // Find the last occurrence of whitespace + (to|in|as|->|→) + whitespace
    let lower = s.to_ascii_lowercase();
    let mut best: Option<(usize, usize)> = None;
    let seps = [" to ", " in ", " as ", " -> ", " → "];
    for sep in seps {
        if let Some(pos) = lower.rfind(sep) {
            let end = pos + sep.len();
            if best.map(|(bp, _)| pos > bp).unwrap_or(true) {
                best = Some((pos, end));
            }
        }
    }
    // Check byte positions are valid char boundaries in original `s` (for ASCII/UTF-8 safety)
    let (start, end) = best?;
    if !s.is_char_boundary(start) || !s.is_char_boundary(end) {
        return None;
    }
    let left = s[..start].trim();
    let right = s[end..].trim();
    if left.is_empty() || right.is_empty() {
        return None;
    }
    Some((left, right))
}

fn base_target(tok: &str) -> Option<&'static str> {
    match tok.to_ascii_lowercase().as_str() {
        "hex" | "hexadecimal" | "16" => Some("hex"),
        "bin" | "binary" | "2" => Some("bin"),
        "oct" | "octal" | "8" => Some("oct"),
        "dec" | "decimal" | "10" => Some("dec"),
        _ => None,
    }
}

fn eval_base_conversion(s: &str) -> Option<CalcResult> {
    // 1. hex(...), bin(...), oct(...)
    let low = s.to_ascii_lowercase();
    for fn_name in ["hex", "bin", "oct"] {
        if let Some(rest) = low.strip_prefix(fn_name) {
            let rest_orig = &s[fn_name.len()..].trim();
            if rest.trim().starts_with('(') && rest_orig.ends_with(')') {
                let inner = rest_orig[1..rest_orig.len() - 1].trim();
                let val = eval_ast(inner)?.as_exact_i128()?;
                if val.unsigned_abs() <= MAX_BASE_INT.unsigned_abs() {
                    let out = fmt_base(val, fn_name);
                    return Some(CalcResult {
                        name: format!("= {out}"),
                        sub: format!("{inner} ({val}) → {fn_name}"),
                        value: out,
                        num_value: String::new(),
                        unit: String::new(),
                        expr: None,
                        confident: true,
                    });
                }
            }
        }
    }

    // 2. "<expr> to|in|as|->|→ hex|bin|oct|dec"
    if let Some((left, right)) = split_conversion_last(s) {
        if let Some(lbl) = base_target(right) {
            let val = eval_ast(left)?.as_exact_i128()?;
            if val.unsigned_abs() <= MAX_BASE_INT.unsigned_abs() {
                let out = fmt_base(val, lbl);
                return Some(CalcResult {
                    name: format!("= {out}"),
                    sub: format!("{left} → {lbl}"),
                    value: out,
                    num_value: String::new(),
                    unit: String::new(),
                    expr: None,
                    confident: true,
                });
            }
        }
    }
    None
}

fn temp_alias(tok: &str) -> Option<&'static str> {
    match tok {
        "c" | "°c" | "celsius" | "degc" => Some("°C"),
        "f" | "°f" | "fahrenheit" | "degf" => Some("°F"),
        "k" | "kelvin" => Some("K"),
        _ => None,
    }
}

fn convert_temp(val: f64, src: &str, dst: &str) -> f64 {
    let c = match src {
        "°C" => val,
        "°F" => (val - 32.0) * 5.0 / 9.0,
        _ => val - 273.15,
    };
    match dst {
        "°C" => c,
        "°F" => c * 9.0 / 5.0 + 32.0,
        _ => c + 273.15,
    }
}

fn linear_unit(tok: &str) -> Option<(&'static str, &'static str, f64)> {
    // Returns (category, canonical_label, factor_to_base)
    let entry = match tok {
        // Length (m)
        "mm" | "millimeter" | "millimeters" | "millimetre" | "millimetres" => ("len", "mm", 1e-3),
        "cm" | "centimeter" | "centimeters" | "centimetre" | "centimetres" => ("len", "cm", 1e-2),
        "m" | "meter" | "meters" | "metre" | "metres" => ("len", "m", 1.0),
        "km" | "kilometer" | "kilometers" | "kilometre" | "kilometres" => ("len", "km", 1000.0),
        "um" | "µm" => ("len", "µm", 1e-6),
        "in" | "inch" | "inches" => ("len", "in", 0.0254),
        "ft" | "foot" | "feet" => ("len", "ft", 0.3048),
        "yd" | "yard" | "yards" => ("len", "yd", 0.9144),
        "mi" | "mile" | "miles" => ("len", "mi", 1609.344),
        "nmi" => ("len", "nmi", 1852.0),
        // Mass (kg)
        "mg" => ("mass", "mg", 1e-6),
        "g" | "gram" | "grams" => ("mass", "g", 1e-3),
        "kg" | "kilogram" | "kilograms" => ("mass", "kg", 1.0),
        "t" | "tonne" | "tonnes" => ("mass", "t", 1000.0),
        "oz" | "ounce" | "ounces" => ("mass", "oz", 0.028_349_523_125),
        "lb" | "lbs" | "pound" | "pounds" => ("mass", "lb", 0.453_592_37),
        "st" | "stone" => ("mass", "st", 6.350_293_18),
        // Power (W)
        "w" | "watt" | "watts" => ("pow", "W", 1.0),
        "kw" | "kilowatt" | "kilowatts" => ("pow", "kW", 1e3),
        "mw" | "megawatt" | "megawatts" => ("pow", "MW", 1e6),
        "gw" | "gigawatt" | "gigawatts" => ("pow", "GW", 1e9),
        "hp" => ("pow", "hp", 745.699_871_582_270_2),
        // Energy (J)
        "j" => ("eng", "J", 1.0),
        "kj" => ("eng", "kJ", 1e3),
        "mj" => ("eng", "MJ", 1e6),
        "cal" => ("eng", "cal", 4.184),
        "kcal" => ("eng", "kcal", 4184.0),
        "wh" => ("eng", "Wh", 3600.0),
        "kwh" => ("eng", "kWh", 3.6e6),
        "mwh" => ("eng", "MWh", 3.6e9),
        "btu" => ("eng", "BTU", 1_055.055_852_62),
        // Speed (m/s)
        "m/s" | "mps" => ("spd", "m/s", 1.0),
        "km/h" | "kmh" | "kph" => ("spd", "km/h", 1.0 / 3.6),
        "mph" => ("spd", "mph", 0.44704),
        "kt" | "kn" | "knot" | "knots" => ("spd", "kn", 1852.0 / 3600.0),
        "ft/s" | "fps" => ("spd", "ft/s", 0.3048),
        // Time (s)
        "ms" => ("time", "ms", 1e-3),
        "s" | "sec" | "secs" | "second" | "seconds" => ("time", "s", 1.0),
        "min" | "mins" | "minute" | "minutes" => ("time", "min", 60.0),
        "h" | "hr" | "hrs" | "hour" | "hours" => ("time", "h", 3600.0),
        "d" | "day" | "days" => ("time", "d", 86_400.0),
        "wk" | "week" | "weeks" => ("time", "wk", 604_800.0),
        "yr" | "year" | "years" => ("time", "yr", 31_557_600.0),
        // Data (B)
        "bit" | "bits" => ("data", "bit", 0.125),
        "kbit" => ("data", "kbit", 125.0),
        "mbit" => ("data", "Mbit", 125_000.0),
        "gbit" => ("data", "Gbit", 125_000_000.0),
        "b" | "byte" | "bytes" => ("data", "B", 1.0),
        "kb" => ("data", "KB", 1e3),
        "mb" => ("data", "MB", 1e6),
        "gb" => ("data", "GB", 1e9),
        "tb" => ("data", "TB", 1e12),
        "pb" => ("data", "PB", 1e15),
        "kib" => ("data", "KiB", 1024.0),
        "mib" => ("data", "MiB", 1_048_576.0),
        "gib" => ("data", "GiB", 1_073_741_824.0),
        "tib" => ("data", "TiB", 1_099_511_627_776.0),
        // Area (m^2)
        "mm2" | "mm^2" => ("area", "mm²", 1e-6),
        "cm2" | "cm^2" => ("area", "cm²", 1e-4),
        "m2" | "m^2" | "sqm" => ("area", "m²", 1.0),
        "km2" | "km^2" => ("area", "km²", 1e6),
        "ha" | "hectare" => ("area", "ha", 1e4),
        "ft2" | "ft^2" | "sqft" => ("area", "ft²", 0.092_903_04),
        "mi2" | "sqmi" => ("area", "mi²", 2_589_988.110_336),
        "acre" | "acres" => ("area", "acre", 4_046.856_422_4),
        // Volume (L)
        "ml" => ("vol", "mL", 1e-3),
        "l" | "liter" | "liters" | "litre" | "litres" => ("vol", "L", 1.0),
        "m3" | "m^3" => ("vol", "m³", 1000.0),
        "tsp" => ("vol", "tsp", 0.004_928_921_593_75),
        "tbsp" => ("vol", "tbsp", 0.014_786_764_781_25),
        "floz" => ("vol", "fl oz", 0.029_573_529_562_5),
        "cup" | "cups" => ("vol", "cup", 0.236_588_236_5),
        "pt" | "pint" => ("vol", "pt", 0.473_176_473),
        "qt" | "quart" => ("vol", "qt", 0.946_352_946),
        "gal" | "gallon" | "gallons" => ("vol", "gal", 3.785_411_784),
        // Pressure (Pa)
        "pa" => ("pres", "Pa", 1.0),
        "kpa" => ("pres", "kPa", 1e3),
        "mpa" => ("pres", "MPa", 1e6),
        "bar" => ("pres", "bar", 1e5),
        "mbar" => ("pres", "mbar", 100.0),
        "psi" => ("pres", "psi", 6_894.757_293_168),
        "atm" => ("pres", "atm", 101_325.0),
        "mmhg" => ("pres", "mmHg", 133.322_387_415),
        "torr" => ("pres", "Torr", 101_325.0 / 760.0),
        // Angle (rad)
        "deg" | "°" | "degree" | "degrees" => ("ang", "°", std::f64::consts::PI / 180.0),
        "rad" | "radian" | "radians" => ("ang", "rad", 1.0),
        "grad" => ("ang", "grad", std::f64::consts::PI / 200.0),
        // Frequency (Hz)
        "hz" => ("freq", "Hz", 1.0),
        "khz" => ("freq", "kHz", 1e3),
        "mhz" => ("freq", "MHz", 1e6),
        "ghz" => ("freq", "GHz", 1e9),
        _ => return None,
    };
    Some(entry)
}

fn currency_sym(tok: &str) -> Option<&'static str> {
    match tok {
        "$" => Some("USD"),
        "€" => Some("EUR"),
        "£" => Some("GBP"),
        "₴" => Some("UAH"),
        "¥" => Some("JPY"),
        _ => None,
    }
}

fn offline_usd_rates() -> HashMap<String, f64> {
    [
        ("USD", 1.0),
        ("EUR", 0.92),
        ("UAH", 41.5),
        ("GBP", 0.79),
        ("PLN", 4.05),
        ("CHF", 0.88),
        ("CAD", 1.39),
        ("AUD", 1.53),
        ("JPY", 152.0),
        ("CNY", 7.24),
        ("CZK", 23.5),
        ("SEK", 10.7),
        ("NOK", 11.0),
        ("DKK", 6.86),
        ("INR", 84.5),
        ("TRY", 34.5),
        ("KRW", 1395.0),
        ("BRL", 5.8),
        ("MXN", 20.3),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect()
}

struct RatesCache {
    path: PathBuf,
    mtime_ns: u128,
    rates: HashMap<String, f64>,
    note: String,
}

static RATES_CACHE: Mutex<Option<RatesCache>> = Mutex::new(None);

fn load_currency_rates() -> (HashMap<String, f64>, String) {
    let path = env_override("RATES_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| SearchPaths::resolve().cache_dir.join("rates.json"));
    if let Ok(meta) = fs::metadata(&path) {
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        if let Ok(guard) = RATES_CACHE.lock() {
            if let Some(ref cached) = *guard {
                if cached.path == path && cached.mtime_ns == mtime_ns {
                    return (cached.rates.clone(), cached.note.clone());
                }
            }
        }
        if let Ok(raw) = fs::read_to_string(&path) {
            if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&raw) {
                if let Some(Value::Object(rates_obj)) = obj.get("rates") {
                    let mut clean = HashMap::new();
                    for (k, v) in rates_obj {
                        if let Some(fv) = v.as_f64() {
                            if fv.is_finite() && fv > 0.0 {
                                clean.insert(k.to_uppercase(), fv);
                            }
                        }
                    }
                    if clean.contains_key("USD") {
                        let note = obj
                            .get("date")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(|d| format!("cached {d}"))
                            .unwrap_or_else(|| "cached rates".into());
                        if let Ok(mut guard) = RATES_CACHE.lock() {
                            *guard = Some(RatesCache {
                                path,
                                mtime_ns,
                                rates: clean.clone(),
                                note: note.clone(),
                            });
                        }
                        return (clean, note);
                    }
                }
            }
        }
    }
    (offline_usd_rates(), "offline approx.".into())
}

fn parse_amount_unit(left: &str) -> Option<(Num, String)> {
    let s = left.trim();
    if s.is_empty() {
        return None;
    }
    let first = s.chars().next()?;
    let first_str = first.to_string();
    if let Some(code) = currency_sym(&first_str) {
        let rest = s[first.len_utf8()..].trim();
        let val = eval_ast(rest)?;
        return Some((val, code.to_string()));
    }
    // Split trailing unit token from expression: "<expr> <unit>" or "<num><unit>"
    let chars: Vec<(usize, char)> = s.char_indices().collect();
    let mut unit_start = chars.len();
    for idx in (0..chars.len()).rev() {
        let ch = chars[idx].1;
        if ch.is_ascii_alphanumeric() || matches!(ch, '°' | 'µ' | '/' | '^') {
            unit_start = idx;
        } else {
            break;
        }
    }
    // Trim leading digits inside unit_start (e.g. "100km" -> expr="100", unit="km")
    while unit_start < chars.len() && chars[unit_start].1.is_ascii_digit() {
        unit_start += 1;
    }
    if unit_start >= chars.len() {
        return None;
    }
    let byte_pos = chars[unit_start].0;
    let unit_part = s[byte_pos..].trim();
    let expr_part = s[..byte_pos].trim();
    if expr_part.is_empty() || unit_part.is_empty() {
        return None;
    }
    let first_u = unit_part.chars().next()?;
    if !(first_u.is_ascii_alphabetic() || matches!(first_u, '°' | 'µ' | '/')) {
        return None;
    }
    let val = eval_ast(expr_part)?;
    Some((val, unit_part.to_string()))
}

fn eval_unit_or_currency(s: &str) -> Option<CalcResult> {
    let (left, right) = split_conversion_last(s)?;
    let (val, src_tok) = parse_amount_unit(left)?;
    let sl = src_tok.to_lowercase();
    let dl = right.to_lowercase();

    // 1. Temperature
    if let (Some(su), Some(du)) = (temp_alias(&sl), temp_alias(&dl)) {
        let out = convert_temp(val.as_f64(), su, du);
        let num_s = fmt_f64_sig(out, 10);
        let in_s = fmt_num(val, 10);
        return Some(CalcResult {
            value: format!("{num_s} {du}"),
            num_value: num_s.clone(),
            unit: du.to_string(),
            name: format!("= {num_s} {du}"),
            sub: format!("{in_s} {su} → {du}"),
            expr: None,
            confident: true,
        });
    }

    // 2. Linear physical units
    if let (Some((sc, su, sf)), Some((dc, du, df))) = (linear_unit(&sl), linear_unit(&dl)) {
        if sc == dc {
            let out = val.as_f64() * sf / df;
            let num_s = fmt_f64_sig(out, 10);
            let in_s = fmt_num(val, 10);
            return Some(CalcResult {
                value: format!("{num_s} {du}"),
                num_value: num_s.clone(),
                unit: du.to_string(),
                name: format!("= {num_s} {du}"),
                sub: format!("{in_s} {su} → {du}"),
                expr: None,
                confident: true,
            });
        }
    }

    // 3. Currency (non-blocking local cached or offline approx.)
    let su = currency_sym(&src_tok)
        .map(str::to_string)
        .unwrap_or_else(|| src_tok.to_uppercase());
    let du = currency_sym(right)
        .map(str::to_string)
        .unwrap_or_else(|| right.to_uppercase());
    let (rates, note) = load_currency_rates();
    if let (Some(&sr), Some(&dr)) = (rates.get(&su), rates.get(&du)) {
        let out = val.as_f64() * dr / sr;
        let mut num_s = if out.abs() >= 0.01 {
            format!("{out:.2}")
        } else {
            fmt_f64_sig(out, 6)
        };
        if let Some(stripped) = num_s.strip_suffix(".00") {
            num_s = stripped.to_string();
        }
        let in_s = fmt_num(val, 10);
        return Some(CalcResult {
            value: format!("{num_s} {du}"),
            num_value: num_s.clone(),
            unit: du.clone(),
            name: format!("= {num_s} {du}"),
            sub: format!("{in_s} {su} → {du} ({note})"),
            expr: None,
            confident: true,
        });
    }
    None
}

fn has_base_literal(s: &str) -> bool {
    let bytes = s.as_bytes();
    for i in 0..bytes.len().saturating_sub(2) {
        if bytes[i] == b'0'
            && matches!(bytes[i + 1], b'x' | b'X' | b'b' | b'B' | b'o' | b'O')
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
            && bytes[i + 2].is_ascii_hexdigit()
        {
            return true;
        }
    }
    false
}

/// Calculator-app compatible expression string (for "Open in Calculator"), or None.
pub fn calc_expr(q: &str) -> Option<String> {
    let s = q.trim().to_lowercase();
    if s.is_empty() || s.len() > 120 || !s.chars().any(|c| c.is_ascii_digit()) {
        return None;
    }
    if !s.chars().all(|c| {
        c.is_ascii_digit()
            || c.is_whitespace()
            || matches!(
                c,
                '.' | ',' | '+' | '-' | '*' | '/' | '%' | '^' | '(' | ')' | '×' | '÷'
            )
            || c.is_alphabetic()
    }) {
        return None;
    }
    let body = s.trim_start_matches(['-', '+', ' ']);
    if !body
        .chars()
        .any(|c| matches!(c, '+' | '-' | '*' | '/' | '%' | '^' | '×' | '÷' | '('))
    {
        return None;
    }
    let allowed = [
        "sqrt", "sin", "cos", "tan", "log", "ln", "log2", "exp", "abs", "round", "floor", "ceil",
        "pi", "e", "of", "від", "от",
    ];
    let mut out = String::with_capacity(s.len());
    let mut word = String::new();
    let flush = |w: &mut String, dst: &mut String| -> bool {
        if w.is_empty() {
            return true;
        }
        if !allowed.contains(&w.as_str()) {
            return false;
        }
        if w == "від" || w == "от" {
            dst.push_str("of");
        } else {
            dst.push_str(w);
        }
        w.clear();
        true
    };
    for ch in s.chars() {
        if ch.is_alphabetic() {
            word.push(ch);
        } else {
            if !flush(&mut word, &mut out) {
                return None;
            }
            out.push(ch);
        }
    }
    if !flush(&mut word, &mut out) {
        return None;
    }
    Some(out)
}

pub fn calc_bin() -> String {
    if let Some(b) = env_override("CALC_BIN") {
        return b;
    }
    let local = paths::home_dir().join(".local/bin/nfua-calc");
    if local.is_file() {
        return local.to_string_lossy().into_owned();
    }
    let path_var = env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into());
    for dir in path_var.split(':').filter(|d| !d.is_empty()) {
        let cand = Path::new(dir).join("nfua-calc");
        if cand.is_file() {
            return cand.to_string_lossy().into_owned();
        }
    }
    local.to_string_lossy().into_owned()
}

/// Evaluate arithmetic, base literals/conversions, unit conversions, and currency conversions.
pub fn evaluate(q: &str) -> Option<CalcResult> {
    let s = q.trim();
    if s.is_empty() || s.len() > MAX_EXPR_LEN || !s.chars().any(|c| c.is_ascii_digit()) {
        return None;
    }
    if let Some(r) = eval_base_conversion(s) {
        return Some(r);
    }
    if let Some(r) = eval_unit_or_currency(s) {
        return Some(r);
    }
    let has_base = has_base_literal(s);
    let expr = calc_expr(s);
    let has_op = s
        .chars()
        .any(|c| matches!(c, '+' | '-' | '*' | '/' | '^' | '×' | '÷' | '%' | '(' | ')'));
    if !has_base && expr.is_none() {
        let body = s.trim_start_matches(['-', '+', ' ']);
        if !body
            .chars()
            .any(|c| matches!(c, '+' | '-' | '*' | '/' | '%' | '^' | '×' | '÷' | '('))
        {
            return None;
        }
        if !has_op {
            return None;
        }
    }
    let val = eval_ast(s)?;
    if !has_base && !has_op {
        return None;
    }
    let num_s = fmt_num(val, 12);
    let low = s.to_lowercase();
    let confident = has_base
        || low.contains(" - ")
        || low.chars().any(|c| {
            matches!(c, '*' | '/' | '^' | '(' | ')' | '+' | '×' | '÷' | '%')
                || c.is_ascii_alphabetic()
        });
    let sub = if has_base {
        if let Some(iv) = val.as_exact_i128() {
            format!("{s} · {}", format_bases_summary(iv))
        } else {
            s.to_string()
        }
    } else {
        s.to_string()
    };
    Some(CalcResult {
        value: num_s.clone(),
        num_value: num_s.clone(),
        unit: String::new(),
        name: format!("= {num_s}"),
        sub,
        expr,
        confident,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_arithmetic_and_functions() {
        assert_eq!(evaluate("(12 + 8) * 3").map(|r| r.value), Some("60".into()));
        assert_eq!(evaluate("25 * 4 + 17").map(|r| r.value), Some("117".into()));
        assert_eq!(evaluate("15% of 200").map(|r| r.value), Some("30".into()));
        assert_eq!(evaluate("15% від 200").map(|r| r.value), Some("30".into()));
        assert_eq!(evaluate("sqrt(144) + 2^3").map(|r| r.value), Some("20".into()));
        assert_eq!(evaluate("min(9, 4, 7)").map(|r| r.value), Some("4".into()));
        // Dates & plain numbers must not evaluate as calc
        assert!(evaluate("2026-12-02").is_none());
        assert!(evaluate("42").is_none());
        // Adversarial exponent DoS rejected cleanly
        assert!(evaluate("9**9**9").is_none());
        assert!(evaluate("2^5000").is_none());
    }

    #[test]
    fn test_bases_units_and_currency() {
        let h = evaluate("0xff").expect("hex literal");
        assert_eq!(h.value, "255");
        assert!(h.sub.contains("bin 0b11111111"));

        assert_eq!(evaluate("255 to hex").map(|r| r.value), Some("0xff".into()));
        assert_eq!(evaluate("bin(10)").map(|r| r.value), Some("0b1010".into()));

        let t = evaluate("100 C to F").expect("temp");
        assert_eq!(t.value, "212 °F");

        let d = evaluate("1024 MiB in GiB").expect("data");
        assert_eq!(d.value, "1 GiB");

        let c = evaluate("$100 to UAH").expect("currency");
        assert_eq!(c.unit, "UAH");
        assert!(c.sub.contains("USD → UAH"));
    }

    #[test]
    fn test_i128_min_edge_cases_never_panic() {
        // i128::MIN is reachable as `-MAX - 1`; these used to panic (div_euclid / abs overflow).
        let m = "(-0x7fffffffffffffffffffffffffffffff-1)";
        for e in [
            format!("hex{m}"),
            format!("{m} to hex"),
            format!("{m}//-1"),
            format!("{m}%-1"),
            format!("round(1,{m})"),
            format!("abs{m}"),
            format!("-{m}"),
        ] {
            let r = std::panic::catch_unwind(|| evaluate(&e));
            assert!(r.is_ok(), "panicked on {e}");
        }
        assert_eq!(evaluate("7//-2").map(|r| r.value), Some("-4".into()));
        assert_eq!(evaluate("-7//-2").map(|r| r.value), Some("3".into()));
        assert_eq!(evaluate("-7//2").map(|r| r.value), Some("-4".into()));
        assert!(evaluate("round(1, 13)").is_none());
    }

    #[test]
    fn test_utf8_percent_currency_and_kelvin_never_panic() {
        for q in ["20% ₴", "5%€", "10%…", "100K to C", "50 K in F"] {
            let r = std::panic::catch_unwind(|| evaluate(q));
            assert!(r.is_ok(), "calc::evaluate panicked on {q:?}");
        }
    }
}
