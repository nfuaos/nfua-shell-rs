//! Calculator engines matching `nfua-calc`'s `engine.py`, `scientific.py`, and `currency.py` 1:1:
//! Standard, Scientific, Programmer, Unit Converter (12 categories), Currency Converter (NBU rates),
//! and headless expression evaluator (`--eval`).

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::bigmath::{
    self, entry_text, fmt_money, fmt_number, fmt_rate, fmt_sci_number, group_int, parse_number,
    pi_frac, sci_binary, sci_factorial, sci_unary, std_binary, std_unary, BigRat, CalcError,
    CONV_DIGITS, DIVIDE_SIGN, ERR_DIV0, ERR_INVALID, ERR_OVERFLOW, MAX_DIGITS, MINUS_SIGN,
    SCI_DIGITS, TIMES_SIGN,
};

pub const HISTORY_MAX: usize = 20;
pub const MEMORY_MAX: usize = 100;
pub const MAX_PAREN_DEPTH: usize = 128;

pub const ANGLES: [&str; 3] = ["DEG", "RAD", "GRAD"];
pub const WORD_ORDER: [&str; 4] = ["QWORD", "DWORD", "WORD", "BYTE"];
pub const BASE_ORDER: [&str; 4] = ["HEX", "DEC", "OCT", "BIN"];
pub const SHIFT_MODES: [&str; 4] = ["arithmetic", "logical", "rotate", "rotate_carry"];
pub const PROG_LAYOUTS: [&str; 4] = ["auto", "narrow", "wide", "bits"];
pub const TRIG_BASES: [&str; 6] = ["sin", "cos", "tan", "sec", "csc", "cot"];

pub fn op_symbol(op: &str) -> &'static str {
    match op {
        "+" => "+",
        "-" => MINUS_SIGN,
        "*" => TIMES_SIGN,
        "/" => DIVIDE_SIGN,
        _ => "",
    }
}

// ===========================================================================
// Memory & History
// ===========================================================================

#[derive(Clone, Debug, Default)]
pub struct Memory {
    pub items: Vec<BigRat>,
}

impl Memory {
    pub fn store(&mut self, v: BigRat) {
        self.items.insert(0, v);
        self.items.truncate(MEMORY_MAX);
    }

    pub fn add(&mut self, v: &BigRat, index: usize, sign: i32) -> bool {
        if self.items.is_empty() {
            self.items.insert(0, BigRat::zero());
        }
        let idx = index.min(self.items.len() - 1);
        let delta = if sign < 0 { v.neg() } else { v.clone() };
        match self.items[idx].add(&delta).check() {
            Ok(res) => {
                self.items[idx] = res;
                true
            }
            Err(_) => false,
        }
    }

    pub fn recall(&self, index: usize) -> Option<BigRat> {
        self.items.get(index).cloned()
    }

    pub fn clear(&mut self, index: Option<usize>) {
        match index {
            None => self.items.clear(),
            Some(i) if i < self.items.len() => {
                self.items.remove(i);
            }
            _ => {}
        }
    }
}

#[derive(Clone, Debug)]
pub struct HistoryItem {
    pub expr: String,
    pub result: String,
    pub value: BigRat,
}

#[derive(Clone, Debug, Default)]
pub struct History {
    pub items: Vec<HistoryItem>,
}

impl History {
    pub fn add(&mut self, expr: String, result: String, value: BigRat) {
        self.items.insert(0, HistoryItem { expr, result, value });
        self.items.truncate(HISTORY_MAX);
    }

    pub fn clear(&mut self) {
        self.items.clear();
    }
}

// ===========================================================================
// Standard Calculator (immediate execution)
// ===========================================================================

pub struct StandardCalc {
    pub history: History,
    pub memory: Memory,
    pub value: BigRat,
    pub entry: Option<String>,
    pub cur_text: Option<String>,
    pub has_operand: bool,
    pub left: Option<BigRat>,
    pub op: Option<String>,
    pub parts: Vec<String>,
    pub last_op: Option<String>,
    pub last_operand: Option<BigRat>,
    pub after_eq: bool,
    pub eq_expr: String,
    pub error: Option<String>,
}

impl Default for StandardCalc {
    fn default() -> Self {
        Self::new()
    }
}

impl StandardCalc {
    pub fn new() -> Self {
        let mut s = Self {
            history: History::default(),
            memory: Memory::default(),
            value: BigRat::zero(),
            entry: Some("0".into()),
            cur_text: None,
            has_operand: true,
            left: None,
            op: None,
            parts: Vec::new(),
            last_op: None,
            last_operand: None,
            after_eq: false,
            eq_expr: String::new(),
            error: None,
        };
        s.clear();
        s
    }

    pub fn clear(&mut self) {
        self.value = BigRat::zero();
        self.entry = Some("0".into());
        self.cur_text = None;
        self.has_operand = true;
        self.left = None;
        self.op = None;
        self.parts.clear();
        self.last_op = None;
        self.last_operand = None;
        self.after_eq = false;
        self.eq_expr.clear();
        self.error = None;
    }

    pub fn clear_entry(&mut self) {
        if self.error.is_some() || self.after_eq {
            self.clear();
            return;
        }
        self.value = BigRat::zero();
        self.entry = Some("0".into());
        self.cur_text = None;
        self.has_operand = true;
    }

    pub fn display(&self) -> String {
        if let Some(ref err) = self.error {
            return err.clone();
        }
        if let Some(ref e) = self.entry {
            return entry_text(e);
        }
        fmt_number(&self.value, MAX_DIGITS, true)
    }

    pub fn expression(&self) -> String {
        if self.after_eq {
            return self.eq_expr.clone();
        }
        let mut p = self.parts.clone();
        if let Some(ref ct) = self.cur_text {
            p.push(ct.clone());
        }
        let mut out = p.join(" ");
        if !self.parts.is_empty() && self.cur_text.is_none() {
            out.push(' ');
        }
        out
    }

    fn fail(&mut self, msg: &str, expr: Option<String>) {
        self.error = Some(msg.to_string());
        self.entry = None;
        self.value = BigRat::zero();
        if let Some(ex) = expr {
            self.eq_expr = ex;
            self.after_eq = true;
        }
    }

    fn start_entry(&mut self) {
        if self.error.is_some() {
            self.clear();
        }
        if self.after_eq {
            let keep = (self.last_op.clone(), self.last_operand.clone());
            self.clear();
            self.last_op = keep.0;
            self.last_operand = keep.1;
        }
        if self.entry.is_none() || self.cur_text.is_some() {
            self.entry = Some("0".into());
            self.cur_text = None;
        }
        self.has_operand = true;
    }

    pub fn digit(&mut self, d: char) {
        if !d.is_ascii_digit() {
            return;
        }
        if self.error.is_some() || self.after_eq || self.entry.is_none() || self.cur_text.is_some() {
            self.start_entry();
        }
        let e = self.entry.clone().unwrap_or_else(|| "0".into());
        let (neg, body) = match e.strip_prefix('-') {
            Some(b) => (true, b),
            None => (false, e.as_str()),
        };
        let ndig = if body.starts_with('0') {
            body.trim_start_matches(['0', '.'])
                .chars()
                .filter(|c| c.is_ascii_digit())
                .count()
        } else {
            body.chars().filter(|c| c.is_ascii_digit()).count()
        };
        let new_body = if body == "0" {
            d.to_string()
        } else {
            if ndig >= MAX_DIGITS {
                return;
            }
            format!("{body}{d}")
        };
        let full = if neg { format!("-{new_body}") } else { new_body };
        self.value = BigRat::parse_decimal(&full).unwrap_or_else(BigRat::zero);
        self.entry = Some(full);
    }

    pub fn point(&mut self) {
        if self.error.is_some() || self.after_eq || self.entry.is_none() || self.cur_text.is_some() {
            self.start_entry();
        }
        if let Some(ref mut e) = self.entry {
            if !e.contains('.') {
                e.push('.');
            }
        }
    }

    pub fn backspace(&mut self) {
        if self.error.is_some() {
            self.clear();
            return;
        }
        if self.after_eq {
            self.eq_expr.clear();
            return;
        }
        let Some(ref e) = self.entry else {
            return;
        };
        let mut s = e.clone();
        s.pop();
        if s.is_empty() || s == "-" || s == "-0" {
            s = "0".into();
        }
        self.value = BigRat::parse_decimal(&s).unwrap_or_else(BigRat::zero);
        self.entry = Some(s);
    }

    pub fn negate(&mut self) {
        if self.error.is_some() {
            return;
        }
        if !self.after_eq {
            if let Some(e) = self.entry.clone() {
                let next = if let Some(rest) = e.strip_prefix('-') {
                    rest.to_string()
                } else if e != "0" {
                    format!("-{e}")
                } else {
                    e
                };
                self.value = BigRat::parse_decimal(&next).unwrap_or_else(BigRat::zero);
                self.entry = Some(next);
                return;
            }
        }
        self.apply_unary("negate");
    }

    pub fn apply_unary(&mut self, kind: &str) {
        if self.error.is_some() {
            return;
        }
        let x = self.value.clone();
        let operand = self
            .cur_text
            .clone()
            .unwrap_or_else(|| fmt_number(&x, MAX_DIGITS, false));
        if self.after_eq {
            self.after_eq = false;
            self.parts.clear();
            self.left = None;
            self.op = None;
        }
        let text = match kind {
            "sqrt" => format!("√({operand})"),
            "sqr" => format!("sqr({operand})"),
            "recip" => format!("1/({operand})"),
            "negate" => format!("negate({operand})"),
            _ => operand,
        };
        match std_unary(kind, &x) {
            Ok(r) => {
                self.value = r;
                self.entry = None;
                self.cur_text = Some(text);
                self.has_operand = true;
            }
            Err(e) => {
                let prefix = self.parts.join(" ");
                let ex = if prefix.is_empty() {
                    text
                } else {
                    format!("{prefix} {text}")
                };
                self.fail(e.0, Some(ex));
            }
        }
    }

    pub fn percent(&mut self) {
        if self.error.is_some() {
            return;
        }
        if self.after_eq {
            self.after_eq = false;
            self.parts.clear();
            self.op = None;
        }
        let hundred = BigRat::from_i64(100);
        let raw = match self.op.as_deref() {
            Some("+" | "-") => {
                let left = self.left.clone().unwrap_or_else(BigRat::zero);
                left.mul(&self.value).div(&hundred)
            }
            Some("*" | "/") => self.value.div(&hundred),
            _ => Ok(BigRat::zero()),
        };
        match raw.and_then(|r| r.check()) {
            Ok(r) => {
                self.cur_text = Some(fmt_number(&r, MAX_DIGITS, false));
                self.value = r;
                self.entry = None;
                self.has_operand = true;
            }
            Err(e) => self.fail(e.0, None),
        }
    }

    pub fn operator(&mut self, op: &str) {
        if self.error.is_some() {
            return;
        }
        let sym = op_symbol(op).to_string();
        if self.after_eq {
            self.after_eq = false;
            self.left = Some(self.value.clone());
            self.parts = vec![fmt_number(&self.value, MAX_DIGITS, false), sym];
        } else if self.op.is_some() && !self.has_operand {
            if let Some(last) = self.parts.last_mut() {
                *last = sym;
            }
        } else {
            let operand = self
                .cur_text
                .clone()
                .unwrap_or_else(|| fmt_number(&self.value, MAX_DIGITS, false));
            if let Some(ref cur_op) = self.op.clone() {
                let left = self.left.clone().unwrap_or_else(BigRat::zero);
                match std_binary(&left, cur_op, &self.value) {
                    Ok(r) => {
                        self.left = Some(r.clone());
                        self.value = r;
                    }
                    Err(e) => {
                        let mut p = self.parts.clone();
                        p.push(operand);
                        self.fail(e.0, Some(p.join(" ")));
                        return;
                    }
                }
            } else {
                self.left = Some(self.value.clone());
            }
            self.parts.push(operand);
            self.parts.push(sym);
        }
        self.op = Some(op.to_string());
        self.entry = None;
        self.cur_text = None;
        self.has_operand = false;
    }

    pub fn equals(&mut self) {
        if self.error.is_some() {
            self.clear();
            return;
        }
        let (r, expr) = if let Some(ref op) = self.op.clone() {
            let right = self.value.clone();
            let rtext = self
                .cur_text
                .clone()
                .unwrap_or_else(|| fmt_number(&right, MAX_DIGITS, false));
            let mut p = self.parts.clone();
            p.push(rtext);
            let expr = format!("{} =", p.join(" "));
            let left = self.left.clone().unwrap_or_else(BigRat::zero);
            match std_binary(&left, op, &right) {
                Ok(res) => {
                    self.last_op = Some(op.clone());
                    self.last_operand = Some(right);
                    (res, expr)
                }
                Err(e) => {
                    self.fail(e.0, Some(expr));
                    self.parts.clear();
                    self.op = None;
                    return;
                }
            }
        } else if let (Some(ref lop), Some(ref lrand)) =
            (self.last_op.clone(), self.last_operand.clone())
        {
            let left = self.value.clone();
            let ltext = if !self.after_eq {
                self.cur_text
                    .clone()
                    .unwrap_or_else(|| fmt_number(&left, MAX_DIGITS, false))
            } else {
                fmt_number(&left, MAX_DIGITS, false)
            };
            let expr = format!(
                "{ltext} {} {} =",
                op_symbol(lop),
                fmt_number(lrand, MAX_DIGITS, false)
            );
            match std_binary(&left, lop, lrand) {
                Ok(res) => (res, expr),
                Err(e) => {
                    self.fail(e.0, Some(expr));
                    return;
                }
            }
        } else {
            let text = self
                .cur_text
                .clone()
                .unwrap_or_else(|| fmt_number(&self.value, MAX_DIGITS, false));
            let expr = format!("{text} =");
            if self.cur_text.is_none() {
                self.eq_expr = expr;
                self.after_eq = true;
                self.entry = None;
                self.parts.clear();
                return;
            }
            (self.value.clone(), expr)
        };
        let res_str = fmt_number(&r, MAX_DIGITS, true);
        self.history.add(expr.clone(), res_str, r.clone());
        self.value = r;
        self.entry = None;
        self.cur_text = None;
        self.parts.clear();
        self.op = None;
        self.left = None;
        self.eq_expr = expr;
        self.after_eq = true;
        self.has_operand = true;
    }

    pub fn set_value(&mut self, v: BigRat, expr: Option<String>) {
        if self.error.is_some() {
            self.clear();
        }
        if let Some(ex) = expr {
            let keep = (self.last_op.clone(), self.last_operand.clone());
            self.clear();
            self.last_op = keep.0;
            self.last_operand = keep.1;
            self.value = v;
            self.entry = None;
            self.eq_expr = ex;
            self.after_eq = true;
            return;
        }
        if self.after_eq {
            let keep = (self.last_op.clone(), self.last_operand.clone());
            self.clear();
            self.last_op = keep.0;
            self.last_operand = keep.1;
        }
        self.value = v;
        self.entry = None;
        self.cur_text = None;
        self.has_operand = true;
    }

    pub fn mem_store(&mut self) {
        if self.error.is_none() {
            self.memory.store(self.value.clone());
            self.entry = None;
        }
    }

    pub fn mem_add(&mut self, sign: i32, index: usize) {
        if self.error.is_none() {
            self.memory.add(&self.value, index, sign);
            self.entry = None;
        }
    }

    pub fn mem_recall(&mut self, index: usize) {
        if let Some(v) = self.memory.recall(index) {
            self.set_value(v, None);
        }
    }

    pub fn copy_text(&self) -> String {
        if let Some(ref e) = self.error {
            return e.clone();
        }
        if let Some(ref e) = self.entry {
            return e.clone();
        }
        fmt_number(&self.value, MAX_DIGITS, false)
    }
}

// ===========================================================================
// Scientific Calculator (precedence + parentheses + 32-digit precision)
// ===========================================================================

fn sci_prec(op: &str) -> u8 {
    match op {
        "+" | "-" => 0,
        "*" | "/" | "MOD" => 1,
        "POW" | "ROOT" | "LOGB" => 2,
        _ => 0,
    }
}

fn sci_symbol(op: &str) -> &'static str {
    match op {
        "+" => "+",
        "-" => MINUS_SIGN,
        "*" => TIMES_SIGN,
        "/" => DIVIDE_SIGN,
        "MOD" => "Mod",
        "POW" => "^",
        "ROOT" => "yroot",
        "LOGB" => "log base",
        _ => "",
    }
}

pub fn sci_unary_text(name: &str, operand: &str, angle: &str) -> String {
    let am = match angle {
        "RAD" => "ᵣ",
        "GRAD" => "g",
        _ => "₀",
    };
    match name {
        "sqr" => format!("sqr({operand})"),
        "cube" => format!("cube({operand})"),
        "sqrt" => format!("√({operand})"),
        "cbrt" => format!("cuberoot({operand})"),
        "recip" => format!("1/({operand})"),
        "abs" => format!("abs({operand})"),
        "fact" => format!("fact({operand})"),
        "exp10" => format!("10^({operand})"),
        "pow2" => format!("2^({operand})"),
        "log" => format!("log({operand})"),
        "ln" => format!("ln({operand})"),
        "powe" => format!("e^({operand})"),
        "negate" => format!("negate({operand})"),
        "floor" => format!("floor({operand})"),
        "ceil" => format!("ceil({operand})"),
        "dms" => format!("dms({operand})"),
        "degrees" => format!("degrees({operand})"),
        "sin" | "cos" | "tan" | "sec" | "csc" | "cot" => format!("{name}{am}({operand})"),
        "asin" | "acos" | "atan" | "asec" | "acsc" | "acot" => {
            format!("{}⁻¹{am}({operand})", &name[1..])
        }
        "sinh" | "cosh" | "tanh" | "sech" | "csch" | "coth" => format!("{name}({operand})"),
        "asinh" | "acosh" | "atanh" | "asech" | "acsch" | "acoth" => {
            format!("{}⁻¹({operand})", &name[1..])
        }
        _ => format!("{name}({operand})"),
    }
}

pub fn sci_entry_value_text(entry: &str) -> String {
    let mut t = entry.to_string();
    if t.ends_with("e+") || t.ends_with("e-") {
        t.push('0');
    }
    if let Some((m, _)) = t.split_once('e') {
        if !m.contains('.') {
            return t.replacen('e', ".e", 1);
        }
    }
    t
}

fn sci_entry_value(entry: &str) -> Result<BigRat, CalcError> {
    let mut t = entry.to_string();
    if t.ends_with("e+") || t.ends_with("e-") {
        t.push('0');
    }
    if t.ends_with('.') {
        t.pop();
    }
    t = t.replace(".e", "e");
    let v = BigRat::parse_decimal(&t).ok_or(CalcError(ERR_OVERFLOW))?;
    v.check()
}

pub struct ScientificCalc {
    pub angle: String,
    pub fe: bool,
    pub memory: Memory,
    pub history: History,
    pub value: BigRat,
    pub entry: Option<String>,
    pub cur_text: Option<String>,
    pub has_operand: bool,
    pub frames: Vec<(Vec<BigRat>, Vec<String>)>,
    pub active: bool,
    pub parts: Vec<String>,
    pub last_op: Option<String>,
    pub last_operand: Option<BigRat>,
    pub after_eq: bool,
    pub eq_expr: String,
    pub error: Option<String>,
}

impl Default for ScientificCalc {
    fn default() -> Self {
        Self::new()
    }
}

impl ScientificCalc {
    pub fn new() -> Self {
        let mut s = Self {
            angle: "DEG".into(),
            fe: false,
            memory: Memory::default(),
            history: History::default(),
            value: BigRat::zero(),
            entry: Some("0".into()),
            cur_text: None,
            has_operand: true,
            frames: vec![(Vec::new(), Vec::new())],
            active: false,
            parts: Vec::new(),
            last_op: None,
            last_operand: None,
            after_eq: false,
            eq_expr: String::new(),
            error: None,
        };
        s.clear();
        s
    }

    pub fn clear(&mut self) {
        self.value = BigRat::zero();
        self.entry = Some("0".into());
        self.cur_text = None;
        self.has_operand = true;
        self.frames = vec![(Vec::new(), Vec::new())];
        self.active = false;
        self.parts.clear();
        self.last_op = None;
        self.last_operand = None;
        self.after_eq = false;
        self.eq_expr.clear();
        self.error = None;
    }

    pub fn clear_entry(&mut self) {
        if self.error.is_some() || self.after_eq {
            self.clear();
            return;
        }
        self.value = BigRat::zero();
        self.entry = Some("0".into());
        self.cur_text = None;
        self.has_operand = true;
    }

    pub fn entering(&self) -> bool {
        matches!(&self.entry, Some(e) if e != "0") && !self.after_eq && self.error.is_none()
    }

    pub fn open_parens(&self) -> usize {
        self.frames.len().saturating_sub(1)
    }

    pub fn display(&self) -> String {
        if let Some(ref e) = self.error {
            return e.clone();
        }
        if let Some(ref e) = self.entry {
            if !self.after_eq && self.cur_text.is_none() {
                return entry_text(e);
            }
        }
        fmt_sci_number(&self.value, self.fe)
    }

    pub fn expression(&self) -> String {
        if self.after_eq || self.error.is_some() {
            return self.eq_expr.clone();
        }
        let mut p = self.parts.clone();
        if let Some(ref ct) = self.cur_text {
            p.push(ct.clone());
        }
        let mut t = p.join(" ");
        if !self.parts.is_empty()
            && self.cur_text.is_none()
            && self.parts.last().map(|s| s.as_str()) != Some("(")
        {
            t.push(' ');
        }
        t.replace("( ", "(")
    }

    fn num_str(&self, v: &BigRat) -> String {
        fmt_sci_number(v, self.fe).replace(',', "")
    }

    fn operand_text(&self) -> String {
        if let Some(ref ct) = self.cur_text {
            return ct.clone();
        }
        if let Some(ref e) = self.entry {
            if e.contains('e') && !self.after_eq {
                return sci_entry_value_text(e);
            }
        }
        self.num_str(&self.value)
    }

    fn fail(&mut self, msg: &str, expr: Option<String>) {
        self.error = Some(msg.to_string());
        self.entry = None;
        self.value = BigRat::zero();
        self.eq_expr = expr.unwrap_or_else(|| self.expression());
        self.frames = vec![(Vec::new(), Vec::new())];
        self.parts.clear();
        self.after_eq = false;
    }

    fn fresh(&mut self) {
        if self.error.is_some() {
            self.clear();
        } else if self.after_eq {
            let keep = (self.last_op.clone(), self.last_operand.clone());
            self.clear();
            self.last_op = keep.0;
            self.last_operand = keep.1;
        }
    }

    fn take_entry(&mut self) {
        if let Some(ref e) = self.entry.clone() {
            match sci_entry_value(e) {
                Ok(v) => {
                    self.value = v;
                    self.has_operand = true;
                }
                Err(err) => self.fail(err.0, None),
            }
        }
    }

    pub fn digit(&mut self, d: char) {
        if !d.is_ascii_digit() {
            return;
        }
        self.fresh();
        if self.entry.is_none() || self.cur_text.is_some() {
            self.entry = Some("0".into());
            self.cur_text = None;
        }
        let e = self.entry.clone().unwrap_or_else(|| "0".into());
        let next = if let Some((mant, ex)) = e.split_once('e') {
            let (sign, digits) = if let Some(rest) = ex.strip_prefix('+') {
                ("+", rest)
            } else if let Some(rest) = ex.strip_prefix('-') {
                ("-", rest)
            } else {
                ("+", ex)
            };
            if digits.trim_start_matches('0').len() >= 4 && digits != "0" {
                return;
            }
            let nd = if digits.is_empty() || digits == "0" {
                d.to_string()
            } else {
                format!("{digits}{d}")
            };
            format!("{mant}e{sign}{nd}")
        } else {
            let (neg, body) = match e.strip_prefix('-') {
                Some(b) => (true, b),
                None => (false, e.as_str()),
            };
            let nd = if body.starts_with('0') {
                body.trim_start_matches(['0', '.'])
                    .chars()
                    .filter(|c| c.is_ascii_digit())
                    .count()
            } else {
                body.chars().filter(|c| c.is_ascii_digit()).count()
            };
            let new_body = if body == "0" {
                d.to_string()
            } else if nd >= SCI_DIGITS {
                return;
            } else {
                format!("{body}{d}")
            };
            if neg { format!("-{new_body}") } else { new_body }
        };
        self.entry = Some(next);
        self.take_entry();
    }

    pub fn point(&mut self) {
        self.fresh();
        if self.entry.is_none() || self.cur_text.is_some() {
            self.entry = Some("0".into());
            self.cur_text = None;
        }
        if let Some(ref mut e) = self.entry {
            if !e.contains('.') && !e.contains('e') {
                e.push('.');
            }
        }
        self.has_operand = true;
    }

    pub fn exp_key(&mut self) {
        if self.error.is_some() {
            return;
        }
        self.fresh();
        if self.entry.is_none() || self.cur_text.is_some() {
            let t = self.num_str(&self.value);
            self.entry = Some(if t.contains('e') { "0".into() } else { t });
            self.cur_text = None;
        }
        if let Some(ref mut e) = self.entry {
            if !e.contains('e') {
                if !e.contains('.') {
                    e.push('.');
                }
                e.push_str("e+0");
            }
        }
        self.take_entry();
    }

    pub fn backspace(&mut self) {
        if self.error.is_some() {
            self.clear();
            return;
        }
        if self.after_eq {
            self.eq_expr.clear();
            return;
        }
        if self.cur_text.is_some() {
            return;
        }
        let Some(mut e) = self.entry.clone() else {
            return;
        };
        e.pop();
        if e.ends_with("e+") || e.ends_with("e-") {
            e.truncate(e.len() - 2);
        }
        if e.is_empty() || e == "-" || e == "-0" {
            e = "0".into();
        }
        self.entry = Some(e);
        self.take_entry();
    }

    pub fn negate(&mut self) {
        if self.error.is_some() {
            return;
        }
        if !self.after_eq && self.cur_text.is_none() {
            if let Some(e) = self.entry.clone() {
                let next = if let Some((mant, ex)) = e.split_once('e') {
                    let (flipped, rest) = if let Some(r) = ex.strip_prefix('+') {
                        ("-", r)
                    } else if let Some(r) = ex.strip_prefix('-') {
                        ("+", r)
                    } else {
                        ("-", ex)
                    };
                    format!("{mant}e{flipped}{rest}")
                } else if let Some(rest) = e.strip_prefix('-') {
                    rest.to_string()
                } else if e != "0" {
                    format!("-{e}")
                } else {
                    e
                };
                self.entry = Some(next);
                self.take_entry();
                return;
            }
        }
        self.apply("negate");
    }

    pub fn constant(&mut self, name: &str) {
        if self.error.is_some() {
            self.clear();
        }
        self.fresh();
        self.value = match name {
            "pi" => pi_frac(),
            "e" => bigmath::e_frac(),
            "rand" => bigmath::sci_rand(),
            _ => BigRat::zero(),
        };
        self.entry = None;
        self.cur_text = None;
        self.has_operand = true;
    }

    pub fn set_value(&mut self, v: BigRat, expr: Option<String>) {
        if self.error.is_some() {
            self.clear();
        }
        if let Some(ex) = expr {
            let keep = (self.last_op.clone(), self.last_operand.clone());
            self.clear();
            self.last_op = keep.0;
            self.last_operand = keep.1;
            self.value = v;
            self.entry = None;
            self.eq_expr = ex;
            self.after_eq = true;
            return;
        }
        self.fresh();
        self.value = v;
        self.entry = None;
        self.cur_text = None;
        self.has_operand = true;
    }

    pub fn apply(&mut self, name: &str) {
        if self.error.is_some() {
            return;
        }
        let operand = self.operand_text();
        if self.after_eq {
            self.after_eq = false;
            self.parts.clear();
            self.frames = vec![(Vec::new(), Vec::new())];
        }
        let text = sci_unary_text(name, &operand, &self.angle);
        match sci_unary(name, &self.value, &self.angle) {
            Ok(v) => {
                self.value = v;
                self.entry = None;
                self.cur_text = Some(text);
                self.has_operand = true;
            }
            Err(err) => {
                let mut p = self.parts.clone();
                p.push(text);
                self.fail(err.0, Some(p.join(" ")));
            }
        }
    }

    fn reduce_frame(
        vals: &mut Vec<BigRat>,
        ops: &mut Vec<String>,
        min_prec: i8,
        last_op: &mut Option<String>,
        last_operand: &mut Option<BigRat>,
    ) -> Result<(), CalcError> {
        while let Some(top) = ops.last() {
            if (sci_prec(top) as i8) < min_prec || vals.len() < 2 {
                break;
            }
            let Some(op) = ops.pop() else { break };
            let (Some(b), Some(a)) = (vals.pop(), vals.pop()) else {
                break;
            };
            let r = sci_binary(&a, &op, &b)?;
            *last_op = Some(op);
            *last_operand = Some(b);
            vals.push(r);
        }
        Ok(())
    }

    pub fn operator(&mut self, op: &str) {
        if self.error.is_some() {
            return;
        }
        if self.frames.is_empty() {
            self.frames.push((Vec::new(), Vec::new()));
        }
        let sym = sci_symbol(op).to_string();
        if self.after_eq {
            self.after_eq = false;
            self.frames = vec![(vec![self.value.clone()], vec![op.to_string()])];
            self.parts = vec![self.num_str(&self.value), sym];
            self.active = true;
        } else {
            let replace_op = self.frames.last().is_some_and(|(vals, ops)| {
                !ops.is_empty() && !self.has_operand && vals.len() == ops.len()
            });
            if replace_op {
                if let Some((_, ops)) = self.frames.last_mut() {
                    if let Some(last_op) = ops.last_mut() {
                        *last_op = op.to_string();
                    }
                }
                if let Some(last) = self.parts.last_mut() {
                    *last = sym;
                }
            } else {
                let operand = self.operand_text();
                let mut lop = self.last_op.clone();
                let mut lrand = self.last_operand.clone();
                let res = if let Some((vals, ops)) = self.frames.last_mut() {
                    vals.push(self.value.clone());
                    Self::reduce_frame(vals, ops, sci_prec(op) as i8, &mut lop, &mut lrand)
                } else {
                    Ok(())
                };
                self.last_op = lop;
                self.last_operand = lrand;
                if let Err(err) = res {
                    let mut p = self.parts.clone();
                    p.push(operand);
                    p.push(sym);
                    self.fail(err.0, Some(p.join(" ")));
                    return;
                }
                if let Some((vals, ops)) = self.frames.last_mut() {
                    ops.push(op.to_string());
                    if let Some(v) = vals.last() {
                        self.value = v.clone();
                    }
                }
                self.parts.push(operand);
                self.parts.push(sym);
                self.active = true;
            }
        }
        self.entry = None;
        self.cur_text = None;
        self.has_operand = false;
    }

    pub fn open_paren(&mut self) {
        if self.error.is_some() {
            return;
        }
        if self.after_eq {
            self.clear();
        }
        if self.frames.len() > MAX_PAREN_DEPTH {
            return;
        }
        self.frames.push((Vec::new(), Vec::new()));
        self.parts.push("(".into());
        self.active = true;
        self.value = BigRat::zero();
        self.entry = Some("0".into());
        self.cur_text = None;
        self.has_operand = true;
    }

    pub fn close_paren(&mut self) {
        if self.error.is_some() || self.frames.len() < 2 {
            return;
        }
        let operand = self.operand_text();
        let mut lop = self.last_op.clone();
        let mut lrand = self.last_operand.clone();
        let res = if let Some((vals, ops)) = self.frames.last_mut() {
            vals.push(self.value.clone());
            Self::reduce_frame(vals, ops, -1, &mut lop, &mut lrand)
        } else {
            Ok(())
        };
        self.last_op = lop;
        self.last_operand = lrand;
        if let Err(err) = res {
            let mut p = self.parts.clone();
            p.push(operand);
            p.push(")".into());
            self.fail(err.0, Some(p.join(" ")));
            return;
        }
        let Some((vals, _)) = self.frames.pop() else {
            return;
        };
        let mut inner = Vec::new();
        let mut depth = 0usize;
        for i in (0..self.parts.len()).rev() {
            if self.parts[i] == ")" {
                depth += 1;
            } else if self.parts[i] == "(" {
                if depth == 0 {
                    inner = self.parts.split_off(i);
                    break;
                }
                depth -= 1;
            }
        }
        self.value = vals.last().cloned().unwrap_or_else(BigRat::zero);
        self.entry = None;
        let mut group: Vec<String> = inner.into_iter().skip(1).collect();
        group.push(operand);
        self.cur_text = Some(format!("({})", group.join(" ")));
        self.has_operand = true;
    }

    pub fn equals(&mut self) {
        if self.error.is_some() {
            self.clear();
            return;
        }
        if self.frames.is_empty() {
            self.frames.push((Vec::new(), Vec::new()));
        }
        let has_ops = self.active;
        let had_cur_text = self.cur_text.is_some();
        let (r, expr) = if has_ops {
            while self.frames.len() > 1 {
                self.close_paren();
                if self.error.is_some() {
                    return;
                }
            }
            let operand = self.operand_text();
            let mut p = self.parts.clone();
            p.push(operand);
            let expr = format!("{} =", p.join(" "));
            let mut lop = self.last_op.clone();
            let mut lrand = self.last_operand.clone();
            let res = {
                let (vals, ops) = &mut self.frames[0];
                vals.push(self.value.clone());
                Self::reduce_frame(vals, ops, -1, &mut lop, &mut lrand)
            };
            self.last_op = lop;
            self.last_operand = lrand;
            if let Err(err) = res {
                self.fail(err.0, Some(expr));
                return;
            }
            (self.frames[0].0.last().cloned().unwrap_or_else(BigRat::zero), expr)
        } else if let (Some(ref lop), Some(ref lrand)) =
            (self.last_op.clone(), self.last_operand.clone())
        {
            let left = self.value.clone();
            let expr = format!(
                "{} {} {} =",
                self.num_str(&left),
                sci_symbol(lop),
                self.num_str(lrand)
            );
            match sci_binary(&left, lop, lrand) {
                Ok(res) => (res, expr),
                Err(err) => {
                    self.fail(err.0, Some(expr));
                    return;
                }
            }
        } else {
            let text = self.operand_text();
            (self.value.clone(), format!("{text} ="))
        };
        if has_ops || self.last_op.is_some() || had_cur_text {
            self.history
                .add(expr.clone(), fmt_sci_number(&r, self.fe), r.clone());
        }
        self.value = r;
        self.frames = vec![(Vec::new(), Vec::new())];
        self.parts.clear();
        self.active = false;
        self.entry = None;
        self.cur_text = None;
        self.eq_expr = expr;
        self.after_eq = true;
    }

    pub fn mem_store(&mut self) {
        if self.error.is_none() {
            self.memory.store(self.value.clone());
            self.entry = None;
            self.cur_text = None;
        }
    }

    pub fn mem_add(&mut self, sign: i32, index: usize) {
        if self.error.is_none() {
            self.memory.add(&self.value, index, sign);
            self.entry = None;
            self.cur_text = None;
        }
    }

    pub fn mem_recall(&mut self, index: usize) {
        if let Some(v) = self.memory.recall(index) {
            self.set_value(v, None);
        }
    }

    pub fn copy_text(&self) -> String {
        if let Some(ref e) = self.error {
            return e.clone();
        }
        if let Some(ref e) = self.entry {
            if self.cur_text.is_none() && !self.after_eq {
                return if e.contains('e') {
                    sci_entry_value_text(e)
                } else {
                    e.clone()
                };
            }
        }
        fmt_sci_number(&self.value, self.fe).replace(',', "")
    }
}

// ===========================================================================
// Programmer Calculator (64/32/16/8-bit signed two's complement)
// ===========================================================================

pub fn word_bits(word: &str) -> u32 {
    match word {
        "DWORD" => 32,
        "WORD" => 16,
        "BYTE" => 8,
        _ => 64,
    }
}

pub fn base_radix(base: &str) -> u32 {
    match base {
        "HEX" => 16,
        "OCT" => 8,
        "BIN" => 2,
        _ => 10,
    }
}

pub fn wrap_bits(v: i128, bits: u32) -> i128 {
    let mask = (1u128 << bits) - 1;
    let u = (v as u128) & mask;
    let sign_bit = 1u128 << (bits - 1);
    if (u & sign_bit) != 0 {
        (u as i128) - (1i128 << bits)
    } else {
        u as i128
    }
}

pub fn to_unsigned(v: i128, bits: u32) -> u64 {
    let mask = if bits == 64 {
        u64::MAX
    } else {
        (1u64 << bits) - 1
    };
    (v as u64) & mask
}

pub fn fmt_base(v: i128, radix: u32, bits: u32, group: bool) -> String {
    if radix == 10 {
        let s = v.to_string();
        if !group {
            return s;
        }
        return if let Some(rest) = s.strip_prefix('-') {
            format!("-{}", group_int(rest, ",", 3))
        } else {
            group_int(&s, ",", 3)
        };
    }
    let u = to_unsigned(v, bits);
    match radix {
        16 => {
            let s = format!("{u:X}");
            if group { group_int(&s, " ", 4) } else { s }
        }
        8 => {
            let s = format!("{u:o}");
            if group { group_int(&s, " ", 3) } else { s }
        }
        _ => {
            let s = format!("{u:b}");
            if group { group_int(&s, " ", 4) } else { s }
        }
    }
}

fn prog_prec(op: &str) -> u8 {
    match op {
        "OR" | "XOR" | "NOR" => 0,
        "AND" | "NAND" => 1,
        "+" | "-" => 2,
        "LSH" | "RSH" | "MOD" | "*" | "/" => 3,
        _ => 0,
    }
}

fn prog_symbol(op: &str) -> &'static str {
    match op {
        "+" => "+",
        "-" => MINUS_SIGN,
        "*" => TIMES_SIGN,
        "/" => DIVIDE_SIGN,
        "MOD" => "Mod",
        "AND" => "AND",
        "OR" => "OR",
        "XOR" => "XOR",
        "NAND" => "NAND",
        "NOR" => "NOR",
        "LSH" => "Lsh",
        "RSH" => "Rsh",
        _ => "",
    }
}

pub fn prog_binary(a: i128, op: &str, b: i128, bits: u32, shift_mode: &str) -> Result<i128, CalcError> {
    let r = match op {
        "+" => a.wrapping_add(b),
        "-" => a.wrapping_sub(b),
        "*" => a.wrapping_mul(b),
        "/" | "MOD" => {
            if b == 0 {
                return Err(CalcError(ERR_DIV0));
            }
            let mut q = (a.unsigned_abs() / b.unsigned_abs()) as i128;
            if (a < 0) != (b < 0) {
                q = -q;
            }
            if op == "/" { q } else { a.wrapping_sub(b.wrapping_mul(q)) }
        }
        "AND" => a & b,
        "OR" => a | b,
        "XOR" => a ^ b,
        "NAND" => !(a & b),
        "NOR" => !(a | b),
        "LSH" | "RSH" => {
            let n = to_unsigned(b, bits);
            if op == "LSH" {
                if n >= bits as u64 { 0 } else { a.wrapping_shl(n as u32) }
            } else if shift_mode == "logical" {
                if n >= bits as u64 {
                    0
                } else {
                    (to_unsigned(a, bits) >> (n as u32)) as i128
                }
            } else if n >= bits as u64 {
                if a < 0 { -1 } else { 0 }
            } else {
                a >> (n as u32)
            }
        }
        _ => return Err(CalcError(ERR_INVALID)),
    };
    Ok(wrap_bits(r, bits))
}

pub struct ProgrammerCalc {
    pub word: String,
    pub base: String,
    pub shift_mode: String,
    pub carry: u64,
    pub memory: Memory,
    pub history: History,
    pub value: i128,
    pub entry: Option<String>,
    pub cur_text: Option<String>,
    pub has_operand: bool,
    pub frames: Vec<(Vec<i128>, Vec<String>)>,
    pub active: bool,
    pub parts: Vec<String>,
    pub last_op: Option<String>,
    pub last_operand: Option<i128>,
    pub after_eq: bool,
    pub eq_expr: String,
    pub error: Option<String>,
}

impl Default for ProgrammerCalc {
    fn default() -> Self {
        Self::new()
    }
}

impl ProgrammerCalc {
    pub fn new() -> Self {
        let mut s = Self {
            word: "QWORD".into(),
            base: "DEC".into(),
            shift_mode: "arithmetic".into(),
            carry: 0,
            memory: Memory::default(),
            history: History::default(),
            value: 0,
            entry: Some("0".into()),
            cur_text: None,
            has_operand: true,
            frames: vec![(Vec::new(), Vec::new())],
            active: false,
            parts: Vec::new(),
            last_op: None,
            last_operand: None,
            after_eq: false,
            eq_expr: String::new(),
            error: None,
        };
        s.clear();
        s
    }

    pub fn bits(&self) -> u32 {
        word_bits(&self.word)
    }

    pub fn radix(&self) -> u32 {
        base_radix(&self.base)
    }

    pub fn clear(&mut self) {
        self.value = 0;
        self.entry = Some("0".into());
        self.cur_text = None;
        self.has_operand = true;
        self.frames = vec![(Vec::new(), Vec::new())];
        self.active = false;
        self.parts.clear();
        self.last_op = None;
        self.last_operand = None;
        self.after_eq = false;
        self.eq_expr.clear();
        self.error = None;
        self.carry = 0;
    }

    pub fn clear_entry(&mut self) {
        if self.error.is_some() || self.after_eq {
            self.clear();
            return;
        }
        self.value = 0;
        self.entry = Some("0".into());
        self.cur_text = None;
        self.has_operand = true;
    }

    pub fn entering(&self) -> bool {
        matches!(&self.entry, Some(e) if e != "0") && !self.after_eq
    }

    pub fn open_parens(&self) -> usize {
        self.frames.len().saturating_sub(1)
    }

    pub fn display(&self) -> String {
        if let Some(ref e) = self.error {
            return e.clone();
        }
        fmt_base(self.value, self.radix(), self.bits(), true)
    }

    pub fn in_base(&self, base: &str) -> String {
        fmt_base(self.value, base_radix(base), self.bits(), true)
    }

    pub fn expression(&self) -> String {
        if self.after_eq {
            return self.eq_expr.clone();
        }
        let mut p = self.parts.clone();
        if let Some(ref ct) = self.cur_text {
            p.push(ct.clone());
        }
        let mut t = p.join(" ");
        if !self.parts.is_empty()
            && self.cur_text.is_none()
            && self.parts.last().map(|s| s.as_str()) != Some("(")
        {
            t.push(' ');
        }
        t.replace("( ", "(")
    }

    fn num_str(&self, v: i128) -> String {
        fmt_base(v, self.radix(), self.bits(), false)
    }

    fn fail(&mut self, msg: &str, expr: Option<String>) {
        self.error = Some(msg.to_string());
        self.entry = None;
        self.value = 0;
        if let Some(ex) = expr {
            self.eq_expr = ex;
            self.after_eq = true;
        }
    }

    pub fn digit_allowed(&self, d: char) -> bool {
        d.to_digit(16).is_some_and(|v| v < self.radix())
    }

    pub fn digit(&mut self, d: char) -> bool {
        let d = d.to_ascii_uppercase();
        if !self.digit_allowed(d) {
            return false;
        }
        if self.error.is_some() || self.after_eq {
            self.clear();
        }
        if self.entry.is_none() || self.cur_text.is_some() {
            self.entry = Some("0".into());
            self.cur_text = None;
        }
        let e = self.entry.clone().unwrap_or_else(|| "0".into());
        let (neg, body) = match e.strip_prefix('-') {
            Some(b) => (true, b),
            None => (false, e.as_str()),
        };
        let new_body = if body == "0" {
            d.to_string()
        } else {
            format!("{body}{d}")
        };
        let Ok(n) = u128::from_str_radix(&new_body, self.radix()) else {
            return false;
        };
        let bits = self.bits();
        let v = if self.base == "DEC" {
            let max_pos = (1u128 << (bits - 1)) - 1 + if neg { 1 } else { 0 };
            if n > max_pos {
                return false;
            }
            if neg { -(n as i128) } else { n as i128 }
        } else {
            if (n >> bits) != 0 {
                return false;
            }
            wrap_bits(n as i128, bits)
        };
        self.entry = Some(if neg { format!("-{new_body}") } else { new_body });
        self.value = v;
        self.has_operand = true;
        true
    }

    pub fn backspace(&mut self) {
        if self.error.is_some() {
            self.clear();
            return;
        }
        if self.after_eq {
            self.eq_expr.clear();
            return;
        }
        let Some(e) = self.entry.clone() else {
            return;
        };
        let (mut neg, body_s) = match e.strip_prefix('-') {
            Some(b) => (true, b),
            None => (false, e.as_str()),
        };
        let mut body = body_s.to_string();
        body.pop();
        if body.is_empty() {
            body = "0".into();
        }
        if body == "0" {
            neg = false;
        }
        let n = u128::from_str_radix(&body, self.radix()).unwrap_or(0) as i128;
        self.entry = Some(if neg { format!("-{body}") } else { body });
        self.value = wrap_bits(if neg { -n } else { n }, self.bits());
    }

    fn unary_apply<F: FnOnce(&mut Self, i128) -> i128>(&mut self, name: &str, f: F) {
        if self.error.is_some() {
            return;
        }
        let operand = self
            .cur_text
            .clone()
            .unwrap_or_else(|| self.num_str(self.value));
        if self.after_eq {
            self.after_eq = false;
            self.parts.clear();
            self.frames = vec![(Vec::new(), Vec::new())];
        }
        let v = self.value;
        let out = f(self, v);
        self.value = wrap_bits(out, self.bits());
        self.entry = None;
        self.cur_text = Some(format!("{name}({operand})"));
        self.has_operand = true;
    }

    pub fn negate(&mut self) {
        if self.error.is_some() {
            return;
        }
        if self.entry.is_some() && !self.after_eq && self.cur_text.is_none() && self.base == "DEC" {
            let e = self.entry.clone().unwrap_or_else(|| "0".into());
            let next = if let Some(rest) = e.strip_prefix('-') {
                rest.to_string()
            } else if e != "0" {
                format!("-{e}")
            } else {
                e
            };
            self.entry = Some(next);
            self.value = wrap_bits(-self.value, self.bits());
            return;
        }
        self.unary_apply("negate", |_, v| -v);
    }

    pub fn bit_not(&mut self) {
        self.unary_apply("NOT", |_, v| !v);
    }

    pub fn rotate(&mut self, left: bool) {
        let bits = self.bits();
        let mode = self.shift_mode.clone();
        let mask = if bits == 64 {
            u64::MAX
        } else {
            (1u64 << bits) - 1
        };
        self.unary_apply(if left { "RoL" } else { "RoR" }, |me, v| {
            let u = to_unsigned(v, bits);
            let res = if mode == "rotate_carry" {
                if left {
                    let c = (u >> (bits - 1)) & 1;
                    let r = ((u.wrapping_shl(1)) | me.carry) & mask;
                    me.carry = c;
                    r
                } else {
                    let c = u & 1;
                    let r = ((u >> 1) | (me.carry << (bits - 1))) & mask;
                    me.carry = c;
                    r
                }
            } else if left {
                ((u.wrapping_shl(1)) | (u >> (bits - 1))) & mask
            } else {
                ((u >> 1) | ((u & 1) << (bits - 1))) & mask
            };
            res as i128
        });
    }

    pub fn toggle_bit(&mut self, i: u32) {
        if self.error.is_some() {
            self.clear();
        }
        if i >= self.bits() {
            return;
        }
        if self.after_eq {
            let keep = (self.last_op.clone(), self.last_operand);
            self.clear();
            self.last_op = keep.0;
            self.last_operand = keep.1;
        }
        self.value = wrap_bits(self.value ^ (1i128 << i), self.bits());
        self.entry = None;
        self.cur_text = None;
        self.has_operand = true;
    }

    fn reduce_frame(
        vals: &mut Vec<i128>,
        ops: &mut Vec<String>,
        min_prec: i8,
        bits: u32,
        shift_mode: &str,
        last_op: &mut Option<String>,
        last_operand: &mut Option<i128>,
    ) -> Result<(), CalcError> {
        while let Some(top) = ops.last() {
            if (prog_prec(top) as i8) < min_prec || vals.len() < 2 {
                break;
            }
            let Some(op) = ops.pop() else { break };
            let (Some(b), Some(a)) = (vals.pop(), vals.pop()) else {
                break;
            };
            let r = prog_binary(a, &op, b, bits, shift_mode)?;
            *last_op = Some(op);
            *last_operand = Some(b);
            vals.push(r);
        }
        Ok(())
    }

    pub fn operator(&mut self, op: &str) {
        if self.error.is_some() {
            return;
        }
        if self.frames.is_empty() {
            self.frames.push((Vec::new(), Vec::new()));
        }
        let sym = prog_symbol(op).to_string();
        if self.after_eq {
            self.after_eq = false;
            self.frames = vec![(vec![self.value], vec![op.to_string()])];
            self.parts = vec![self.num_str(self.value), sym];
            self.active = true;
        } else {
            let replace_op = self.frames.last().is_some_and(|(vals, ops)| {
                !ops.is_empty() && !self.has_operand && vals.len() == ops.len()
            });
            if replace_op {
                if let Some((_, ops)) = self.frames.last_mut() {
                    if let Some(last_op) = ops.last_mut() {
                        *last_op = op.to_string();
                    }
                }
                if let Some(last) = self.parts.last_mut() {
                    *last = sym;
                }
            } else {
                let operand = self
                    .cur_text
                    .clone()
                    .unwrap_or_else(|| self.num_str(self.value));
                let bits = self.bits();
                let sm = self.shift_mode.clone();
                let mut lop = self.last_op.clone();
                let mut lrand = self.last_operand;
                let res = if let Some((vals, ops)) = self.frames.last_mut() {
                    vals.push(self.value);
                    Self::reduce_frame(vals, ops, prog_prec(op) as i8, bits, &sm, &mut lop, &mut lrand)
                } else {
                    Ok(())
                };
                self.last_op = lop;
                self.last_operand = lrand;
                if let Err(err) = res {
                    let mut p = self.parts.clone();
                    p.push(operand);
                    self.fail(err.0, Some(p.join(" ")));
                    return;
                }
                if let Some((vals, ops)) = self.frames.last_mut() {
                    ops.push(op.to_string());
                    if let Some(&v) = vals.last() {
                        self.value = v;
                    }
                }
                self.parts.push(operand);
                self.parts.push(sym);
                self.active = true;
            }
        }
        self.entry = None;
        self.cur_text = None;
        self.has_operand = false;
    }

    pub fn open_paren(&mut self) {
        if self.error.is_some() {
            return;
        }
        if self.after_eq {
            self.clear();
        }
        if self.frames.len() > MAX_PAREN_DEPTH {
            return;
        }
        if self.has_operand
            && (matches!(&self.entry, Some(e) if e != "0") || self.cur_text.is_some())
        {
            self.entry = Some("0".into());
            self.cur_text = None;
        }
        self.frames.push((Vec::new(), Vec::new()));
        self.parts.push("(".into());
        self.active = true;
        self.value = 0;
        self.entry = Some("0".into());
        self.has_operand = true;
    }

    pub fn close_paren(&mut self) {
        if self.error.is_some() || self.frames.len() < 2 {
            return;
        }
        let operand = self
            .cur_text
            .clone()
            .unwrap_or_else(|| self.num_str(self.value));
        let bits = self.bits();
        let sm = self.shift_mode.clone();
        let mut lop = self.last_op.clone();
        let mut lrand = self.last_operand;
        let res = if let Some((vals, ops)) = self.frames.last_mut() {
            vals.push(self.value);
            Self::reduce_frame(vals, ops, -1, bits, &sm, &mut lop, &mut lrand)
        } else {
            Ok(())
        };
        self.last_op = lop;
        self.last_operand = lrand;
        if let Err(err) = res {
            let mut p = self.parts.clone();
            p.push(operand);
            p.push(")".into());
            self.fail(err.0, Some(p.join(" ")));
            return;
        }
        let Some((vals, _)) = self.frames.pop() else {
            return;
        };
        let mut inner = Vec::new();
        let mut depth = 0usize;
        for i in (0..self.parts.len()).rev() {
            if self.parts[i] == ")" {
                depth += 1;
            } else if self.parts[i] == "(" {
                if depth == 0 {
                    inner = self.parts.split_off(i);
                    break;
                }
                depth -= 1;
            }
        }
        self.value = vals.last().copied().unwrap_or(0);
        self.entry = None;
        let mut group: Vec<String> = inner.into_iter().skip(1).collect();
        group.push(operand);
        self.cur_text = Some(format!("({})", group.join(" ")));
        self.has_operand = true;
    }

    pub fn equals(&mut self) {
        if self.error.is_some() {
            self.clear();
            return;
        }
        if self.frames.is_empty() {
            self.frames.push((Vec::new(), Vec::new()));
        }
        let has_ops = self.active;
        let had_cur_text = self.cur_text.is_some();
        let (r, expr) = if has_ops {
            while self.frames.len() > 1 {
                self.close_paren();
                if self.error.is_some() {
                    return;
                }
            }
            let operand = self
                .cur_text
                .clone()
                .unwrap_or_else(|| self.num_str(self.value));
            let mut p = self.parts.clone();
            p.push(operand);
            let expr = format!("{} =", p.join(" "));
            let bits = self.bits();
            let sm = self.shift_mode.clone();
            let mut lop = self.last_op.clone();
            let mut lrand = self.last_operand;
            let res = {
                let (vals, ops) = &mut self.frames[0];
                vals.push(self.value);
                Self::reduce_frame(vals, ops, -1, bits, &sm, &mut lop, &mut lrand)
            };
            self.last_op = lop;
            self.last_operand = lrand;
            if let Err(err) = res {
                self.fail(err.0, Some(expr));
                self.frames = vec![(Vec::new(), Vec::new())];
                self.parts.clear();
                return;
            }
            (self.frames[0].0.last().copied().unwrap_or(0), expr)
        } else if let (Some(ref lop), Some(lrand)) = (self.last_op.clone(), self.last_operand) {
            let left = self.value;
            let expr = format!(
                "{} {} {} =",
                self.num_str(left),
                prog_symbol(lop),
                self.num_str(lrand)
            );
            match prog_binary(left, lop, lrand, self.bits(), &self.shift_mode) {
                Ok(res) => (res, expr),
                Err(err) => {
                    self.fail(err.0, Some(expr));
                    return;
                }
            }
        } else {
            let text = self
                .cur_text
                .clone()
                .unwrap_or_else(|| self.num_str(self.value));
            (self.value, format!("{text} ="))
        };
        if has_ops || self.last_op.is_some() || had_cur_text {
            self.history.add(
                expr.clone(),
                fmt_base(r, self.radix(), self.bits(), true),
                BigRat::from_i128(r),
            );
        }
        self.value = r;
        self.frames = vec![(Vec::new(), Vec::new())];
        self.parts.clear();
        self.active = false;
        self.entry = None;
        self.cur_text = None;
        self.eq_expr = expr;
        self.after_eq = true;
        self.has_operand = true;
    }

    pub fn set_base(&mut self, base: &str) {
        if !BASE_ORDER.contains(&base) {
            return;
        }
        self.base = base.to_string();
        if self.entry.is_some() {
            self.entry = if self.value != 0 { None } else { Some("0".into()) };
            if self.value != 0 {
                self.cur_text = None;
            }
        }
    }

    pub fn set_word(&mut self, word: &str) {
        if !WORD_ORDER.contains(&word) {
            return;
        }
        self.word = word.to_string();
        let b = self.bits();
        self.value = wrap_bits(self.value, b);
        for (vals, _) in &mut self.frames {
            for v in vals.iter_mut() {
                *v = wrap_bits(*v, b);
            }
        }
        if let Some(ref mut lo) = self.last_operand {
            *lo = wrap_bits(*lo, b);
        }
        for m in &mut self.memory.items {
            let iv = m.to_i128_trunc().unwrap_or(0);
            *m = BigRat::from_i128(wrap_bits(iv, b));
        }
        if self.entry.is_some() {
            self.entry = if self.value != 0 { None } else { Some("0".into()) };
        }
        self.carry = 0;
    }

    pub fn set_value(&mut self, v: i128, expr: Option<String>) {
        if self.error.is_some() {
            self.clear();
        }
        let v = wrap_bits(v, self.bits());
        if let Some(ex) = expr {
            let keep = (self.last_op.clone(), self.last_operand);
            self.clear();
            self.last_op = keep.0;
            self.last_operand = keep.1;
            self.value = v;
            self.entry = None;
            self.eq_expr = ex;
            self.after_eq = true;
            return;
        }
        if self.after_eq {
            let keep = (self.last_op.clone(), self.last_operand);
            self.clear();
            self.last_op = keep.0;
            self.last_operand = keep.1;
        }
        self.value = v;
        self.entry = None;
        self.cur_text = None;
        self.has_operand = true;
    }

    pub fn parse(&self, text: &str) -> Option<i128> {
        let mut t = text
            .trim()
            .replace([' ', ',', '_'], "")
            .replace(MINUS_SIGN, "-");
        let neg = t.starts_with('-');
        while t.starts_with('-') || t.starts_with('+') {
            t.remove(0);
        }
        let mut radix = self.radix();
        let low = t.to_ascii_lowercase();
        if let Some(rest) = low.strip_prefix("0x") {
            radix = 16;
            t = rest.to_string();
        } else if let Some(rest) = low.strip_prefix("0b") {
            if self.base != "HEX" {
                radix = 2;
                t = rest.to_string();
            }
        } else if let Some(rest) = low.strip_prefix("0o") {
            radix = 8;
            t = rest.to_string();
        } else if low.ends_with('h') && self.base == "HEX" {
            t.pop();
        }
        if t.is_empty() || t.len() > 70 {
            return None;
        }
        let n = u128::from_str_radix(&t, radix).ok()?;
        if (n >> self.bits()) != 0 {
            return None;
        }
        Some(wrap_bits(if neg { -(n as i128) } else { n as i128 }, self.bits()))
    }

    pub fn mem_store(&mut self) {
        if self.error.is_none() {
            self.memory.store(BigRat::from_i128(self.value));
            self.entry = None;
        }
    }

    pub fn mem_add(&mut self, sign: i32, index: usize) {
        if self.error.is_none() {
            if self.memory.items.is_empty() {
                self.memory.items.insert(0, BigRat::zero());
            }
            let idx = index.min(self.memory.items.len() - 1);
            let cur = self.memory.items[idx].to_i128_trunc().unwrap_or(0);
            let next = wrap_bits(cur.wrapping_add((sign as i128).wrapping_mul(self.value)), self.bits());
            self.memory.items[idx] = BigRat::from_i128(next);
        }
    }

    pub fn mem_recall(&mut self, index: usize) {
        if let Some(v) = self.memory.recall(index) {
            self.set_value(v.to_i128_trunc().unwrap_or(0), None);
        }
    }

    pub fn copy_text(&self) -> String {
        if let Some(ref e) = self.error {
            return e.clone();
        }
        fmt_base(self.value, self.radix(), self.bits(), false)
    }
}

// ===========================================================================
// Unit Converter (all 12 categories with exact rational factors)
// ===========================================================================

pub const CATEGORIES: [&str; 12] = [
    "Volume",
    "Length",
    "Weight and mass",
    "Temperature",
    "Energy",
    "Area",
    "Speed",
    "Time",
    "Power",
    "Data",
    "Pressure",
    "Angle",
];

fn factor_expr(expr: &str) -> BigRat {
    let mut total: Option<BigRat> = None;
    let mut op = '*';
    let mut num = String::new();
    let clean = expr.replace(' ', "");
    for ch in clean.chars().chain(std::iter::once('\0')) {
        if ch == '*' || ch == '/' || ch == '\0' {
            let v = BigRat::parse_decimal(&num).expect("unit factor");
            total = Some(match total {
                None => v,
                Some(t) if op == '*' => t.mul(&v),
                Some(t) => t.div(&v).unwrap(),
            });
            op = ch;
            num.clear();
        } else {
            num.push(ch);
        }
    }
    total.unwrap_or_else(BigRat::one)
}

pub fn category_units(category: &str) -> Vec<(&'static str, Option<BigRat>)> {
    let lb = factor_expr("0.45359237");
    let g0 = factor_expr("9.80665");
    let inch = factor_expr("0.0254");
    let f = |s: &str| Some(factor_expr(s));
    let p1000 = |n: u32| BigRat::new(false, bigmath::BigUint::from_u64(1000).pow_u32(n), bigmath::BigUint::one());
    let p1024 = |n: u32| BigRat::new(false, bigmath::BigUint::from_u64(1024).pow_u32(n), bigmath::BigUint::one());
    let eight = BigRat::from_i64(8);
    match category {
        "Volume" => vec![
            ("Milliliters", f("1")),
            ("Cubic centimeters", f("1")),
            ("Liters", f("1000")),
            ("Cubic meters", f("1000000")),
            ("Teaspoons (US)", f("3785.411784/768")),
            ("Tablespoons (US)", f("3785.411784/256")),
            ("Fluid ounces (US)", f("3785.411784/128")),
            ("Cups (US)", f("3785.411784/16")),
            ("Pints (US)", f("3785.411784/8")),
            ("Quarts (US)", f("3785.411784/4")),
            ("Gallons (US)", f("3785.411784")),
            ("Cubic inches", f("16.387064")),
            ("Cubic feet", f("28316.846592")),
            ("Cubic yards", f("764554.857984")),
            ("Teaspoons (UK)", f("28.4130625*5/24")),
            ("Tablespoons (UK)", f("28.4130625*5/8")),
            ("Fluid ounces (UK)", f("28.4130625")),
            ("Pints (UK)", f("568.26125")),
            ("Quarts (UK)", f("1136.5225")),
            ("Gallons (UK)", f("4546.09")),
        ],
        "Length" => vec![
            ("Nanometers", f("0.000000001")),
            ("Microns", f("0.000001")),
            ("Millimeters", f("0.001")),
            ("Centimeters", f("0.01")),
            ("Meters", f("1")),
            ("Kilometers", f("1000")),
            ("Inches", Some(inch)),
            ("Feet", f("0.3048")),
            ("Yards", f("0.9144")),
            ("Miles", f("1609.344")),
            ("Nautical miles", f("1852")),
        ],
        "Weight and mass" => vec![
            ("Carats", f("0.0002")),
            ("Milligrams", f("0.000001")),
            ("Centigrams", f("0.00001")),
            ("Decigrams", f("0.0001")),
            ("Grams", f("0.001")),
            ("Dekagrams", f("0.01")),
            ("Hectograms", f("0.1")),
            ("Kilograms", f("1")),
            ("Metric tonnes", f("1000")),
            ("Ounces", Some(lb.div(&BigRat::from_i64(16)).unwrap())),
            ("Pounds", Some(lb.clone())),
            ("Stone", Some(lb.mul(&BigRat::from_i64(14)))),
            ("Short tons (US)", Some(lb.mul(&BigRat::from_i64(2000)))),
            ("Long tons (UK)", Some(lb.mul(&BigRat::from_i64(2240)))),
        ],
        "Temperature" => vec![("Celsius", None), ("Fahrenheit", None), ("Kelvin", None)],
        "Energy" => vec![
            ("Electron volts", f("0.0000000000000000001602176634")),
            ("Joules", f("1")),
            ("Kilojoules", f("1000")),
            ("Thermal calories", f("4.184")),
            ("Food calories", f("4184")),
            ("Foot-pounds", Some(factor_expr("0.3048").mul(&lb).mul(&g0))),
            ("British thermal units", f("1055.05585262")),
            ("Kilowatt-hours", f("3600000")),
        ],
        "Area" => vec![
            ("Square millimeters", f("0.000001")),
            ("Square centimeters", f("0.0001")),
            ("Square meters", f("1")),
            ("Hectares", f("10000")),
            ("Square kilometers", f("1000000")),
            ("Square inches", Some(inch.mul(&inch))),
            ("Square feet", f("0.3048*0.3048")),
            ("Square yards", f("0.9144*0.9144")),
            ("Acres", f("4046.8564224")),
            ("Square miles", f("1609.344*1609.344")),
        ],
        "Speed" => vec![
            ("Centimeters per second", f("0.01")),
            ("Meters per second", f("1")),
            ("Kilometers per hour", f("1000/3600")),
            ("Feet per second", f("0.3048")),
            ("Miles per hour", f("1609.344/3600")),
            ("Knots", f("1852/3600")),
            ("Mach", f("340.3")),
        ],
        "Time" => vec![
            ("Microseconds", f("0.000001")),
            ("Milliseconds", f("0.001")),
            ("Seconds", f("1")),
            ("Minutes", f("60")),
            ("Hours", f("3600")),
            ("Days", f("86400")),
            ("Weeks", f("604800")),
            ("Years", f("31536000")),
        ],
        "Power" => vec![
            ("Watts", f("1")),
            ("Kilowatts", f("1000")),
            ("Horsepower (US)", Some(factor_expr("550*0.3048").mul(&lb).mul(&g0))),
            ("Foot-pounds/minute", Some(factor_expr("0.3048/60").mul(&lb).mul(&g0))),
            ("BTUs/minute", f("1055.05585262/60")),
        ],
        "Data" => vec![
            ("Bits", f("1")), ("Nibble", f("4")), ("Bytes", f("8")),
            ("Kilobits", Some(p1000(1))), ("Kibibits", Some(p1024(1))),
            ("Kilobytes", Some(eight.mul(&p1000(1)))), ("Kibibytes", Some(eight.mul(&p1024(1)))),
            ("Megabits", Some(p1000(2))), ("Mebibits", Some(p1024(2))),
            ("Megabytes", Some(eight.mul(&p1000(2)))), ("Mebibytes", Some(eight.mul(&p1024(2)))),
            ("Gigabits", Some(p1000(3))), ("Gibibits", Some(p1024(3))),
            ("Gigabytes", Some(eight.mul(&p1000(3)))), ("Gibibytes", Some(eight.mul(&p1024(3)))),
            ("Terabits", Some(p1000(4))), ("Tebibits", Some(p1024(4))),
            ("Terabytes", Some(eight.mul(&p1000(4)))), ("Tebibytes", Some(eight.mul(&p1024(4)))),
            ("Petabits", Some(p1000(5))), ("Pebibits", Some(p1024(5))),
            ("Petabytes", Some(eight.mul(&p1000(5)))), ("Pebibytes", Some(eight.mul(&p1024(5)))),
            ("Exabits", Some(p1000(6))), ("Exbibits", Some(p1024(6))),
            ("Exabytes", Some(eight.mul(&p1000(6)))), ("Exbibytes", Some(eight.mul(&p1024(6)))),
            ("Zetabits", Some(p1000(7))), ("Zebibits", Some(p1024(7))),
            ("Zetabytes", Some(eight.mul(&p1000(7)))), ("Zebibytes", Some(eight.mul(&p1024(7)))),
            ("Yottabits", Some(p1000(8))), ("Yobibits", Some(p1024(8))),
            ("Yottabytes", Some(eight.mul(&p1000(8)))), ("Yobibytes", Some(eight.mul(&p1024(8)))),
        ],
        "Pressure" => vec![
            ("Atmospheres", f("101325")),
            ("Bars", f("100000")),
            ("Kilopascals", f("1000")),
            ("Millimeters of mercury", f("101325/760")),
            ("Pascals", f("1")),
            ("Pounds per square inch", Some(lb.mul(&g0).div(&inch.mul(&inch)).unwrap())),
        ],
        "Angle" => vec![
            ("Degrees", f("1")),
            ("Radians", Some(BigRat::from_i64(180).div(&pi_frac()).unwrap())),
            ("Gradians", f("0.9")),
        ],
        _ => category_units("Length"),
    }
}

pub fn default_units(category: &str) -> (&'static str, &'static str) {
    match category {
        "Volume" => ("Milliliters", "Cups (US)"),
        "Length" => ("Inches", "Centimeters"),
        "Weight and mass" => ("Pounds", "Kilograms"),
        "Temperature" => ("Fahrenheit", "Celsius"),
        "Energy" => ("Food calories", "Kilojoules"),
        "Area" => ("Square feet", "Square meters"),
        "Speed" => ("Miles per hour", "Kilometers per hour"),
        "Time" => ("Hours", "Minutes"),
        "Power" => ("Kilowatts", "Horsepower (US)"),
        "Data" => ("Gigabytes", "Megabytes"),
        "Pressure" => ("Atmospheres", "Bars"),
        "Angle" => ("Degrees", "Radians"),
        _ => ("Inches", "Centimeters"),
    }
}

pub fn convert_units(category: &str, value: &BigRat, src: &str, dst: &str) -> BigRat {
    if category == "Temperature" {
        let k = match src {
            "Celsius" => value.add(&factor_expr("273.15")),
            "Fahrenheit" => value
                .add(&factor_expr("459.67"))
                .mul(&BigRat::from_i64(5))
                .div(&BigRat::from_i64(9))
                .unwrap(),
            _ => value.clone(),
        };
        return match dst {
            "Celsius" => k.sub(&factor_expr("273.15")),
            "Fahrenheit" => k
                .mul(&BigRat::from_i64(9))
                .div(&BigRat::from_i64(5))
                .unwrap()
                .sub(&factor_expr("459.67")),
            _ => k,
        };
    }
    let list = category_units(category);
    let sf = list
        .iter()
        .find(|(n, _)| *n == src)
        .and_then(|(_, f)| f.clone())
        .unwrap_or_else(BigRat::one);
    let df = list
        .iter()
        .find(|(n, _)| *n == dst)
        .and_then(|(_, f)| f.clone())
        .unwrap_or_else(BigRat::one);
    value.mul(&sf).div(&df).unwrap_or_else(|_| BigRat::zero())
}

pub struct ConverterState {
    pub category: String,
    pub units: BTreeMap<String, (String, String)>,
    pub entry: String,
}

impl Default for ConverterState {
    fn default() -> Self {
        Self::new("Length")
    }
}

impl ConverterState {
    pub fn new(category: &str) -> Self {
        let mut units = BTreeMap::new();
        for cat in CATEGORIES {
            let (a, b) = default_units(cat);
            units.insert(cat.to_string(), (a.to_string(), b.to_string()));
        }
        Self {
            category: category.to_string(),
            units,
            entry: "0".into(),
        }
    }

    pub fn set_category(&mut self, cat: &str) {
        if CATEGORIES.contains(&cat) {
            self.category = cat.to_string();
            self.entry = "0".into();
        }
    }

    pub fn src(&self) -> &str {
        self.units
            .get(&self.category)
            .map(|(a, _)| a.as_str())
            .unwrap_or("Inches")
    }

    pub fn dst(&self) -> &str {
        self.units
            .get(&self.category)
            .map(|(_, b)| b.as_str())
            .unwrap_or("Centimeters")
    }

    pub fn set_units(&mut self, src: Option<String>, dst: Option<String>) {
        if let Some(pair) = self.units.get_mut(&self.category) {
            if let Some(s) = src {
                pair.0 = s;
            }
            if let Some(d) = dst {
                pair.1 = d;
            }
        }
    }

    pub fn value(&self) -> BigRat {
        BigRat::parse_decimal(&self.entry).unwrap_or_else(BigRat::zero)
    }

    pub fn result(&self) -> BigRat {
        convert_units(&self.category, &self.value(), self.src(), self.dst())
    }

    pub fn input_text(&self) -> String {
        entry_text(&self.entry)
    }

    pub fn output_text(&self) -> String {
        fmt_number(&self.result(), CONV_DIGITS, true)
    }

    pub fn negative_allowed(&self) -> bool {
        self.category == "Temperature"
    }

    pub fn digit(&mut self, d: char) {
        if !d.is_ascii_digit() {
            return;
        }
        if self.entry.contains('e') {
            self.entry = d.to_string();
            return;
        }
        let (neg, body) = match self.entry.strip_prefix('-') {
            Some(b) => (true, b),
            None => (false, self.entry.as_str()),
        };
        let ndig = if body.starts_with('0') {
            body.trim_start_matches(['0', '.'])
                .chars()
                .filter(|c| c.is_ascii_digit())
                .count()
        } else {
            body.chars().filter(|c| c.is_ascii_digit()).count()
        };
        let next = if body == "0" {
            d.to_string()
        } else if ndig >= MAX_DIGITS {
            return;
        } else {
            format!("{body}{d}")
        };
        self.entry = if neg { format!("-{next}") } else { next };
    }

    pub fn point(&mut self) {
        if self.entry.contains('e') {
            self.entry = "0.".into();
            return;
        }
        if !self.entry.contains('.') {
            self.entry.push('.');
        }
    }

    pub fn backspace(&mut self) {
        let mut e = self.entry.clone();
        e.pop();
        if e.ends_with("e+") || e.ends_with("e-") || e.ends_with('e') {
            if let Some((head, _)) = e.rsplit_once('e') {
                e = head.to_string();
            }
        }
        if e.is_empty() || e == "-" || e == "-0" {
            e = "0".into();
        }
        self.entry = e;
    }

    pub fn clear_entry(&mut self) {
        self.entry = "0".into();
    }

    pub fn negate(&mut self) {
        if !self.negative_allowed() {
            return;
        }
        if let Some(rest) = self.entry.strip_prefix('-') {
            self.entry = rest.to_string();
        } else if self.entry != "0" {
            self.entry = format!("-{}", self.entry);
        }
    }

    pub fn swap(&mut self) {
        let r = self.result();
        if let Some(pair) = self.units.get_mut(&self.category) {
            std::mem::swap(&mut pair.0, &mut pair.1);
        }
        self.entry = fmt_number(&r, CONV_DIGITS, false);
    }

    pub fn set_value(&mut self, fr: &BigRat) {
        self.entry = fmt_number(fr, CONV_DIGITS, false);
    }
}

// ===========================================================================
// Currency Converter (NBU rates cache + cross rates through UAH)
// ===========================================================================

pub const CURRENCY_ERR_UPDATE: &str = "Couldn't update rates. Check your connection and try again.";
pub const CURRENCY_ERR_NONE: &str =
    "Rates are not available. Connect to the internet and select Update rates.";

pub fn currency_name(code: &str) -> &str {
    match code {
        "AED" => "United Arab Emirates - Dirham",
        "ALL" => "Albania - Lek",
        "AMD" => "Armenia - Dram",
        "ARS" => "Argentina - Peso",
        "AUD" => "Australia - Dollar",
        "AZN" => "Azerbaijan - Manat",
        "BAM" => "Bosnia - Mark",
        "BDT" => "Bangladesh - Taka",
        "BGN" => "Bulgaria - Lev",
        "BHD" => "Bahrain - Dinar",
        "BRL" => "Brazil - Real",
        "BYN" => "Belarus - Ruble",
        "CAD" => "Canada - Dollar",
        "CHF" => "Switzerland - Franc",
        "CLP" => "Chile - Peso",
        "CNY" => "China - Yuan",
        "COP" => "Colombia - Peso",
        "CZK" => "Czech Republic - Koruna",
        "DKK" => "Denmark - Krone",
        "DZD" => "Algeria - Dinar",
        "EGP" => "Egypt - Pound",
        "ETB" => "Ethiopia - Birr",
        "EUR" => "Europe - Euro",
        "GBP" => "United Kingdom - Pound",
        "GEL" => "Georgia - Lari",
        "GHS" => "Ghana - Cedi",
        "HKD" => "Hong Kong SAR - Dollar",
        "HUF" => "Hungary - Forint",
        "IDR" => "Indonesia - Rupiah",
        "ILS" => "Israel - New Shekel",
        "INR" => "India - Rupee",
        "IQD" => "Iraq - Dinar",
        "IRR" => "Iran - Rial",
        "ISK" => "Iceland - Krona",
        "JOD" => "Jordan - Dinar",
        "JPY" => "Japan - Yen",
        "KES" => "Kenya - Shilling",
        "KGS" => "Kyrgyzstan - Som",
        "KRW" => "Korea - Won",
        "KWD" => "Kuwait - Dinar",
        "KZT" => "Kazakhstan - Tenge",
        "LBP" => "Lebanon - Pound",
        "LKR" => "Sri Lanka - Rupee",
        "LYD" => "Libya - Dinar",
        "MAD" => "Morocco - Dirham",
        "MDL" => "Moldova - Leu",
        "MKD" => "North Macedonia - Denar",
        "MNT" => "Mongolia - Tugrik",
        "MXN" => "Mexico - Peso",
        "MYR" => "Malaysia - Ringgit",
        "NGN" => "Nigeria - Naira",
        "NOK" => "Norway - Krone",
        "NZD" => "New Zealand - Dollar",
        "OMR" => "Oman - Rial",
        "PEN" => "Peru - Sol",
        "PHP" => "Philippines - Peso",
        "PKR" => "Pakistan - Rupee",
        "PLN" => "Poland - Zloty",
        "QAR" => "Qatar - Riyal",
        "RON" => "Romania - Leu",
        "RSD" => "Serbia - Dinar",
        "RUB" => "Russia - Ruble",
        "SAR" => "Saudi Arabia - Riyal",
        "SEK" => "Sweden - Krona",
        "SGD" => "Singapore - Dollar",
        "THB" => "Thailand - Baht",
        "TJS" => "Tajikistan - Somoni",
        "TMT" => "Turkmenistan - Manat",
        "TND" => "Tunisia - Dinar",
        "TRY" => "Turkey - Lira",
        "TWD" => "Taiwan - Dollar",
        "UAH" => "Ukraine - Hryvnia",
        "USD" => "United States - Dollar",
        "UZS" => "Uzbekistan - Sum",
        "VND" => "Vietnam - Dong",
        "XDR" => "IMF - Special Drawing Rights",
        "ZAR" => "South Africa - Rand",
        _ => code,
    }
}

pub fn currency_symbol(code: &str) -> &'static str {
    match code {
        "UAH" => "₴",
        "USD" | "CAD" | "AUD" | "NZD" | "HKD" | "SGD" | "MXN" => "$",
        "EUR" => "€",
        "GBP" => "£",
        "JPY" | "CNY" => "¥",
        "PLN" => "zł",
        "CHF" => "CHF",
        "KRW" => "₩",
        "INR" => "₹",
        "ILS" => "₪",
        "TRY" => "₺",
        "KZT" => "₸",
        "GEL" => "₾",
        "AZN" => "₼",
        "THB" => "฿",
        "VND" => "₫",
        "PHP" => "₱",
        "CZK" => "Kč",
        "SEK" | "NOK" | "DKK" => "kr",
        "HUF" => "Ft",
        "RON" => "lei",
        "BGN" => "лв",
        _ => "",
    }
}

pub fn currency_decimals(code: &str) -> usize {
    if matches!(
        code,
        "JPY" | "KRW" | "VND" | "IDR" | "IRR" | "HUF" | "CLP" | "ISK" | "UZS" | "IQD" | "LBP"
            | "KZT" | "MNT"
    ) {
        0
    } else {
        2
    }
}

#[derive(Clone, Debug)]
pub struct RatesRecord {
    pub date: String,
    pub fetched: i64,
    pub rates: BTreeMap<String, String>,
}

pub fn load_rates_cache(path: &Path) -> Option<RatesRecord> {
    let txt = std::fs::read_to_string(path).ok()?;
    let val: serde_json::Value = serde_json::from_str(&txt).ok()?;
    let obj = val.as_object()?;
    let fetched = obj.get("fetched")?.as_i64().or_else(|| obj.get("fetched")?.as_f64().map(|f| f as i64))?;
    let date = obj.get("date").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let mut rates = BTreeMap::new();
    for (k, v) in obj.get("rates")?.as_object()? {
        if let Some(s) = v.as_str() {
            rates.insert(k.clone(), s.to_string());
        }
    }
    if rates.len() < 2 {
        return None;
    }
    Some(RatesRecord { date, fetched, rates })
}

pub fn save_rates_cache(path: &Path, rec: &RatesRecord) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let val = serde_json::json!({
        "source": "NBU",
        "date": rec.date,
        "fetched": rec.fetched,
        "rates": rec.rates,
    });
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(&val).unwrap_or_default())?;
    std::fs::rename(tmp, path)
}

pub fn parse_nbu_json(body: &str) -> Option<RatesRecord> {
    let arr = serde_json::from_str::<serde_json::Value>(body).ok()?.as_array()?.clone();
    let mut rates = BTreeMap::new();
    rates.insert("UAH".to_string(), "1".to_string());
    let mut date = String::new();
    for it in arr {
        let Some(obj) = it.as_object() else { continue };
        let Some(cc) = obj.get("cc").and_then(|v| v.as_str()) else { continue };
        if cc.len() != 3 || !cc.bytes().all(|b| b.is_ascii_uppercase()) {
            continue;
        }
        if matches!(cc, "XAU" | "XAG" | "XPT" | "XPD") {
            continue;
        }
        let Some(rate) = obj.get("rate").and_then(|v| v.as_f64()) else { continue };
        if !rate.is_finite() || rate <= 0.0 {
            continue;
        }
        rates.insert(cc.to_string(), rate.to_string());
        if date.is_empty() {
            if let Some(d) = obj.get("exchangedate").and_then(|v| v.as_str()) {
                date = d.to_string();
            }
        }
    }
    if rates.len() < 2 {
        return None;
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    Some(RatesRecord {
        date,
        fetched: now,
        rates,
    })
}

pub struct CurrencyState {
    pub src: String,
    pub dst: String,
    pub entry: String,
    pub rec: Option<RatesRecord>,
    pub status: String, // "", "updating", "failed"
}

impl Default for CurrencyState {
    fn default() -> Self {
        Self::new()
    }
}

impl CurrencyState {
    pub fn new() -> Self {
        Self {
            src: "UAH".into(),
            dst: "USD".into(),
            entry: "0".into(),
            rec: None,
            status: String::new(),
        }
    }

    pub fn set_rates(&mut self, rec: Option<RatesRecord>) {
        self.rec = rec;
        let codes = self.codes();
        if !codes.is_empty() {
            if !codes.contains(&self.src) {
                self.src = if codes.contains(&"UAH".to_string()) {
                    "UAH".into()
                } else {
                    codes[0].clone()
                };
            }
            if !codes.contains(&self.dst) {
                self.dst = if codes.contains(&"USD".to_string()) {
                    "USD".into()
                } else {
                    codes[0].clone()
                };
            }
        }
    }

    pub fn codes(&self) -> Vec<String> {
        let Some(ref rec) = self.rec else {
            return Vec::new();
        };
        let mut list: Vec<String> = rec.rates.keys().cloned().collect();
        list.sort_by_key(|c| currency_name(c).to_ascii_lowercase());
        list
    }

    pub fn available(&self) -> bool {
        self.rec
            .as_ref()
            .is_some_and(|r| r.rates.contains_key(&self.src) && r.rates.contains_key(&self.dst))
    }

    pub fn rate(&self) -> Option<BigRat> {
        let r = self.rec.as_ref()?;
        let a = BigRat::parse_decimal(r.rates.get(&self.src)?)?;
        let b = BigRat::parse_decimal(r.rates.get(&self.dst)?)?;
        a.div(&b).ok()
    }

    pub fn input_text(&self) -> String {
        entry_text(&self.entry)
    }

    pub fn output_text(&self) -> String {
        let Some(rate) = self.rate() else {
            return String::new();
        };
        let val = BigRat::parse_decimal(&self.entry).unwrap_or_else(BigRat::zero);
        fmt_money(&val.mul(&rate), currency_decimals(&self.dst))
    }

    pub fn rate_line(&self) -> String {
        let Some(rate) = self.rate() else {
            return String::new();
        };
        format!("1 {} = {} {}", self.src, fmt_rate(&rate), self.dst)
    }

    pub fn digit(&mut self, d: char) {
        if !d.is_ascii_digit() {
            return;
        }
        if let Some((_, fp)) = self.entry.split_once('.') {
            if fp.len() >= currency_decimals(&self.src).max(2) + 2 {
                return;
            }
        }
        if self.entry == "0" {
            self.entry = d.to_string();
        } else if self.entry.chars().filter(|c| c.is_ascii_digit()).count() >= MAX_DIGITS {
            return;
        } else {
            self.entry.push(d);
        }
    }

    pub fn point(&mut self) {
        if !self.entry.contains('.') {
            self.entry.push('.');
        }
    }

    pub fn backspace(&mut self) {
        self.entry.pop();
        if self.entry.is_empty() {
            self.entry = "0".into();
        }
    }

    pub fn clear_entry(&mut self) {
        self.entry = "0".into();
    }

    pub fn swap(&mut self) {
        std::mem::swap(&mut self.src, &mut self.dst);
    }

    pub fn set_value(&mut self, fr: &BigRat) -> bool {
        if fr.neg && !fr.is_zero() {
            return false;
        }
        let s = fmt_number(fr, MAX_DIGITS, false);
        if s.contains('e') {
            return false;
        }
        self.entry = s;
        true
    }
}

// ===========================================================================
// Expression Evaluator (`--eval` & `--expr`, matching `engine.py::evaluate`)
// ===========================================================================

#[derive(Clone, Debug)]
enum Tok {
    Num(BigRat),
    Word(String),
    Op(String),
}

fn eval_func_map(w: &str) -> Option<&'static str> {
    match w {
        "ln" => Some("ln"),
        "log" | "lg" => Some("log"),
        "exp" => Some("powe"),
        "abs" => Some("abs"),
        "floor" => Some("floor"),
        "ceil" => Some("ceil"),
        "fact" => Some("fact"),
        "cbrt" => Some("cbrt"),
        "sin" => Some("sin"),
        "cos" => Some("cos"),
        "tan" => Some("tan"),
        "sec" => Some("sec"),
        "csc" => Some("csc"),
        "cot" => Some("cot"),
        "asin" | "arcsin" => Some("asin"),
        "acos" | "arccos" => Some("acos"),
        "atan" | "arctan" => Some("atan"),
        "asec" | "arcsec" => Some("asec"),
        "acsc" | "arccsc" => Some("acsc"),
        "acot" | "arccot" => Some("acot"),
        "sinh" => Some("sinh"),
        "cosh" => Some("cosh"),
        "tanh" => Some("tanh"),
        "sech" => Some("sech"),
        "csch" => Some("csch"),
        "coth" => Some("coth"),
        "asinh" | "arcsinh" => Some("asinh"),
        "acosh" | "arccosh" => Some("acosh"),
        "atanh" | "arctanh" => Some("atanh"),
        "asech" | "arcsech" => Some("asech"),
        "acsch" | "arccsch" => Some("acsch"),
        "acoth" | "arccoth" => Some("acoth"),
        _ => None,
    }
}

fn tokenize(text: &str) -> Result<Vec<Tok>, String> {
    let mut s = text.trim_end();
    if let Some(stripped) = s.strip_suffix('=') {
        s = stripped.trim_end();
    }
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    let mut out = Vec::new();
    while i < chars.len() {
        if chars[i].is_whitespace() {
            i += 1;
            continue;
        }
        // Number: digits/commas + optional decimal + optional exponent
        if chars[i].is_ascii_digit()
            || (chars[i] == '.' && i + 1 < chars.len() && chars[i + 1].is_ascii_digit())
        {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == ',') {
                i += 1;
            }
            if i < chars.len() && chars[i] == '.' {
                i += 1;
                while i < chars.len() && chars[i].is_ascii_digit() {
                    i += 1;
                }
            }
            if i < chars.len() && (chars[i] == 'e' || chars[i] == 'E') {
                let save = i;
                i += 1;
                if i < chars.len() && (chars[i] == '+' || chars[i] == '-') {
                    i += 1;
                }
                let dstart = i;
                while i < chars.len() && chars[i].is_ascii_digit() {
                    i += 1;
                }
                if i == dstart {
                    i = save;
                }
            }
            let raw: String = chars[start..i].iter().filter(|&&c| c != ',').collect();
            let fr = BigRat::parse_decimal(&raw).ok_or_else(|| format!("bad number {raw}"))?;
            out.push(Tok::Num(fr));
            continue;
        }
        if chars[i].is_ascii_alphabetic() {
            let start = i;
            while i < chars.len() && chars[i].is_ascii_alphabetic() {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            let low = word.to_ascii_lowercase();
            if low == "x" {
                out.push(Tok::Op("*".into()));
            } else if matches!(low.as_str(), "sqrt" | "of" | "mod" | "pi" | "e")
                || eval_func_map(&low).is_some()
            {
                out.push(Tok::Word(low));
            } else {
                return Err(format!("unknown word {word:?}"));
            }
            continue;
        }
        if chars[i] == '*' && i + 1 < chars.len() && chars[i + 1] == '*' {
            out.push(Tok::Op("^".into()));
            i += 2;
            continue;
        }
        let op = match chars[i] {
            '×' | '·' => "*",
            '÷' => "/",
            '−' => "-",
            '+' => "+",
            '-' => "-",
            '*' => "*",
            '/' => "/",
            '^' => "^",
            '%' => "%",
            '(' => "(",
            ')' => ")",
            '√' => "√",
            '∛' => "∛",
            '!' => "!",
            'π' => "π",
            '|' => "|",
            other => return Err(format!("unexpected {other:?}")),
        };
        out.push(Tok::Op(op.to_string()));
        i += 1;
    }
    Ok(out)
}

struct Parser<'a> {
    toks: &'a [Tok],
    i: usize,
    angle: &'a str,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn enter(&mut self) -> Result<(), String> {
        self.depth += 1;
        if self.depth > MAX_PAREN_DEPTH {
            return Err("expression too deeply nested".into());
        }
        Ok(())
    }

    fn leave(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    fn peek_op(&self, op: &str) -> bool {
        matches!(self.toks.get(self.i), Some(Tok::Op(s)) if s == op)
    }

    fn peek_word(&self, w: &str) -> bool {
        matches!(self.toks.get(self.i), Some(Tok::Word(s)) if s == w)
    }

    fn parse_expr(&mut self) -> Result<BigRat, String> {
        self.enter()?;
        let res = (|| {
            let mut v = self.parse_term()?;
            while self.peek_op("+") || self.peek_op("-") {
                let op = match self.toks.get(self.i) {
                    Some(Tok::Op(s)) => s.clone(),
                    _ => break,
                };
                self.i += 1;
                let r = self.parse_term()?;
                v = std_binary(&v, &op, &r).map_err(|e| e.0.to_string())?;
            }
            Ok(v)
        })();
        self.leave();
        res
    }

    fn parse_term(&mut self) -> Result<BigRat, String> {
        let mut v = self.parse_unary()?;
        loop {
            if self.peek_op("*") || self.peek_op("/") {
                let op = match self.toks.get(self.i) {
                    Some(Tok::Op(s)) => s.clone(),
                    _ => break,
                };
                self.i += 1;
                let r = self.parse_unary()?;
                v = std_binary(&v, &op, &r).map_err(|e| e.0.to_string())?;
            } else if self.peek_word("mod") {
                self.i += 1;
                let b = self.parse_unary()?;
                if b.is_zero() {
                    return Err(ERR_DIV0.to_string());
                }
                let q = v.div(&b).map_err(|e| e.0.to_string())?.trunc_rat();
                v = v.sub(&b.mul(&q)).check().map_err(|e| e.0.to_string())?;
            } else {
                return Ok(v);
            }
        }
        Ok(v)
    }

    fn parse_unary(&mut self) -> Result<BigRat, String> {
        if self.peek_op("-") {
            self.enter()?;
            self.i += 1;
            let r = self.parse_unary().map(|v| v.neg());
            self.leave();
            return r;
        }
        if self.peek_op("+") {
            self.enter()?;
            self.i += 1;
            let r = self.parse_unary();
            self.leave();
            return r;
        }
        self.parse_power()
    }

    fn parse_power(&mut self) -> Result<BigRat, String> {
        let mut v = self.parse_postfix()?;
        if self.peek_op("^") {
            self.i += 1;
            let exp = self.parse_unary()?;
            v = bigmath::sci_power(&v, &exp).map_err(|e| e.0.to_string())?;
        }
        Ok(v)
    }

    fn parse_postfix(&mut self) -> Result<BigRat, String> {
        let mut v = self.parse_primary()?;
        while self.peek_op("!") {
            self.i += 1;
            v = sci_factorial(&v).map_err(|e| e.0.to_string())?;
        }
        while self.peek_op("%") {
            self.i += 1;
            let h = BigRat::from_i64(100);
            if self.peek_word("of") {
                self.i += 1;
                let r = self.parse_unary()?;
                return v
                    .div(&h)
                    .map_err(|e| e.0.to_string())?
                    .mul(&r)
                    .check()
                    .map_err(|e| e.0.to_string());
            }
            v = v.div(&h).map_err(|e| e.0.to_string())?;
        }
        Ok(v)
    }

    fn parse_primary(&mut self) -> Result<BigRat, String> {
        match self.toks.get(self.i).cloned() {
            Some(Tok::Num(n)) => {
                self.i += 1;
                Ok(n)
            }
            Some(Tok::Word(w)) if w == "pi" => {
                self.i += 1;
                Ok(pi_frac())
            }
            Some(Tok::Op(s)) if s == "π" => {
                self.i += 1;
                Ok(pi_frac())
            }
            Some(Tok::Word(w)) if w == "e" => {
                self.i += 1;
                Ok(bigmath::e_frac())
            }
            Some(Tok::Op(s)) if s == "∛" => {
                self.i += 1;
                let x = self.parse_power()?;
                sci_unary("cbrt", &x, self.angle).map_err(|e| e.0.to_string())
            }
            Some(Tok::Op(s)) if s == "|" => {
                self.i += 1;
                let v = self.parse_expr()?;
                if !self.peek_op("|") {
                    return Err("expected |".into());
                }
                self.i += 1;
                Ok(v.abs())
            }
            Some(Tok::Word(w)) if eval_func_map(&w).is_some() => {
                let fname = eval_func_map(&w).unwrap();
                self.i += 1;
                let x = self.parse_power()?;
                sci_unary(fname, &x, self.angle).map_err(|e| e.0.to_string())
            }
            Some(Tok::Op(s)) if s == "(" => {
                self.i += 1;
                let v = self.parse_expr()?;
                if !self.peek_op(")") {
                    return Err("expected )".into());
                }
                self.i += 1;
                Ok(v)
            }
            Some(Tok::Word(w)) if w == "sqrt" => {
                self.i += 1;
                let x = self.parse_power()?;
                std_unary("sqrt", &x).map_err(|e| e.0.to_string())
            }
            Some(Tok::Op(s)) if s == "√" => {
                self.i += 1;
                let x = self.parse_power()?;
                std_unary("sqrt", &x).map_err(|e| e.0.to_string())
            }
            _ => Err("expected a number".into()),
        }
    }
}

pub fn evaluate(text: &str, angle: &str) -> Result<BigRat, String> {
    if text.is_empty() || text.len() > 1024 {
        return Err("empty or too long".into());
    }
    let toks = tokenize(text)?;
    if toks.is_empty() {
        return Err("empty".into());
    }
    let mut p = Parser {
        toks: &toks,
        i: 0,
        angle,
        depth: 0,
    };
    let v = p.parse_expr()?;
    if p.i != toks.len() {
        return Err("unexpected trailing tokens".into());
    }
    v.check().map_err(|e| e.0.to_string())
}

pub fn parse_pasted(text: &str) -> Option<BigRat> {
    parse_number(text)
}
