//! Bit-level reading and writing for codec headers.

/// MSB-first bit reader over an RBSP (emulation-prevention bytes already removed).
pub struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> BitReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    pub fn bit(&mut self) -> Option<u32> {
        let byte = *self.data.get(self.pos / 8)?;
        let b = (byte >> (7 - (self.pos % 8))) & 1;
        self.pos += 1;
        Some(b as u32)
    }

    pub fn bits(&mut self, n: u32) -> Option<u32> {
        debug_assert!(n <= 32);
        let mut v: u64 = 0;
        for _ in 0..n {
            v = (v << 1) | self.bit()? as u64;
        }
        Some(v as u32)
    }

    pub fn bits64(&mut self, n: u32) -> Option<u64> {
        let mut v: u64 = 0;
        for _ in 0..n {
            v = (v << 1) | self.bit()? as u64;
        }
        Some(v)
    }

    pub fn skip(&mut self, n: usize) -> Option<()> {
        if self.pos + n > self.data.len() * 8 {
            return None;
        }
        self.pos += n;
        Some(())
    }

    pub fn flag(&mut self) -> Option<bool> {
        Some(self.bit()? == 1)
    }

    /// Unsigned exp-Golomb.
    pub fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        let rest = self.bits(zeros)? as u64;
        Some(((1u64 << zeros) - 1 + rest) as u32)
    }

    /// Signed exp-Golomb.
    pub fn se(&mut self) -> Option<i32> {
        let k = self.ue()? as i64;
        Some(if k % 2 == 1 { (k + 1) / 2 } else { -(k / 2) } as i32)
    }

    /// AV1 `uvlc()`.
    pub fn uvlc(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros >= 32 {
                return Some(u32::MAX);
            }
        }
        Some(((1u64 << zeros) - 1 + self.bits(zeros)? as u64) as u32)
    }

    pub fn bit_pos(&self) -> usize {
        self.pos
    }
}

/// MSB-first bit writer.
#[derive(Default)]
pub struct BitWriter {
    out: Vec<u8>,
    cur: u8,
    n: u32,
}

impl BitWriter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn bit(&mut self, b: u32) {
        self.cur = (self.cur << 1) | (b & 1) as u8;
        self.n += 1;
        if self.n == 8 {
            self.out.push(self.cur);
            self.cur = 0;
            self.n = 0;
        }
    }

    pub fn bits(&mut self, n: u32, v: u64) {
        for i in (0..n).rev() {
            self.bit(((v >> i) & 1) as u32);
        }
    }

    pub fn ue(&mut self, v: u32) {
        let x = v as u64 + 1;
        let len = 64 - x.leading_zeros();
        self.bits(len - 1, 0);
        self.bits(len, x);
    }

    pub fn se(&mut self, v: i32) {
        let k = if v > 0 { 2 * v as i64 - 1 } else { -2 * v as i64 };
        self.ue(k as u32);
    }

    pub fn byte_aligned(&self) -> bool {
        self.n == 0
    }

    /// Zero bits up to the next byte boundary.
    pub fn align_zero(&mut self) {
        while self.n != 0 {
            self.bit(0);
        }
    }

    /// `rbsp_trailing_bits()`: a stop bit and zero alignment.
    pub fn trailing(&mut self) {
        self.bit(1);
        self.align_zero();
    }

    pub fn bytes(&mut self, b: &[u8]) {
        if self.n == 0 {
            self.out.extend_from_slice(b);
        } else {
            for &x in b {
                self.bits(8, x as u64);
            }
        }
    }

    pub fn finish(mut self) -> Vec<u8> {
        self.align_zero();
        self.out
    }
}

/// Remove emulation-prevention bytes (`00 00 03` -> `00 00`).
pub fn to_rbsp(ebsp: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(ebsp.len());
    let mut zeros = 0;
    for &b in ebsp {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

/// Insert emulation-prevention bytes so no start code can appear inside a NAL payload.
pub fn to_ebsp(rbsp: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rbsp.len() + rbsp.len() / 64);
    let mut zeros = 0;
    for &b in rbsp {
        if zeros >= 2 && b <= 3 {
            out.push(3);
            zeros = 0;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exp_golomb_roundtrip() {
        let mut w = BitWriter::new();
        let vals = [0u32, 1, 2, 3, 7, 8, 255, 65_535, 1 << 20];
        for &v in &vals {
            w.ue(v);
        }
        for s in [-5i32, -1, 0, 1, 6, 1000] {
            w.se(s);
        }
        let b = w.finish();
        let mut r = BitReader::new(&b);
        for &v in &vals {
            assert_eq!(r.ue(), Some(v));
        }
        for s in [-5i32, -1, 0, 1, 6, 1000] {
            assert_eq!(r.se(), Some(s));
        }
    }

    #[test]
    fn emulation_prevention_roundtrip() {
        let raw = [0u8, 0, 0, 0, 0, 1, 0, 0, 2, 0, 0, 3, 5, 0, 0];
        let e = to_ebsp(&raw);
        // No 00 00 0x (x <= 3) may remain except the inserted escapes.
        for w in e.windows(3) {
            assert!(!(w[0] == 0 && w[1] == 0 && w[2] < 3), "{e:?}");
        }
        assert_eq!(to_rbsp(&e), raw);
    }

    #[test]
    fn reader_stops_at_the_end() {
        let mut r = BitReader::new(&[0xff]);
        assert_eq!(r.bits(8), Some(0xff));
        assert_eq!(r.bit(), None);
        assert_eq!(BitReader::new(&[0, 0, 0, 0, 0]).ue(), None, "no stop bit");
    }
}
