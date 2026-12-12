//! Pure-Rust arbitrary-precision integer, rational, and high-precision decimal math
//! matching `nfua-calc`'s Python `Fraction` + `Decimal` (60-digit working precision) engine 1:1.

use std::cmp::Ordering;
use std::fmt;
use std::sync::OnceLock;

const BASE: u64 = 1_000_000_000;
const BASE_DIGITS: usize = 9;

pub const MAX_DIGITS: usize = 16;
pub const CONV_DIGITS: usize = 15;
pub const SCI_DIGITS: usize = 32;
pub const WORK: usize = 64;
pub const KEEP: usize = 44;
pub const FACT_MAX: u32 = 3249;

pub const ERR_DIV0: &str = "Cannot divide by zero";
pub const ERR_UNDEF: &str = "Result is undefined";
pub const ERR_INVALID: &str = "Invalid input";
pub const ERR_OVERFLOW: &str = "Overflow";

pub const MINUS_SIGN: &str = "−";
pub const TIMES_SIGN: &str = "×";
pub const DIVIDE_SIGN: &str = "÷";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalcError(pub &'static str);

impl fmt::Display for CalcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

// ===========================================================================
// BigUint (little-endian base 10^9 limbs)
// ===========================================================================

#[derive(Clone, PartialEq, Eq, Default)]
pub struct BigUint {
    limbs: Vec<u32>, // little-endian base 10^9; zero = empty
}

impl fmt::Debug for BigUint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_string_dec())
    }
}

impl BigUint {
    pub fn zero() -> Self {
        Self { limbs: Vec::new() }
    }

    pub fn one() -> Self {
        Self { limbs: vec![1] }
    }

    pub fn from_u64(mut v: u64) -> Self {
        let mut limbs = Vec::new();
        while v > 0 {
            limbs.push((v % BASE) as u32);
            v /= BASE;
        }
        Self { limbs }
    }

    pub fn from_u128(mut v: u128) -> Self {
        let mut limbs = Vec::new();
        let b = BASE as u128;
        while v > 0 {
            limbs.push((v % b) as u32);
            v /= b;
        }
        Self { limbs }
    }

    pub fn is_zero(&self) -> bool {
        self.limbs.is_empty()
    }

    pub fn is_one(&self) -> bool {
        self.limbs.len() == 1 && self.limbs[0] == 1
    }

    pub fn is_even(&self) -> bool {
        self.limbs.first().copied().unwrap_or(0) % 2 == 0
    }

    fn trim(&mut self) {
        while self.limbs.last() == Some(&0) {
            self.limbs.pop();
        }
    }

    pub fn from_str_dec(s: &str) -> Option<Self> {
        let s = s.trim_start_matches('0');
        if s.is_empty() {
            return Some(Self::zero());
        }
        if !s.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let mut limbs = Vec::with_capacity(s.len().div_ceil(BASE_DIGITS));
        let bytes = s.as_bytes();
        let mut end = bytes.len();
        while end > 0 {
            let start = end.saturating_sub(BASE_DIGITS);
            let mut val = 0u32;
            for &b in &bytes[start..end] {
                val = val * 10 + (b - b'0') as u32;
            }
            limbs.push(val);
            end = start;
        }
        let mut r = Self { limbs };
        r.trim();
        Some(r)
    }

    pub fn to_string_dec(&self) -> String {
        let Some(&top) = self.limbs.last() else {
            return "0".to_string();
        };
        let mut out = String::with_capacity(self.limbs.len() * BASE_DIGITS);
        out.push_str(&top.to_string());
        for &limb in self.limbs[..self.limbs.len() - 1].iter().rev() {
            out.push_str(&format!("{limb:09}"));
        }
        out
    }

    pub fn num_digits(&self) -> usize {
        let Some(&top) = self.limbs.last() else {
            return 1;
        };
        let top_d = if top >= 100_000_000 {
            9
        } else if top >= 10_000_000 {
            8
        } else if top >= 1_000_000 {
            7
        } else if top >= 100_000 {
            6
        } else if top >= 10_000 {
            5
        } else if top >= 1_000 {
            4
        } else if top >= 100 {
            3
        } else if top >= 10 {
            2
        } else {
            1
        };
        (self.limbs.len() - 1) * BASE_DIGITS + top_d
    }

    pub fn to_u64_opt(&self) -> Option<u64> {
        let v = self.to_u128_opt()?;
        u64::try_from(v).ok()
    }

    pub fn to_u128_opt(&self) -> Option<u128> {
        let mut v = 0u128;
        for &limb in self.limbs.iter().rev() {
            v = v.checked_mul(BASE as u128)?.checked_add(limb as u128)?;
        }
        Some(v)
    }

    pub fn pow10(n: usize) -> Self {
        let full = n / BASE_DIGITS;
        let rem = n % BASE_DIGITS;
        let mut limbs = vec![0u32; full + 1];
        limbs[full] = 10u32.pow(rem as u32);
        Self { limbs }
    }

    pub fn mul_pow10(&self, n: usize) -> Self {
        if self.is_zero() || n == 0 {
            return self.clone();
        }
        let full = n / BASE_DIGITS;
        let rem = n % BASE_DIGITS;
        let mul = 10u32.pow(rem as u32);
        let mut limbs = vec![0u32; full + self.limbs.len() + 1];
        let mut carry = 0u64;
        for (i, &l) in self.limbs.iter().enumerate() {
            let cur = (l as u64) * (mul as u64) + carry;
            limbs[full + i] = (cur % BASE) as u32;
            carry = cur / BASE;
        }
        limbs[full + self.limbs.len()] = carry as u32;
        let mut r = Self { limbs };
        r.trim();
        r
    }

    pub fn div_pow10(&self, n: usize) -> Self {
        if self.is_zero() || n == 0 {
            return self.clone();
        }
        let full = n / BASE_DIGITS;
        if full >= self.limbs.len() {
            return Self::zero();
        }
        let rem = n % BASE_DIGITS;
        if rem == 0 {
            return Self {
                limbs: self.limbs[full..].to_vec(),
            };
        }
        let d = 10u32.pow(rem as u32);
        let (q, _) = Self {
            limbs: self.limbs[full..].to_vec(),
        }
        .div_rem_u32(d);
        q
    }

    pub fn add(&self, other: &Self) -> Self {
        let n = self.limbs.len().max(other.limbs.len());
        let mut limbs = Vec::with_capacity(n + 1);
        let mut carry = 0u64;
        for i in 0..n {
            let a = self.limbs.get(i).copied().unwrap_or(0) as u64;
            let b = other.limbs.get(i).copied().unwrap_or(0) as u64;
            let s = a + b + carry;
            if s >= BASE {
                limbs.push((s - BASE) as u32);
                carry = 1;
            } else {
                limbs.push(s as u32);
                carry = 0;
            }
        }
        if carry > 0 {
            limbs.push(carry as u32);
        }
        Self { limbs }
    }

    pub fn add_u32(&self, v: u32) -> Self {
        if v == 0 {
            return self.clone();
        }
        let mut limbs = self.limbs.clone();
        let mut carry = v as u64;
        for l in &mut limbs {
            let s = (*l as u64) + carry;
            if s >= BASE {
                *l = (s - BASE) as u32;
                carry = 1;
            } else {
                *l = s as u32;
                carry = 0;
                break;
            }
        }
        if carry > 0 {
            limbs.push(carry as u32);
        }
        Self { limbs }
    }

    /// Requires `self >= other`.
    pub fn sub(&self, other: &Self) -> Self {
        debug_assert!(self >= other);
        if self <= other {
            return Self::zero();
        }
        let mut limbs = Vec::with_capacity(self.limbs.len());
        let mut borrow = 0i64;
        for (i, &limb) in self.limbs.iter().enumerate() {
            let a = limb as i64;
            let b = other.limbs.get(i).copied().unwrap_or(0) as i64;
            let mut d = a - b - borrow;
            if d < 0 {
                d += BASE as i64;
                borrow = 1;
            } else {
                borrow = 0;
            }
            limbs.push(d as u32);
        }
        let mut r = Self { limbs };
        r.trim();
        r
    }

    pub fn mul_u32(&self, m: u32) -> Self {
        if self.is_zero() || m == 0 {
            return Self::zero();
        }
        if m == 1 {
            return self.clone();
        }
        let mut limbs = Vec::with_capacity(self.limbs.len() + 1);
        let mut carry = 0u64;
        let m64 = m as u64;
        for &l in &self.limbs {
            let p = (l as u64) * m64 + carry;
            limbs.push((p % BASE) as u32);
            carry = p / BASE;
        }
        if carry > 0 {
            limbs.push(carry as u32);
        }
        Self { limbs }
    }

    pub fn mul(&self, other: &Self) -> Self {
        if self.is_zero() || other.is_zero() {
            return Self::zero();
        }
        let mut res = vec![0u64; self.limbs.len() + other.limbs.len()];
        for (i, &a) in self.limbs.iter().enumerate() {
            let a64 = a as u64;
            let mut carry = 0u64;
            for (j, &b) in other.limbs.iter().enumerate() {
                let cur = res[i + j] + a64 * (b as u64) + carry;
                res[i + j] = cur % BASE;
                carry = cur / BASE;
            }
            let mut k = i + other.limbs.len();
            while carry > 0 {
                let cur = res[k] + carry;
                res[k] = cur % BASE;
                carry = cur / BASE;
                k += 1;
            }
        }
        let mut r = Self {
            limbs: res.into_iter().map(|v| v as u32).collect(),
        };
        r.trim();
        r
    }

    pub fn div_rem_u32(&self, d: u32) -> (Self, u32) {
        assert!(d > 0);
        if self.is_zero() {
            return (Self::zero(), 0);
        }
        let d64 = d as u64;
        let mut q = vec![0u32; self.limbs.len()];
        let mut rem = 0u64;
        for i in (0..self.limbs.len()).rev() {
            let cur = rem * BASE + self.limbs[i] as u64;
            q[i] = (cur / d64) as u32;
            rem = cur % d64;
        }
        let mut r = Self { limbs: q };
        r.trim();
        (r, rem as u32)
    }

    pub fn div_rem(&self, d: &Self) -> (Self, Self) {
        assert!(!d.is_zero());
        match self.cmp(d) {
            Ordering::Less => return (Self::zero(), self.clone()),
            Ordering::Equal => return (Self::one(), Self::zero()),
            Ordering::Greater => {}
        }
        if d.limbs.len() == 1 {
            let (q, rem) = self.div_rem_u32(d.limbs[0]);
            return (q, Self::from_u64(rem as u64));
        }
        // Knuth-style long division in base 10^9 using binary search per quotient limb
        let n = d.limbs.len();
        let m = self.limbs.len() - n;
        // Normalize so top limb of d >= BASE / 2
        let norm = (BASE / (*d.limbs.last().unwrap() as u64 + 1)).max(1) as u32;
        let u = self.mul_u32(norm);
        let v = d.mul_u32(norm);
        let vn1 = *v.limbs.last().unwrap() as u64;
        let vn2 = v.limbs[v.limbs.len() - 2] as u64;

        let mut u_limbs = u.limbs;
        if u_limbs.len() <= m + n {
            u_limbs.resize(m + n + 1, 0);
        }
        let mut q_limbs = vec![0u32; m + 1];

        for j in (0..=m).rev() {
            let uj_n = u_limbs[j + n] as u64;
            let uj_n1 = u_limbs[j + n - 1] as u64;
            let uj_n2 = if n >= 2 { u_limbs[j + n - 2] as u64 } else { 0 };
            let num = uj_n * BASE + uj_n1;
            let mut qhat = (num / vn1).min(BASE - 1);
            let mut rhat = num - qhat * vn1;
            while rhat < BASE && qhat * vn2 > rhat * BASE + uj_n2 {
                qhat -= 1;
                rhat += vn1;
            }
            // Multiply and subtract qhat * v from u[j..=j+n]
            let mut borrow = 0i128;
            for i in 0..n {
                let p = (qhat as i128) * (v.limbs[i] as i128);
                let sub = (u_limbs[j + i] as i128) - (p % BASE as i128) - borrow;
                if sub < 0 {
                    let b = (-sub + BASE as i128 - 1) / BASE as i128;
                    u_limbs[j + i] = (sub + b * BASE as i128) as u32;
                    borrow = p / BASE as i128 + b;
                } else {
                    u_limbs[j + i] = sub as u32;
                    borrow = p / BASE as i128;
                }
            }
            let top = (u_limbs[j + n] as i128) - borrow;
            if top < 0 {
                // qhat was 1 too large: add back v
                qhat -= 1;
                let mut carry = 0u64;
                for i in 0..n {
                    let s = u_limbs[j + i] as u64 + v.limbs[i] as u64 + carry;
                    if s >= BASE {
                        u_limbs[j + i] = (s - BASE) as u32;
                        carry = 1;
                    } else {
                        u_limbs[j + i] = s as u32;
                        carry = 0;
                    }
                }
                u_limbs[j + n] = (top + BASE as i128 + carry as i128) as u32;
            } else {
                u_limbs[j + n] = top as u32;
            }
            q_limbs[j] = qhat as u32;
        }
        let mut q = Self { limbs: q_limbs };
        q.trim();
        let mut rem_norm = Self {
            limbs: u_limbs[..n].to_vec(),
        };
        rem_norm.trim();
        let (rem, _) = rem_norm.div_rem_u32(norm);
        (q, rem)
    }

    pub fn pow_u32(&self, mut exp: u32) -> Self {
        let mut base = self.clone();
        let mut acc = Self::one();
        while exp > 0 {
            if exp & 1 == 1 {
                acc = acc.mul(&base);
            }
            exp >>= 1;
            if exp > 0 {
                base = base.mul(&base);
            }
        }
        acc
    }

    pub fn gcd(mut a: Self, mut b: Self) -> Self {
        while !b.is_zero() {
            let (_, r) = a.div_rem(&b);
            a = b;
            b = r;
        }
        a
    }

    pub fn isqrt(&self) -> Self {
        if self.is_zero() {
            return Self::zero();
        }
        if self.limbs.len() == 1 {
            return Self::from_u64((self.limbs[0] as f64).sqrt().floor() as u64);
        }
        let digits = self.num_digits();
        let mut x = Self::pow10(digits.div_ceil(2));
        loop {
            let (q, _) = self.div_rem(&x);
            let next = x.add(&q).div_rem_u32(2).0;
            if next >= x {
                return x;
            }
            x = next;
        }
    }

    pub fn iroot(&self, k: u32) -> Self {
        if k <= 1 || self.is_zero() || self.is_one() {
            return self.clone();
        }
        if k == 2 {
            return self.isqrt();
        }
        let digits = self.num_digits();
        let mut x = Self::pow10(digits.div_ceil(k as usize));
        let km1 = k - 1;
        loop {
            let x_km1 = x.pow_u32(km1);
            if x_km1.is_zero() {
                return Self::zero();
            }
            let (q, _) = self.div_rem(&x_km1);
            let next = x.mul_u32(km1).add(&q).div_rem_u32(k).0;
            if next >= x {
                return x;
            }
            x = next;
        }
    }

    pub fn is_pow10(&self) -> Option<usize> {
        let &top = self.limbs.last()?;
        for &l in &self.limbs[..self.limbs.len() - 1] {
            if l != 0 {
                return None;
            }
        }
        let mut p = 1u32;
        for e in 0..BASE_DIGITS {
            if top == p {
                return Some((self.limbs.len() - 1) * BASE_DIGITS + e);
            }
            p *= 10;
        }
        None
    }
}

impl Ord for BigUint {
    fn cmp(&self, other: &Self) -> Ordering {
        self.limbs
            .len()
            .cmp(&other.limbs.len())
            .then_with(|| {
                for (a, b) in self.limbs.iter().rev().zip(other.limbs.iter().rev()) {
                    let c = a.cmp(b);
                    if c != Ordering::Equal {
                        return c;
                    }
                }
                Ordering::Equal
            })
    }
}

impl PartialOrd for BigUint {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

// ===========================================================================
// BigRat (exact reduced rational)
// ===========================================================================

#[derive(Clone, PartialEq, Eq)]
pub struct BigRat {
    pub neg: bool,
    pub num: BigUint,
    pub den: BigUint,
}

impl fmt::Debug for BigRat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_fraction_str())
    }
}

impl BigRat {
    pub fn zero() -> Self {
        Self {
            neg: false,
            num: BigUint::zero(),
            den: BigUint::one(),
        }
    }

    pub fn one() -> Self {
        Self {
            neg: false,
            num: BigUint::one(),
            den: BigUint::one(),
        }
    }

    pub fn from_i64(v: i64) -> Self {
        if v == 0 {
            return Self::zero();
        }
        Self {
            neg: v < 0,
            num: BigUint::from_u64(v.unsigned_abs()),
            den: BigUint::one(),
        }
    }

    pub fn from_i128(v: i128) -> Self {
        if v == 0 {
            return Self::zero();
        }
        Self {
            neg: v < 0,
            num: BigUint::from_u128(v.unsigned_abs()),
            den: BigUint::one(),
        }
    }

    pub fn new(neg: bool, num: BigUint, den: BigUint) -> Self {
        assert!(!den.is_zero());
        if num.is_zero() {
            return Self::zero();
        }
        if den.is_one() {
            return Self { neg, num, den };
        }
        let g = BigUint::gcd(num.clone(), den.clone());
        let (n, _) = num.div_rem(&g);
        let (d, _) = den.div_rem(&g);
        Self {
            neg,
            num: n,
            den: d,
        }
    }

    pub fn is_zero(&self) -> bool {
        self.num.is_zero()
    }

    pub fn is_int(&self) -> bool {
        self.den.is_one()
    }

    pub fn abs(&self) -> Self {
        Self {
            neg: false,
            num: self.num.clone(),
            den: self.den.clone(),
        }
    }

    pub fn neg(&self) -> Self {
        if self.is_zero() {
            Self::zero()
        } else {
            Self {
                neg: !self.neg,
                num: self.num.clone(),
                den: self.den.clone(),
            }
        }
    }

    pub fn add(&self, other: &Self) -> Self {
        if self.is_zero() {
            return other.clone();
        }
        if other.is_zero() {
            return self.clone();
        }
        let a = self.num.mul(&other.den);
        let b = other.num.mul(&self.den);
        let den = self.den.mul(&other.den);
        if self.neg == other.neg {
            Self::new(self.neg, a.add(&b), den)
        } else {
            match a.cmp(&b) {
                Ordering::Equal => Self::zero(),
                Ordering::Greater => Self::new(self.neg, a.sub(&b), den),
                Ordering::Less => Self::new(other.neg, b.sub(&a), den),
            }
        }
    }

    pub fn sub(&self, other: &Self) -> Self {
        self.add(&other.neg())
    }

    pub fn mul(&self, other: &Self) -> Self {
        if self.is_zero() || other.is_zero() {
            return Self::zero();
        }
        Self::new(
            self.neg != other.neg,
            self.num.mul(&other.num),
            self.den.mul(&other.den),
        )
    }

    pub fn div(&self, other: &Self) -> Result<Self, CalcError> {
        if other.is_zero() {
            return Err(CalcError(if self.is_zero() { ERR_UNDEF } else { ERR_DIV0 }));
        }
        if self.is_zero() {
            return Ok(Self::zero());
        }
        Ok(Self::new(
            self.neg != other.neg,
            self.num.mul(&other.den),
            self.den.mul(&other.num),
        ))
    }

    pub fn cmp_abs(&self, other: &Self) -> Ordering {
        if self.den == other.den {
            self.num.cmp(&other.num)
        } else {
            self.num.mul(&other.den).cmp(&other.num.mul(&self.den))
        }
    }

    pub fn floor_rat(&self) -> Self {
        if self.is_int() {
            return self.clone();
        }
        let (q, r) = self.num.div_rem(&self.den);
        if !self.neg {
            Self {
                neg: false,
                num: q,
                den: BigUint::one(),
            }
        } else {
            let mag = if r.is_zero() { q } else { q.add_u32(1) };
            Self {
                neg: !mag.is_zero(),
                num: mag,
                den: BigUint::one(),
            }
        }
    }

    pub fn ceil_rat(&self) -> Self {
        self.neg().floor_rat().neg()
    }

    pub fn trunc_rat(&self) -> Self {
        let (q, _) = self.num.div_rem(&self.den);
        if q.is_zero() {
            Self::zero()
        } else {
            Self {
                neg: self.neg,
                num: q,
                den: BigUint::one(),
            }
        }
    }

    /// Parse decimal string (`"123.45"`, `"-3e-5"`, `".5"`) or rational `"a/b"`.
    pub fn parse_str(text: &str) -> Option<Self> {
        let s = text.trim();
        if s.is_empty() || s.len() > 400 {
            return None;
        }
        if let Some((a, b)) = s.split_once('/') {
            let ra = Self::parse_decimal(a.trim())?;
            let rb = Self::parse_decimal(b.trim())?;
            return ra.div(&rb).ok();
        }
        Self::parse_decimal(s)
    }

    pub fn parse_decimal(text: &str) -> Option<Self> {
        let mut s = text.trim();
        if s.is_empty() {
            return None;
        }
        let mut neg = false;
        if let Some(rest) = s.strip_prefix('-') {
            neg = true;
            s = rest;
        } else if let Some(rest) = s.strip_prefix('+') {
            s = rest;
        }
        if s.is_empty() {
            return None;
        }
        let (mant_str, exp_part): (&str, i64) = if let Some(idx) = s.find(['e', 'E']) {
            let e_str = &s[idx + 1..];
            let e_val: i64 = e_str.parse().ok()?;
            (&s[..idx], e_val)
        } else {
            (s, 0)
        };
        let (ip, fp) = if let Some((a, b)) = mant_str.split_once('.') {
            (a, b)
        } else {
            (mant_str, "")
        };
        if ip.is_empty() && fp.is_empty() {
            return None;
        }
        if !ip.bytes().all(|b| b.is_ascii_digit()) || !fp.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        if ip.len().saturating_add(fp.len()) > 10200 {
            return None;
        }
        let mut digits = String::with_capacity(ip.len() + fp.len());
        digits.push_str(ip);
        digits.push_str(fp);
        let mant = BigUint::from_str_dec(&digits)?;
        if mant.is_zero() {
            return Some(Self::zero());
        }
        let total_exp = exp_part.saturating_sub(fp.len() as i64);
        if total_exp.unsigned_abs() > 10050 {
            return None;
        }
        if total_exp >= 0 {
            Some(Self::new(neg, mant.mul_pow10(total_exp as usize), BigUint::one()))
        } else {
            Some(Self::new(neg, mant, BigUint::pow10(total_exp.unsigned_abs() as usize)))
        }
    }

    pub fn to_i128_trunc(&self) -> Option<i128> {
        if self.is_zero() {
            return Some(0);
        }
        let (q, _) = if self.den.is_one() {
            (self.num.clone(), BigUint::zero())
        } else {
            self.num.div_rem(&self.den)
        };
        let mag = q.to_u128_opt()?;
        if !self.neg {
            i128::try_from(mag).ok()
        } else if mag == (i128::MAX as u128) + 1 {
            Some(i128::MIN)
        } else {
            i128::try_from(mag).ok().map(|v| -v)
        }
    }

    pub fn to_fraction_str(&self) -> String {
        let sign = if self.neg && !self.is_zero() { "-" } else { "" };
        if self.den.is_one() {
            format!("{sign}{}", self.num.to_string_dec())
        } else {
            format!("{sign}{}/{}", self.num.to_string_dec(), self.den.to_string_dec())
        }
    }

    pub fn to_f64(&self) -> f64 {
        if self.is_zero() {
            return 0.0;
        }
        let d = BigDec::from_rat(self, 20);
        let s = d.to_sci_f64_str();
        s.parse::<f64>().unwrap_or(if self.neg { f64::NEG_INFINITY } else { f64::INFINITY })
    }

    /// Estimate `floor(log10(|self|))` for non-zero rationals.
    pub fn approx_log10(&self) -> i64 {
        if self.is_zero() {
            return i64::MIN;
        }
        self.num.num_digits() as i64 - self.den.num_digits() as i64
    }

    /// Check overflow (`>= 10^10000`), underflow (`< 10^-10000` -> `0`), and `_tidy`.
    pub fn check(self) -> Result<Self, CalcError> {
        if self.is_zero() {
            return Ok(self);
        }
        let log = self.approx_log10();
        if log > 10000 {
            return Err(CalcError(ERR_OVERFLOW));
        }
        if log == 10000 {
            let limit = BigUint::pow10(10000).mul(&self.den);
            if self.num >= limit {
                return Err(CalcError(ERR_OVERFLOW));
            }
        }
        if log < -10000 {
            return Ok(Self::zero());
        }
        if log == -10000 {
            let lhs = self.num.mul_pow10(10000);
            if lhs < self.den {
                return Ok(Self::zero());
            }
        }
        // Keep denominators bounded like Python's `_tidy`
        if self.den.num_digits() > 121 || self.num.num_digits() > 10200 {
            let d = BigDec::from_rat(&self, 80);
            return Ok(d.to_rat());
        }
        Ok(self)
    }
}

impl Ord for BigRat {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self.neg, other.neg) {
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            (false, false) => self.cmp_abs(other),
            (true, true) => other.cmp_abs(self),
        }
    }
}

impl PartialOrd for BigRat {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

// ===========================================================================
// BigDec (high-precision decimal: (-1)^neg * mant * 10^exp)
// ===========================================================================

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BigDec {
    pub neg: bool,
    pub mant: BigUint,
    pub exp: i64,
}

impl BigDec {
    pub fn zero() -> Self {
        Self {
            neg: false,
            mant: BigUint::zero(),
            exp: 0,
        }
    }

    pub fn from_i64(v: i64) -> Self {
        if v == 0 {
            Self::zero()
        } else {
            Self {
                neg: v < 0,
                mant: BigUint::from_u64(v.unsigned_abs()),
                exp: 0,
            }
        }
    }

    pub fn is_zero(&self) -> bool {
        self.mant.is_zero()
    }

    pub fn abs(&self) -> Self {
        Self {
            neg: false,
            mant: self.mant.clone(),
            exp: self.exp,
        }
    }

    pub fn neg(&self) -> Self {
        if self.is_zero() {
            Self::zero()
        } else {
            Self {
                neg: !self.neg,
                mant: self.mant.clone(),
                exp: self.exp,
            }
        }
    }

    /// `floor(log10(|self|))` for non-zero decimal.
    pub fn adjusted(&self) -> i64 {
        if self.is_zero() {
            return 0;
        }
        self.mant.num_digits() as i64 - 1 + self.exp
    }

    pub fn normalize(&self) -> Self {
        if self.is_zero() {
            return Self::zero();
        }
        let s = self.mant.to_string_dec();
        let trimmed = s.trim_end_matches('0');
        let drop = s.len() - trimmed.len();
        if drop == 0 {
            return self.clone();
        }
        Self {
            neg: self.neg,
            mant: BigUint::from_str_dec(trimmed).unwrap_or_else(BigUint::zero),
            exp: self.exp + drop as i64,
        }
    }

    /// Round half up to `sig` significant digits.
    pub fn round_sig(&self, sig: usize) -> Self {
        if self.is_zero() {
            return Self::zero();
        }
        let nd = self.mant.num_digits();
        if nd <= sig {
            return self.clone();
        }
        let drop = nd - sig;
        let q = self.mant.div_pow10(drop);
        let rem_base = self.mant.sub(&q.mul_pow10(drop));
        let half = BigUint::from_u64(5).mul_pow10(drop - 1);
        let mant = if rem_base >= half { q.add_u32(1) } else { q };
        Self {
            neg: self.neg,
            mant,
            exp: self.exp + drop as i64,
        }
    }

    /// Round half up to `10^target_exp`.
    pub fn quantize(&self, target_exp: i64) -> Self {
        if self.is_zero() {
            return Self {
                neg: false,
                mant: BigUint::zero(),
                exp: target_exp,
            };
        }
        if self.exp == target_exp {
            return self.clone();
        }
        if self.exp > target_exp {
            let shift_u = (self.exp.saturating_sub(target_exp)) as usize;
            let shift = shift_u.min(10200);
            return Self {
                neg: self.neg,
                mant: self.mant.mul_pow10(shift),
                exp: self.exp.saturating_sub(shift as i64),
            };
        }
        let drop = (target_exp.saturating_sub(self.exp)) as usize;
        let nd = self.mant.num_digits();
        if drop > nd + 1 {
            return Self {
                neg: false,
                mant: BigUint::zero(),
                exp: target_exp,
            };
        }
        let q = self.mant.div_pow10(drop);
        let rem = self.mant.sub(&q.mul_pow10(drop));
        let half = BigUint::from_u64(5).mul_pow10(drop - 1);
        let mant = if rem >= half { q.add_u32(1) } else { q };
        if mant.is_zero() {
            Self {
                neg: false,
                mant,
                exp: target_exp,
            }
        } else {
            Self {
                neg: self.neg,
                mant,
                exp: target_exp,
            }
        }
    }

    pub fn from_rat(r: &BigRat, prec: usize) -> Self {
        if r.is_zero() {
            return Self::zero();
        }
        let nd = r.num.num_digits() as i64;
        let dd = r.den.num_digits() as i64;
        // We want `num * 10^shift / den` to have at least `prec + 2` digits
        let shift = (prec as i64 + 3) + dd - nd;
        let (q, rem) = if shift >= 0 {
            r.num.mul_pow10(shift as usize).div_rem(&r.den)
        } else {
            r.num.div_rem(&r.den.mul_pow10((-shift) as usize))
        };
        // Round to nearest based on 2*rem >= den
        let q_rounded = if !rem.is_zero() && rem.mul_u32(2) >= r.den {
            q.add_u32(1)
        } else {
            q
        };
        let d = Self {
            neg: r.neg,
            mant: q_rounded,
            exp: -shift,
        };
        d.round_sig(prec)
    }

    pub fn to_rat(&self) -> BigRat {
        if self.is_zero() {
            return BigRat::zero();
        }
        let norm = self.normalize();
        if norm.exp >= 0 {
            BigRat::new(
                norm.neg,
                norm.mant.mul_pow10(norm.exp as usize),
                BigUint::one(),
            )
        } else {
            BigRat::new(norm.neg, norm.mant, BigUint::pow10((-norm.exp) as usize))
        }
    }

    pub fn to_rat_keep(&self) -> Result<BigRat, CalcError> {
        if self.is_zero() {
            return Ok(BigRat::zero());
        }
        let r = self.round_sig(KEEP).normalize();
        if r.adjusted() >= 10000 {
            return Err(CalcError(ERR_OVERFLOW));
        }
        if r.adjusted() < -10000 {
            return Ok(BigRat::zero());
        }
        r.to_rat().check()
    }

    pub fn add(&self, other: &Self, prec: usize) -> Self {
        if self.is_zero() {
            return other.round_sig(prec);
        }
        if other.is_zero() {
            return self.round_sig(prec);
        }
        let a_adj = self.adjusted();
        let b_adj = other.adjusted();
        let max_adj = a_adj.max(b_adj);
        let cutoff = max_adj - (prec as i64) - 4;
        if a_adj < cutoff {
            return other.round_sig(prec);
        }
        if b_adj < cutoff {
            return self.round_sig(prec);
        }
        let min_exp = self.exp.min(other.exp).max(cutoff);
        let ma = self.quantize(min_exp).mant;
        let mb = other.quantize(min_exp).mant;
        let (neg, mant) = if self.neg == other.neg {
            (self.neg, ma.add(&mb))
        } else {
            match ma.cmp(&mb) {
                Ordering::Equal => return Self::zero(),
                Ordering::Greater => (self.neg, ma.sub(&mb)),
                Ordering::Less => (other.neg, mb.sub(&ma)),
            }
        };
        Self {
            neg,
            mant,
            exp: min_exp,
        }
        .round_sig(prec)
    }

    pub fn sub(&self, other: &Self, prec: usize) -> Self {
        self.add(&other.neg(), prec)
    }

    pub fn mul(&self, other: &Self, prec: usize) -> Self {
        if self.is_zero() || other.is_zero() {
            return Self::zero();
        }
        Self {
            neg: self.neg != other.neg,
            mant: self.mant.mul(&other.mant),
            exp: self.exp.saturating_add(other.exp),
        }
        .round_sig(prec)
    }

    pub fn div(&self, other: &Self, prec: usize) -> Result<Self, CalcError> {
        if other.is_zero() {
            return Err(CalcError(if self.is_zero() { ERR_UNDEF } else { ERR_DIV0 }));
        }
        if self.is_zero() {
            return Ok(Self::zero());
        }
        let nd = self.mant.num_digits() as i64;
        let dd = other.mant.num_digits() as i64;
        let shift = (prec as i64 + 3) + dd - nd;
        let (q, rem) = if shift >= 0 {
            self.mant.mul_pow10(shift as usize).div_rem(&other.mant)
        } else {
            self.mant
                .div_rem(&other.mant.mul_pow10((-shift) as usize))
        };
        let q = if !rem.is_zero() && rem.mul_u32(2) >= other.mant {
            q.add_u32(1)
        } else {
            q
        };
        Ok(Self {
            neg: self.neg != other.neg,
            mant: q,
            exp: self.exp.saturating_sub(other.exp).saturating_sub(shift),
        }
        .round_sig(prec))
    }

    pub fn div_u32(&self, d: u32, prec: usize) -> Self {
        self.div(&Self::from_i64(d as i64), prec)
            .unwrap_or_else(|_| Self::zero())
    }

    pub fn sqrt(&self, prec: usize) -> Result<Self, CalcError> {
        if self.neg && !self.is_zero() {
            return Err(CalcError(ERR_INVALID));
        }
        if self.is_zero() {
            return Ok(Self::zero());
        }
        // Make exponent even and large enough that `isqrt(mant * 10^shift)` has `prec + 2` digits
        let mut target_exp = self.exp;
        let mut shift = (2 * (prec as i64 + 3)) - (self.mant.num_digits() as i64);
        if shift < 0 {
            shift = 0;
        }
        if (target_exp - shift) % 2 != 0 {
            shift += 1;
        }
        target_exp -= shift;
        let scaled = self.mant.mul_pow10(shift as usize);
        let root = scaled.isqrt();
        Ok(Self {
            neg: false,
            mant: root,
            exp: target_exp / 2,
        }
        .round_sig(prec))
    }

    pub fn cmp_abs(&self, other: &Self) -> Ordering {
        if self.is_zero() && other.is_zero() {
            return Ordering::Equal;
        }
        if self.is_zero() {
            return Ordering::Less;
        }
        if other.is_zero() {
            return Ordering::Greater;
        }
        self.adjusted().cmp(&other.adjusted()).then_with(|| {
            let min_exp = self.exp.min(other.exp);
            let a = self.mant.mul_pow10((self.exp - min_exp) as usize);
            let b = other.mant.mul_pow10((other.exp - min_exp) as usize);
            a.cmp(&b)
        })
    }

    pub fn to_fixed_str(&self) -> String {
        if self.is_zero() {
            return "0".to_string();
        }
        let s = self.mant.to_string_dec();
        let sign = if self.neg { "-" } else { "" };
        let res = if self.exp >= 0 {
            format!("{s}{}", "0".repeat(self.exp as usize))
        } else {
            let frac = (-self.exp) as usize;
            if s.len() > frac {
                let split = s.len() - frac;
                let fp = s[split..].trim_end_matches('0');
                if fp.is_empty() {
                    s[..split].to_string()
                } else {
                    format!("{}.{fp}", &s[..split])
                }
            } else {
                let zeros = frac - s.len();
                let fp = format!("{}{s}", "0".repeat(zeros));
                let fp = fp.trim_end_matches('0');
                if fp.is_empty() {
                    "0".to_string()
                } else {
                    format!("0.{fp}")
                }
            }
        };
        if res == "0" {
            "0".to_string()
        } else {
            format!("{sign}{res}")
        }
    }

    /// Format like Python's `_sci(r)`: `"1.5e+3"` or `"1.e+16"`.
    pub fn to_calc_sci_str(&self) -> String {
        if self.is_zero() {
            return "0.e+0".to_string();
        }
        let s = self.mant.to_string_dec();
        let trimmed = s.trim_end_matches('0');
        let digits = if trimmed.is_empty() { "0" } else { trimmed };
        let e = self.adjusted();
        let sign = if self.neg { "-" } else { "" };
        let esign = if e >= 0 { "+" } else { "-" };
        let first = &digits[..1];
        let rest = &digits[1..];
        format!("{sign}{first}.{rest}e{esign}{}", e.unsigned_abs())
    }

    fn to_sci_f64_str(&self) -> String {
        if self.is_zero() {
            return "0".to_string();
        }
        let s = self.mant.to_string_dec();
        let sign = if self.neg { "-" } else { "" };
        format!("{sign}{s}e{}", self.exp)
    }

    pub fn to_fixed_with_places(&self, places: usize) -> String {
        let q = self.quantize(-(places as i64));
        if places == 0 {
            if q.is_zero() {
                return "0".to_string();
            }
            let sign = if q.neg { "-" } else { "" };
            return format!("{sign}{}", q.mant.to_string_dec());
        }
        let s = q.mant.to_string_dec();
        let sign = if q.neg && !q.is_zero() { "-" } else { "" };
        if s.len() > places {
            let split = s.len() - places;
            format!("{sign}{}.{}", &s[..split], &s[split..])
        } else {
            format!("{sign}0.{}{s}", "0".repeat(places - s.len()))
        }
    }
}

// ===========================================================================
// Formatting helpers matching `engine.py` & `scientific.py`
// ===========================================================================

pub fn group_int(digits: &str, sep: &str, size: usize) -> String {
    if digits.len() <= size {
        return digits.to_string();
    }
    let rem = digits.len() % size;
    let mut out = String::with_capacity(digits.len() + digits.len() / size * sep.len());
    let mut i = 0;
    if rem > 0 {
        out.push_str(&digits[..rem]);
        i = rem;
    }
    while i < digits.len() {
        if !out.is_empty() {
            out.push_str(sep);
        }
        out.push_str(&digits[i..i + size]);
        i += size;
    }
    out
}

pub fn apply_grouping(s: &str) -> String {
    let (neg, body) = match s.strip_prefix('-') {
        Some(b) => (true, b),
        None => (false, s),
    };
    if body.contains('e') {
        return if neg {
            format!("-{body}")
        } else {
            body.to_string()
        };
    }
    let prefix = if neg { "-" } else { "" };
    if let Some((ip, fp)) = body.split_once('.') {
        format!("{prefix}{}.{fp}", group_int(ip, ",", 3))
    } else {
        format!("{prefix}{}", group_int(body, ",", 3))
    }
}

pub fn entry_text(entry: &str) -> String {
    let (neg, body) = match entry.strip_prefix('-') {
        Some(b) => (true, b),
        None => (false, entry),
    };
    let (mant, exp_opt) = match body.split_once('e') {
        Some((m, e)) => (m, Some(e)),
        None => (body, None),
    };
    let prefix = if neg { "-" } else { "" };
    let grouped = if let Some((ip, fp)) = mant.split_once('.') {
        format!("{prefix}{}.{fp}", group_int(ip, ",", 3))
    } else {
        format!("{prefix}{}", group_int(mant, ",", 3))
    };
    if let Some(ex) = exp_opt {
        format!("{grouped}e{ex}")
    } else {
        grouped
    }
}

pub fn fmt_number(fr: &BigRat, sig: usize, group: bool) -> String {
    if fr.is_zero() {
        return "0".to_string();
    }
    let neg = fr.neg;
    let abs_fr = fr.abs();
    let d = BigDec::from_rat(&abs_fr, 100);
    let a0 = d.adjusted();
    let r = d.quantize(a0 - (sig as i64) + 1).normalize();
    let a = r.adjusted();
    let s = if a >= sig as i64 {
        r.to_calc_sci_str()
    } else if a >= 0 {
        r.to_fixed_str()
    } else {
        let zeros = -a - 1;
        let places = (-r.exp).max(0) as usize;
        if r.to_rat() == abs_fr && places <= sig {
            r.to_fixed_str()
        } else if zeros <= 2 {
            d.quantize(-(sig as i64)).to_fixed_str()
        } else {
            r.to_calc_sci_str()
        }
    };
    let signed = if neg && s != "0" { format!("-{s}") } else { s };
    if group {
        apply_grouping(&signed)
    } else {
        signed
    }
}

pub fn fmt_sci_number(fr: &BigRat, fe: bool) -> String {
    if !fe {
        return fmt_number(fr, SCI_DIGITS, true);
    }
    if fr.is_zero() {
        return "0.e+0".to_string();
    }
    let d = BigDec::from_rat(&fr.abs(), SCI_DIGITS + 8)
        .round_sig(SCI_DIGITS)
        .normalize();
    let s = d.to_calc_sci_str();
    if fr.neg {
        format!("-{s}")
    } else {
        s
    }
}

pub fn fmt_money(fr: &BigRat, places: usize) -> String {
    let d = BigDec::from_rat(fr, 40);
    let s = d.to_fixed_with_places(places);
    apply_grouping(&s)
}

pub fn fmt_rate(fr: &BigRat) -> String {
    let d = BigDec::from_rat(fr, 30);
    let places = if *fr >= BigRat::one() {
        4
    } else {
        ((-d.adjusted()).saturating_add(3).clamp(4, 20)) as usize
    };
    let q = d.quantize(-(places as i64));
    let mut s = q.to_fixed_with_places(places);
    if s.contains('.') {
        s = s.trim_end_matches('0').trim_end_matches('.').to_string();
    }
    apply_grouping(&s)
}

pub fn parse_number(text: &str) -> Option<BigRat> {
    let t: String = text
        .trim()
        .replace(',', "")
        .replace([' ', '\u{00a0}', '\u{202f}'], "")
        .replace(MINUS_SIGN, "-");
    if t.is_empty() || t.len() > 200 {
        return None;
    }
    let fr = BigRat::parse_decimal(&t)?;
    fr.check().ok()
}

// ===========================================================================
// High-precision transcendental functions (matching `scientific.py`)
// ===========================================================================

fn atan_inv_dec(n: u32, prec: usize) -> BigDec {
    let p = prec + 8;
    let one = BigDec::from_i64(1);
    let x = one.div_u32(n, p);
    let n2 = (n as u64) * (n as u64);
    let mut term = x.clone();
    let mut s = x;
    let mut k = 1u32;
    let eps_exp = -(p as i64);
    while !term.is_zero() && term.adjusted() >= eps_exp {
        term = term.div(&BigDec::from_i64(n2 as i64), p).unwrap().neg();
        k += 2;
        s = s.add(&term.div_u32(k, p), p);
    }
    s.round_sig(prec)
}

pub fn pi_dec(prec: usize) -> BigDec {
    static PI_CACHE: OnceLock<BigDec> = OnceLock::new();
    let pi80 = PI_CACHE.get_or_init(|| {
        let p = 84;
        let a = atan_inv_dec(5, p).mul(&BigDec::from_i64(16), p);
        let b = atan_inv_dec(239, p).mul(&BigDec::from_i64(4), p);
        a.sub(&b, 80)
    });
    pi80.round_sig(prec)
}

pub fn pi_frac() -> BigRat {
    static PI_F: OnceLock<BigRat> = OnceLock::new();
    PI_F.get_or_init(|| pi_dec(72).to_rat_keep().unwrap()).clone()
}

pub fn ln10_dec(prec: usize) -> BigDec {
    static LN10_CACHE: OnceLock<BigDec> = OnceLock::new();
    let ln10_80 = LN10_CACHE.get_or_init(|| {
        // ln(10) = 2 * atanh(9/11) = ... better: ln(10) = 2*ln(2) + ln(5/2) via atanh
        // Use: 10 = (5/4)^10 ... simplest & super fast: ln(2) = 2*atanh(1/3), ln(5/4) = 2*atanh(1/9)
        // ln(10) = 3*ln(2) + ln(5/4)
        let p = 86;
        let ln2 = atanh_inv_dec(3, p).mul(&BigDec::from_i64(2), p);
        let ln5_4 = atanh_inv_dec(9, p).mul(&BigDec::from_i64(2), p);
        ln2.mul(&BigDec::from_i64(3), p).add(&ln5_4, 80)
    });
    ln10_80.round_sig(prec)
}

fn atanh_inv_dec(n: u32, prec: usize) -> BigDec {
    let p = prec + 8;
    let x = BigDec::from_i64(1).div_u32(n, p);
    let n2 = BigDec::from_i64((n as i64) * (n as i64));
    let mut term = x.clone();
    let mut s = x;
    let mut k = 1u32;
    let eps_exp = -(p as i64);
    while !term.is_zero() && term.adjusted() >= eps_exp {
        term = term.div(&n2, p).unwrap();
        k += 2;
        s = s.add(&term.div_u32(k, p), p);
    }
    s.round_sig(prec)
}

pub fn dec_exp(x: &BigDec, prec: usize) -> Result<BigDec, CalcError> {
    if x.is_zero() {
        return Ok(BigDec::from_i64(1));
    }
    if !x.neg && x.adjusted() >= 5 {
        return Err(CalcError(ERR_OVERFLOW));
    }
    // Check |x| > 23100
    let limit = BigDec::from_i64(23100);
    if x.cmp_abs(&limit) == Ordering::Greater {
        return if x.neg {
            Ok(BigDec::zero())
        } else {
            Err(CalcError(ERR_OVERFLOW))
        };
    }
    let p = prec + 12;
    // Halve x until |x| < 0.05
    let mut r = x.clone();
    let mut halvings = 0u32;
    let thresh = BigDec {
        neg: false,
        mant: BigUint::from_u64(5),
        exp: -2,
    };
    while r.cmp_abs(&thresh) == Ordering::Greater {
        r = r.div_u32(2, p);
        halvings += 1;
    }
    let mut term = BigDec::from_i64(1);
    let mut sum = term.clone();
    let mut k = 0u32;
    let eps_exp = -(p as i64);
    while !term.is_zero() && term.adjusted() >= eps_exp {
        k += 1;
        term = term.mul(&r, p).div_u32(k, p);
        sum = sum.add(&term, p);
    }
    for _ in 0..halvings {
        sum = sum.mul(&sum, p);
    }
    Ok(sum.round_sig(prec))
}

pub fn dec_ln(x: &BigDec, prec: usize) -> Result<BigDec, CalcError> {
    if x.is_zero() || x.neg {
        return Err(CalcError(ERR_INVALID));
    }
    let p = prec + 12;
    // Scale x = m * 10^e where m in [1, 10)
    let e = x.adjusted();
    let mut m = BigDec {
        neg: false,
        mant: x.mant.clone(),
        exp: x.exp - e,
    }
    .round_sig(p);
    // Repeated square roots until |m - 1| < 0.05
    let one = BigDec::from_i64(1);
    let thresh = BigDec {
        neg: false,
        mant: BigUint::from_u64(5),
        exp: -2,
    };
    let mut sqrts = 0u32;
    while m.sub(&one, p).cmp_abs(&thresh) == Ordering::Greater {
        m = m.sqrt(p)?;
        sqrts += 1;
    }
    // ln(m) = 2 * atanh((m - 1) / (m + 1))
    let num = m.sub(&one, p);
    let den = m.add(&one, p);
    let y = num.div(&den, p)?;
    let y2 = y.mul(&y, p);
    let mut term = y.clone();
    let mut sum = y;
    let mut k = 1u32;
    let eps_exp = -(p as i64);
    while !term.is_zero() && term.adjusted() >= eps_exp {
        term = term.mul(&y2, p);
        k += 2;
        sum = sum.add(&term.div_u32(k, p), p);
    }
    let scale = BigDec::from_i64(1i64 << (sqrts + 1));
    let ln_m = sum.mul(&scale, p);
    let total = if e != 0 {
        ln_m.add(&ln10_dec(p).mul(&BigDec::from_i64(e), p), p)
    } else {
        ln_m
    };
    Ok(total.round_sig(prec))
}

pub fn e_frac() -> BigRat {
    static E_F: OnceLock<BigRat> = OnceLock::new();
    E_F.get_or_init(|| dec_exp(&BigDec::from_i64(1), WORK + 4).unwrap().to_rat_keep().unwrap())
        .clone()
}

fn dec_sin_series(x: &BigDec, prec: usize) -> BigDec {
    let p = prec + 10;
    let x2 = x.mul(x, p);
    let mut term = x.clone();
    let mut s = x.clone();
    let mut k = 1u64;
    let eps_exp = -(p as i64);
    while !term.is_zero() && term.adjusted() >= eps_exp {
        let denom = (k + 1) * (k + 2);
        term = term
            .mul(&x2, p)
            .div(&BigDec::from_i64(denom as i64), p)
            .unwrap()
            .neg();
        k += 2;
        s = s.add(&term, p);
    }
    s.round_sig(prec)
}

fn dec_cos_series(x: &BigDec, prec: usize) -> BigDec {
    let p = prec + 10;
    let x2 = x.mul(x, p);
    let mut term = BigDec::from_i64(1);
    let mut s = term.clone();
    let mut k = 0u64;
    let eps_exp = -(p as i64);
    while !term.is_zero() && term.adjusted() >= eps_exp {
        let denom = (k + 1) * (k + 2);
        term = term
            .mul(&x2, p)
            .div(&BigDec::from_i64(denom as i64), p)
            .unwrap()
            .neg();
        k += 2;
        s = s.add(&term, p);
    }
    s.round_sig(prec)
}

fn dec_atan(x: &BigDec, prec: usize) -> BigDec {
    if x.is_zero() {
        return BigDec::zero();
    }
    if x.neg {
        return dec_atan(&x.abs(), prec).neg();
    }
    let p = prec + 10;
    let one = BigDec::from_i64(1);
    if x.cmp_abs(&one) == Ordering::Greater {
        let half_pi = pi_dec(p).div_u32(2, p);
        let inv = one.div(x, p).unwrap();
        return half_pi.sub(&dec_atan(&inv, p), prec);
    }
    let mut cur = x.clone();
    let mut halvings = 0u32;
    let thresh = BigDec {
        neg: false,
        mant: BigUint::from_u64(1),
        exp: -1,
    };
    while cur.cmp_abs(&thresh) == Ordering::Greater {
        let sq = one.add(&cur.mul(&cur, p), p).sqrt(p).unwrap();
        cur = cur.div(&one.add(&sq, p), p).unwrap();
        halvings += 1;
    }
    let x2 = cur.mul(&cur, p);
    let mut term = cur.clone();
    let mut s = cur;
    let mut k = 1u32;
    let eps_exp = -(p as i64);
    while !term.is_zero() && term.adjusted() >= eps_exp {
        term = term.mul(&x2, p).neg();
        k += 2;
        s = s.add(&term.div_u32(k, p), p);
    }
    s.mul(&BigDec::from_i64(1i64 << halvings), prec)
}

pub fn frac_sqrt(fr: &BigRat) -> Result<BigRat, CalcError> {
    if fr.neg && !fr.is_zero() {
        return Err(CalcError(ERR_INVALID));
    }
    if fr.is_zero() {
        return Ok(BigRat::zero());
    }
    let rn = fr.num.isqrt();
    let rd = fr.den.isqrt();
    if rn.mul(&rn) == fr.num && rd.mul(&rd) == fr.den {
        return Ok(BigRat::new(false, rn, rd));
    }
    let d = BigDec::from_rat(fr, 68);
    let sq = d.sqrt(64)?;
    sq.to_rat().check()
}

pub fn std_binary(a: &BigRat, op: &str, b: &BigRat) -> Result<BigRat, CalcError> {
    let r = match op {
        "+" | "-" => {
            let mut r = if op == "+" { a.add(b) } else { a.sub(b) };
            // Residue of a 64-digit sqrt cancelling out (√2² − 2)
            if !r.is_zero() && r.den.num_digits() > 30 {
                let max_ab = if a.cmp_abs(b) == Ordering::Greater {
                    a.abs()
                } else {
                    b.abs()
                };
                if r.approx_log10() + 58 < max_ab.approx_log10() {
                    r = BigRat::zero();
                }
            }
            r
        }
        "*" => a.mul(b),
        "/" => a.div(b)?,
        _ => return Err(CalcError(ERR_INVALID)),
    };
    r.check()
}

pub fn std_unary(kind: &str, x: &BigRat) -> Result<BigRat, CalcError> {
    match kind {
        "sqrt" => frac_sqrt(x)?.check(),
        "sqr" => x.mul(x).check(),
        "recip" => BigRat::one().div(x)?.check(),
        "negate" => Ok(x.neg()),
        _ => Err(CalcError(ERR_INVALID)),
    }
}

fn snap_dec(d: BigDec) -> BigDec {
    if !d.is_zero() && d.adjusted() < -((WORK as i64) - 8) {
        BigDec::zero()
    } else {
        d
    }
}

fn to_angle_unit(rad: &BigDec, unit: &str) -> Result<BigRat, CalcError> {
    let p = WORK + 8;
    let d = match unit {
        "DEG" => rad.mul(&BigDec::from_i64(180), p).div(&pi_dec(p), p)?,
        "GRAD" => rad.mul(&BigDec::from_i64(200), p).div(&pi_dec(p), p)?,
        _ => rad.clone(),
    };
    d.to_rat_keep()
}

/// Radian input that is a non-zero multiple of pi/2 to within the precision a stored
/// value keeps (`KEEP` significant digits): returns the quarter-turn index mod 4.
/// Stored values (the pi key included) carry `KEEP` digits, so without this snap
/// sin(pi) showed a residual like -6.2e-46 and tan(pi/2) a huge number instead of an error.
fn rad_quarter_turn(d: &BigDec, pi: &BigDec, p: usize) -> Option<u32> {
    if d.is_zero() {
        return None;
    }
    let half_pi = pi.div_u32(2, p);
    let q = d.div(&half_pi, p).ok()?;
    let k = q.add(&BigDec::from_rat(&BigRat::new(false, BigUint::one(), BigUint::from_u64(2)), p), p)
        .to_rat()
        .floor_rat();
    if k.is_zero() {
        return None;
    }
    let resid = d.sub(&half_pi.mul(&BigDec::from_rat(&k, p), p), p);
    if !resid.is_zero() && resid.adjusted() > d.adjusted() - (KEEP as i64 - 2) {
        return None;
    }
    let (_, r) = k.num.div_rem_u32(4);
    Some(if k.neg { (4 - r) % 4 } else { r })
}

type TrigPair = (Result<BigRat, BigDec>, Result<BigRat, BigDec>);

fn sin_cos_exact_or_dec(x: &BigRat, unit: &str) -> Result<TrigPair, CalcError> {
    let p = WORK + 10;
    let pi = pi_dec(p);
    let two_pi = pi.mul(&BigDec::from_i64(2), p);
    let full = match unit {
        "DEG" => Some(BigRat::from_i64(360)),
        "GRAD" => Some(BigRat::from_i64(400)),
        _ => None,
    };
    let mut rad = if let Some(full) = full {
        if x.approx_log10() > 400 {
            return Err(CalcError(ERR_INVALID));
        }
        let q = x.div(&full)?.floor_rat();
        let r = x.sub(&full.mul(&q));
        let turn = r.div(&full)?; // 0 <= turn < 1
        let t4 = turn.mul(&BigRat::from_i64(4));
        if t4.is_int() {
            if let Some(q_idx) = t4.num.to_u64_opt() {
                let (s, c) = match q_idx % 4 {
                    0 => (BigRat::zero(), BigRat::one()),
                    1 => (BigRat::one(), BigRat::zero()),
                    2 => (BigRat::zero(), BigRat::from_i64(-1)),
                    _ => (BigRat::from_i64(-1), BigRat::zero()),
                };
                return Ok((Ok(s), Ok(c)));
            }
        }
        two_pi.mul(&BigDec::from_rat(&turn, p), p)
    } else {
        let d = BigDec::from_rat(x, p);
        if d.adjusted() > 40 {
            return Err(CalcError(ERR_INVALID));
        }
        if let Some(q_idx) = rad_quarter_turn(&d, &pi, p) {
            let (s, c) = match q_idx {
                0 => (BigRat::zero(), BigRat::one()),
                1 => (BigRat::one(), BigRat::zero()),
                2 => (BigRat::zero(), BigRat::from_i64(-1)),
                _ => (BigRat::from_i64(-1), BigRat::zero()),
            };
            return Ok((Ok(s), Ok(c)));
        }
        // d - 2pi * floor(d / 2pi)
        let q_dec = d.div(&two_pi, p)?;
        let q_rat = q_dec.to_rat().floor_rat();
        let q_int = BigDec::from_rat(&q_rat, p);
        d.sub(&two_pi.mul(&q_int, p), p)
    };
    if !rad.neg && rad.cmp_abs(&pi) == Ordering::Greater {
        rad = rad.sub(&two_pi, p);
    }
    let s = snap_dec(dec_sin_series(&rad, p));
    let c = snap_dec(dec_cos_series(&rad, p));
    Ok((Err(s), Err(c)))
}

pub fn sci_trig(name: &str, x: &BigRat, unit: &str) -> Result<BigRat, CalcError> {
    let (s, c) = sin_cos_exact_or_dec(x, unit)?;
    match (s, c) {
        (Ok(sr), Ok(cr)) => {
            let one = BigRat::one();
            let (num, den) = match name {
                "sin" => (sr, one),
                "cos" => (cr, one),
                "tan" => (sr, cr),
                "sec" => (one, cr),
                "csc" => (one, sr),
                "cot" => (cr, sr),
                _ => return Err(CalcError(ERR_INVALID)),
            };
            if den.is_zero() {
                return Err(CalcError(ERR_INVALID));
            }
            num.div(&den)?.check()
        }
        (Err(sd), Err(cd)) => {
            let p = WORK + 8;
            let one = BigDec::from_i64(1);
            let (num, den) = match name {
                "sin" => (sd, one),
                "cos" => (cd, one),
                "tan" => (sd, cd),
                "sec" => (one, cd),
                "csc" => (one, sd),
                "cot" => (cd, sd),
                _ => return Err(CalcError(ERR_INVALID)),
            };
            if den.is_zero() {
                return Err(CalcError(ERR_INVALID));
            }
            num.div(&den, p)?.to_rat_keep()
        }
        _ => unreachable!(),
    }
}

pub fn sci_atrig(mut name: &str, x: &BigRat, unit: &str) -> Result<BigRat, CalcError> {
    let mut val = x.clone();
    if name == "asec" || name == "acsc" {
        if val.is_zero() {
            return Err(CalcError(ERR_INVALID));
        }
        val = BigRat::one().div(&val)?;
        name = if name == "asec" { "acos" } else { "asin" };
    }
    let p = WORK + 10;
    let pi = pi_dec(p);
    let half_pi = pi.div_u32(2, p);
    if name == "acot" {
        if val.is_zero() {
            return to_angle_unit(&half_pi, unit);
        }
        let inv = BigDec::from_i64(1).div(&BigDec::from_rat(&val, p), p)?;
        let mut r = dec_atan(&inv, p);
        if val.neg {
            r = r.add(&pi, p);
        }
        return to_angle_unit(&r, unit);
    }
    if name == "atan" {
        return to_angle_unit(&dec_atan(&BigDec::from_rat(&val, p), p), unit);
    }
    let one_r = BigRat::one();
    if val.abs() > one_r {
        return Err(CalcError(ERR_INVALID));
    }
    let mut a = if val.abs() == one_r {
        if val.neg {
            half_pi.neg()
        } else {
            half_pi.clone()
        }
    } else {
        let d = BigDec::from_rat(&val, p);
        let one_d = BigDec::from_i64(1);
        let rad = one_d.sub(&d.mul(&d, p), p);
        if rad.is_zero() || rad.neg {
            if val.neg {
                half_pi.neg()
            } else {
                half_pi.clone()
            }
        } else {
            dec_atan(&d.div(&rad.sqrt(p)?, p)?, p)
        }
    };
    if name == "acos" {
        a = half_pi.sub(&a, p);
    }
    to_angle_unit(&a, unit)
}

pub fn sci_hyp(mut name: &str, x: &BigRat) -> Result<BigRat, CalcError> {
    let p = WORK + 10;
    let mut val = x.clone();
    if matches!(name, "sinh" | "cosh" | "tanh" | "sech" | "csch" | "coth") {
        if val.abs() > BigRat::from_i64(23100) {
            return match name {
                "tanh" | "coth" => Ok(BigRat::from_i64(if val.neg { -1 } else { 1 })),
                "sech" | "csch" => Ok(BigRat::zero()),
                _ => Err(CalcError(ERR_OVERFLOW)),
            };
        }
        let d = BigDec::from_rat(&val, p);
        let ep = dec_exp(&d, p)?;
        let em = dec_exp(&d.neg(), p)?;
        let sh = if val.is_zero() {
            BigDec::zero()
        } else {
            ep.sub(&em, p).div_u32(2, p)
        };
        let ch = ep.add(&em, p).div_u32(2, p);
        let one = BigDec::from_i64(1);
        let (num, den) = match name {
            "sinh" => (sh, one),
            "cosh" => (ch, one),
            "tanh" => (sh, ch),
            "sech" => (one, ch),
            "csch" => (one, sh),
            "coth" => (ch, sh),
            _ => unreachable!(),
        };
        if den.is_zero() {
            return Err(CalcError(ERR_INVALID));
        }
        return num.div(&den, p)?.to_rat_keep();
    }
    if matches!(name, "asech" | "acsch" | "acoth") {
        if val.is_zero() {
            return Err(CalcError(ERR_INVALID));
        }
        val = BigRat::one().div(&val)?;
        name = match name {
            "asech" => "acosh",
            "acsch" => "asinh",
            "acoth" => "atanh",
            _ => unreachable!(),
        };
    }
    let d = BigDec::from_rat(&val, p);
    let one = BigDec::from_i64(1);
    match name {
        "asinh" => {
            let a = d.abs();
            let r = dec_ln(&a.add(&a.mul(&a, p).add(&one, p).sqrt(p)?, p), p)?;
            let r = if val.neg { r.neg() } else { r };
            r.to_rat_keep()
        }
        "acosh" => {
            if val < BigRat::one() {
                return Err(CalcError(ERR_INVALID));
            }
            let r = dec_ln(&d.add(&d.mul(&d, p).sub(&one, p).sqrt(p)?, p), p)?;
            r.to_rat_keep()
        }
        "atanh" => {
            if val.abs() >= BigRat::one() {
                return Err(CalcError(ERR_INVALID));
            }
            let ratio = one.add(&d, p).div(&one.sub(&d, p), p)?;
            dec_ln(&ratio, p)?.div_u32(2, p).to_rat_keep()
        }
        _ => Err(CalcError(ERR_INVALID)),
    }
}

pub fn sci_ln(x: &BigRat) -> Result<BigRat, CalcError> {
    if x.is_zero() || x.neg {
        return Err(CalcError(ERR_INVALID));
    }
    if *x == BigRat::one() {
        return Ok(BigRat::zero());
    }
    let p = WORK + 10;
    dec_ln(&BigDec::from_rat(x, p), p)?.to_rat_keep()
}

pub fn sci_log10(x: &BigRat) -> Result<BigRat, CalcError> {
    if x.is_zero() || x.neg {
        return Err(CalcError(ERR_INVALID));
    }
    if x.den.is_one() {
        if let Some(e) = x.num.is_pow10() {
            return Ok(BigRat::from_i64(e as i64));
        }
    }
    if x.num.is_one() {
        if let Some(e) = x.den.is_pow10() {
            return Ok(BigRat::from_i64(-(e as i64)));
        }
    }
    let p = WORK + 10;
    dec_ln(&BigDec::from_rat(x, p), p)?
        .div(&ln10_dec(p), p)?
        .to_rat_keep()
}

pub fn sci_log_base(x: &BigRat, b: &BigRat) -> Result<BigRat, CalcError> {
    if x.is_zero() || x.neg || b.is_zero() || b.neg || *b == BigRat::one() {
        return Err(CalcError(ERR_INVALID));
    }
    let p = WORK + 10;
    let den = dec_ln(&BigDec::from_rat(b, p), p)?;
    if den.is_zero() {
        return Err(CalcError(ERR_INVALID));
    }
    dec_ln(&BigDec::from_rat(x, p), p)?
        .div(&den, p)?
        .to_rat_keep()
}

pub fn sci_exp(x: &BigRat) -> Result<BigRat, CalcError> {
    if *x > BigRat::from_i64(23100) {
        return Err(CalcError(ERR_OVERFLOW));
    }
    if x.is_zero() {
        return Ok(BigRat::one());
    }
    if *x < BigRat::from_i64(-23100) {
        return Ok(BigRat::zero());
    }
    let p = WORK + 10;
    dec_exp(&BigDec::from_rat(x, p), p)?.to_rat_keep()
}

pub fn sci_power(a: &BigRat, b: &BigRat) -> Result<BigRat, CalcError> {
    if b.is_int() {
        if a.is_zero() {
            if b.neg {
                return Err(CalcError(ERR_DIV0));
            }
            return Ok(if b.is_zero() { BigRat::one() } else { BigRat::zero() });
        }
        if b.is_zero() {
            return Ok(BigRat::one());
        }
        let one = BigRat::one();
        if a.abs() == one {
            return Ok(if a.neg && !b.num.is_even() {
                BigRat::from_i64(-1)
            } else {
                one
            });
        }
        let mag_gt_1 = a.abs() > one;
        let Some(e) = b.num.to_u64_opt() else {
            return if (!b.neg) == mag_gt_1 {
                Err(CalcError(ERR_OVERFLOW))
            } else {
                Ok(BigRat::zero())
            };
        };
        // Fast overflow/underflow guard for integer bases >= 2 (e.g. 999999^5000, 999999^999999, 10^5000^9999)
        if a.den.is_one() {
            let d = a.num.num_digits() as u64;
            let min_log10 = ((d.saturating_sub(1)) as f64).max(std::f64::consts::LOG10_2);
            if (e as f64) * min_log10 > 10050.0 {
                return if !b.neg {
                    Err(CalcError(ERR_OVERFLOW))
                } else {
                    Ok(BigRat::zero())
                };
            }
        }
        let digits = a.num.num_digits().max(a.den.num_digits()) as u64;
        // Exact integer exponentiation only when result limbs stay bounded (< ~10,200 digits)
        if e <= 40_000 && e.saturating_mul(digits) <= 10_200 {
            let e32 = e as u32;
            let num_p = a.num.pow_u32(e32);
            let den_p = a.den.pow_u32(e32);
            let sign = a.neg && (e32 % 2 == 1);
            let r = if b.neg {
                BigRat::new(sign, den_p, num_p)
            } else {
                BigRat::new(sign, num_p, den_p)
            };
            return r.check();
        }
        // Fallback for large integer exponent on rationals close to 1 (e.g. 1.0001^9999)
        let p = WORK + 10;
        let abs_a = a.abs();
        let la = dec_ln(&BigDec::from_rat(&abs_a, p), p)?.mul(&BigDec::from_rat(b, p), p);
        if la.cmp_abs(&BigDec::from_i64(23100)) == Ordering::Greater {
            return if la.neg {
                Ok(BigRat::zero())
            } else {
                Err(CalcError(ERR_OVERFLOW))
            };
        }
        let mut r = dec_exp(&la, p)?.to_rat_keep()?;
        if a.neg && !b.num.is_even() {
            r = r.neg();
        }
        return r.check();
    }
    if a.is_zero() {
        if b.neg {
            return Err(CalcError(ERR_DIV0));
        }
        return Ok(BigRat::zero());
    }
    let neg_a = a.neg;
    let abs_a = a.abs();
    if neg_a && b.den.is_even() {
        return Err(CalcError(ERR_INVALID));
    }
    if b.den == BigUint::from_u64(2) {
        let sq = frac_sqrt(&abs_a)?;
        let exp_int = BigRat {
            neg: b.neg,
            num: b.num.clone(),
            den: BigUint::one(),
        };
        let r = sci_power(&sq, &exp_int)?;
        return Ok(if neg_a && !b.num.is_even() { r.neg() } else { r });
    }
    let p = WORK + 10;
    let la = dec_ln(&BigDec::from_rat(&abs_a, p), p)?.mul(&BigDec::from_rat(b, p), p);
    if la.cmp_abs(&BigDec::from_i64(23100)) == Ordering::Greater {
        return if la.neg {
            Ok(BigRat::zero())
        } else {
            Err(CalcError(ERR_OVERFLOW))
        };
    }
    let mut r = dec_exp(&la, p)?.to_rat_keep()?;
    if b.num.is_one() {
        if let Some(k) = b.den.to_u64_opt() {
            if k <= 1000 {
                let k32 = k as u32;
                let rn = abs_a.num.iroot(k32);
                let rd = abs_a.den.iroot(k32);
                if rn.pow_u32(k32) == abs_a.num && rd.pow_u32(k32) == abs_a.den {
                    r = if b.neg {
                        BigRat::new(false, rd, rn)
                    } else {
                        BigRat::new(false, rn, rd)
                    };
                }
            }
        }
    }
    if neg_a && !b.num.is_even() {
        r = r.neg();
    }
    r.check()
}

pub fn sci_root(x: &BigRat, y: &BigRat) -> Result<BigRat, CalcError> {
    if y.is_zero() {
        return Err(CalcError(ERR_INVALID));
    }
    if x.neg {
        if !y.is_int() || y.num.is_even() {
            return Err(CalcError(ERR_INVALID));
        }
        return Ok(sci_root(&x.abs(), y)?.neg());
    }
    if x.is_zero() {
        if y.neg {
            return Err(CalcError(ERR_DIV0));
        }
        return Ok(BigRat::zero());
    }
    if y.is_int() {
        if let Some(n) = y.num.to_u64_opt() {
            if n <= 1000 {
                let n32 = n as u32;
                let rp = x.num.iroot(n32);
                let rq = x.den.iroot(n32);
                if rp.pow_u32(n32) == x.num && rq.pow_u32(n32) == x.den {
                    let r = BigRat::new(false, rp, rq);
                    return if y.neg {
                        BigRat::one().div(&r)?.check()
                    } else {
                        r.check()
                    };
                }
            }
        }
    }
    let p = WORK + 10;
    let la = dec_ln(&BigDec::from_rat(x, p), p)?.div(&BigDec::from_rat(y, p), p)?;
    if la.cmp_abs(&BigDec::from_i64(23100)) == Ordering::Greater {
        return if la.neg {
            Ok(BigRat::zero())
        } else {
            Err(CalcError(ERR_OVERFLOW))
        };
    }
    dec_exp(&la, p)?.to_rat_keep()
}

fn bernoulli_even(n_terms: usize) -> &'static Vec<BigRat> {
    static BERN: OnceLock<Vec<BigRat>> = OnceLock::new();
    BERN.get_or_init(|| {
        let m_max = 2 * n_terms;
        let mut a = vec![BigRat::zero(); m_max + 1];
        let mut out = Vec::with_capacity(n_terms);
        for m in 0..=m_max {
            a[m] = BigRat::new(false, BigUint::one(), BigUint::from_u64((m + 1) as u64));
            for j in (1..=m).rev() {
                a[j - 1] = a[j - 1].sub(&a[j]).mul(&BigRat::from_i64(j as i64));
            }
            if m >= 2 && m % 2 == 0 {
                out.push(a[0].clone());
            }
        }
        out
    })
}

pub fn sci_gamma(x: &BigRat) -> Result<BigRat, CalcError> {
    if x.is_int() && (x.is_zero() || x.neg) {
        return Err(CalcError(ERR_INVALID));
    }
    if *x > BigRat::from_i64((FACT_MAX + 2) as i64) || *x < BigRat::from_i64(-3000) {
        return Err(CalcError(ERR_OVERFLOW));
    }
    let half_rat = BigRat::new(false, BigUint::one(), BigUint::from_u64(2));
    if *x < half_rat {
        // Euler reflection formula: Gamma(x) = pi / (sin(pi * x) * Gamma(1 - x))
        let sin_px = sci_trig("sin", &x.mul(&BigRat::from_i64(180)), "DEG")?;
        if sin_px.is_zero() {
            return Err(CalcError(ERR_INVALID));
        }
        let g_ref = sci_gamma(&BigRat::one().sub(x))?;
        let denom = sin_px.mul(&g_ref);
        if denom.is_zero() {
            return Err(CalcError(ERR_INVALID));
        }
        return pi_frac().div(&denom)?.check();
    }
    const SHIFT: i64 = 36;
    let p = WORK + 16;
    let d = BigDec::from_rat(x, p);
    let z = d.add(&BigDec::from_i64(SHIFT), p);
    let half = BigDec {
        neg: false,
        mant: BigUint::from_u64(5),
        exp: -1,
    };
    let two_pi = pi_dec(p).mul(&BigDec::from_i64(2), p);
    let mut lg = z
        .sub(&half, p)
        .mul(&dec_ln(&z, p)?, p)
        .sub(&z, p)
        .add(&dec_ln(&two_pi, p)?.div_u32(2, p), p);
    let mut zp = z.clone();
    let z2 = z.mul(&z, p);
    let eps_exp = -((WORK + 12) as i64);
    for (idx, b) in bernoulli_even(24).iter().enumerate() {
        let k = (idx + 1) as i64;
        let denom = BigDec::from_i64(2 * k * (2 * k - 1)).mul(&zp, p);
        let term = BigDec::from_rat(b, p).div(&denom, p)?;
        lg = lg.add(&term, p);
        zp = zp.mul(&z2, p);
        if term.is_zero() || term.adjusted() < eps_exp {
            break;
        }
    }
    let mut prod = BigDec::from_i64(1);
    for i in 0..SHIFT {
        prod = prod.mul(&d.add(&BigDec::from_i64(i), p), p);
    }
    if prod.is_zero() {
        return Err(CalcError(ERR_INVALID));
    }
    dec_exp(&lg, p)?.div(&prod, p)?.to_rat_keep()
}

pub fn sci_factorial(x: &BigRat) -> Result<BigRat, CalcError> {
    if x.is_int() {
        if x.neg {
            return Err(CalcError(ERR_INVALID));
        }
        let n = x.num.to_u64_opt().ok_or(CalcError(ERR_OVERFLOW))?;
        if n > FACT_MAX as u64 {
            return Err(CalcError(ERR_OVERFLOW));
        }
        let mut acc = BigUint::one();
        for i in 2..=(n as u32) {
            acc = acc.mul_u32(i);
        }
        return Ok(BigRat::new(false, acc, BigUint::one()));
    }
    sci_gamma(&x.add(&BigRat::one()))
}

pub fn sci_to_dms(x: &BigRat) -> Result<BigRat, CalcError> {
    let neg = x.neg;
    let a = x.abs();
    let d = a.floor_rat();
    let rem = a.sub(&d).mul(&BigRat::from_i64(60));
    let m = rem.floor_rat();
    let s = rem.sub(&m).mul(&BigRat::from_i64(60));
    let res = d
        .add(&m.div(&BigRat::from_i64(100))?)
        .add(&s.div(&BigRat::from_i64(10000))?);
    let res = if neg { res.neg() } else { res };
    res.check()
}

pub fn sci_to_deg(x: &BigRat) -> Result<BigRat, CalcError> {
    let neg = x.neg;
    let a = x.abs();
    let d = a.floor_rat();
    let rest = a.sub(&d).mul(&BigRat::from_i64(100));
    let m = rest.floor_rat();
    let s = rest.sub(&m).mul(&BigRat::from_i64(100));
    let res = d
        .add(&m.div(&BigRat::from_i64(60))?)
        .add(&s.div(&BigRat::from_i64(3600))?);
    let res = if neg { res.neg() } else { res };
    res.check()
}

pub fn sci_rand() -> BigRat {
    let mut bytes = [0u8; 16];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        let _ = f.read_exact(&mut bytes);
    } else {
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(1);
        bytes = t.to_le_bytes();
    }
    let v = u128::from_le_bytes(bytes);
    let den = BigUint::pow10(SCI_DIGITS);
    let (_, num) = BigUint::from_u128(v)
        .mul(&BigUint::from_u64(0x9e37_79b9_7f4a_7c15))
        .div_rem(&den);
    BigRat::new(false, num, den)
}

pub fn sci_unary(name: &str, x: &BigRat, unit: &str) -> Result<BigRat, CalcError> {
    match name {
        "sqr" => x.mul(x).check(),
        "cube" => x.mul(x).mul(x).check(),
        "sqrt" => frac_sqrt(x)?.check(),
        "cbrt" => sci_root(x, &BigRat::from_i64(3)),
        "recip" => BigRat::one().div(x)?.check(),
        "abs" => Ok(x.abs()),
        "negate" => Ok(x.neg()),
        "fact" => sci_factorial(x),
        "exp10" => sci_power(&BigRat::from_i64(10), x),
        "pow2" => sci_power(&BigRat::from_i64(2), x),
        "powe" => sci_exp(x),
        "log" => sci_log10(x),
        "ln" => sci_ln(x),
        "floor" => Ok(x.floor_rat()),
        "ceil" => Ok(x.ceil_rat()),
        "dms" => sci_to_dms(x),
        "degrees" => sci_to_deg(x),
        "sin" | "cos" | "tan" | "sec" | "csc" | "cot" => sci_trig(name, x, unit),
        "asin" | "acos" | "atan" | "asec" | "acsc" | "acot" => sci_atrig(name, x, unit),
        "sinh" | "cosh" | "tanh" | "sech" | "csch" | "coth" | "asinh" | "acosh" | "atanh"
        | "asech" | "acsch" | "acoth" => sci_hyp(name, x),
        _ => Err(CalcError(ERR_INVALID)),
    }
}

pub fn sci_binary(a: &BigRat, op: &str, b: &BigRat) -> Result<BigRat, CalcError> {
    match op {
        "+" | "-" => {
            let mut r = if op == "+" { a.add(b) } else { a.sub(b) };
            if !r.is_zero() && r.den.num_digits() > 30 {
                let max_ab = if a.cmp_abs(b) == Ordering::Greater {
                    a.abs()
                } else {
                    b.abs()
                };
                if r.approx_log10() + (KEEP as i64) < max_ab.approx_log10() {
                    r = BigRat::zero();
                }
            }
            r.check()
        }
        "*" => a.mul(b).check(),
        "/" => a.div(b)?.check(),
        "MOD" => {
            if b.is_zero() {
                return Err(CalcError(ERR_DIV0));
            }
            let q = a.div(b)?.floor_rat();
            a.sub(&b.mul(&q)).check()
        }
        "POW" => sci_power(a, b),
        "ROOT" => sci_root(a, b),
        "LOGB" => sci_log_base(a, b),
        _ => Err(CalcError(ERR_INVALID)),
    }
}
