//! Traditional PKWARE encryption ("ZipCrypto"). Read only: it is weak and never written.

use std::io::{self, Read};

const fn crc_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut n = 0;
    while n < 256 {
        let mut c = n as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 == 1 { 0xedb8_8320 ^ (c >> 1) } else { c >> 1 };
            k += 1;
        }
        table[n] = c;
        n += 1;
    }
    table
}

static CRC: [u32; 256] = crc_table();

fn crc_byte(crc: u32, b: u8) -> u32 {
    CRC[((crc ^ u32::from(b)) & 0xff) as usize] ^ (crc >> 8)
}

/// The three running keys.
#[derive(Clone)]
pub struct ZipCrypto {
    k0: u32,
    k1: u32,
    k2: u32,
}

impl ZipCrypto {
    pub fn new(password: &[u8]) -> Self {
        let mut z = Self { k0: 0x1234_5678, k1: 0x2345_6789, k2: 0x3456_7890 };
        for &b in password {
            z.update(b);
        }
        z
    }

    fn update(&mut self, plain: u8) {
        self.k0 = crc_byte(self.k0, plain);
        self.k1 = self.k1.wrapping_add(self.k0 & 0xff).wrapping_mul(134_775_813).wrapping_add(1);
        self.k2 = crc_byte(self.k2, (self.k1 >> 24) as u8);
    }

    fn stream_byte(&self) -> u8 {
        let t = (self.k2 | 2) & 0xffff;
        (t.wrapping_mul(t ^ 1) >> 8) as u8
    }

    pub fn decrypt(&mut self, buf: &mut [u8]) {
        for b in buf {
            let p = *b ^ self.stream_byte();
            self.update(p);
            *b = p;
        }
    }

    #[cfg(test)]
    pub fn encrypt(&mut self, buf: &mut [u8]) {
        for b in buf {
            let c = *b ^ self.stream_byte();
            self.update(*b);
            *b = c;
        }
    }
}

/// Decrypts everything read from `inner`.
pub struct ZipCryptoReader<R> {
    pub inner: R,
    pub keys: ZipCrypto,
}

impl<R: Read> Read for ZipCryptoReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.keys.decrypt(&mut buf[..n]);
        Ok(n)
    }
}
