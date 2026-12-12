//! Passphrase buffer for the encrypted backup.
//!
//! The bytes are wiped (volatile writes over the whole allocation) when the buffer is dropped,
//! cleared or shortened, and growing never leaves an old copy behind: the new allocation is
//! filled first and the old one is wiped before it is freed.

use std::fmt;
use std::io::{self, BufRead, Read};
use std::ptr;
use std::sync::atomic::{compiler_fence, Ordering};

const INITIAL_CAPACITY: usize = 128;

/// Overwrite every byte of `buf`'s allocation (not just its length) with zeros.
fn wipe_allocation(buf: &mut Vec<u8>) {
    let cap = buf.capacity();
    let p = buf.as_mut_ptr();
    for i in 0..cap {
        // SAFETY: `p` points to an allocation of `cap` bytes owned by `buf`.
        unsafe { ptr::write_volatile(p.add(i), 0) };
    }
    compiler_fence(Ordering::SeqCst);
    buf.clear();
}

/// Overwrite a plain `String` that held secret text, then empty it.
pub fn wipe_string(s: &mut String) {
    let mut bytes = std::mem::take(s).into_bytes();
    wipe_allocation(&mut bytes);
}

/// A UTF-8 secret that never leaves copies of itself in freed memory.
pub struct Secret {
    buf: Vec<u8>,
}

impl Secret {
    pub fn new() -> Self {
        Self {
            buf: Vec::with_capacity(INITIAL_CAPACITY),
        }
    }

    pub fn from_text(s: &str) -> Self {
        let mut out = Self {
            buf: Vec::with_capacity(s.len().max(INITIAL_CAPACITY)),
        };
        out.buf.extend_from_slice(s.as_bytes());
        out
    }

    /// Read everything from `r` (bounded by `limit` bytes) straight into a secret.
    pub fn read_from(r: &mut impl Read, limit: usize) -> io::Result<Self> {
        let mut out = Self::new();
        let mut chunk = [0u8; 4096];
        let res = loop {
            match r.read(&mut chunk) {
                Ok(0) => break Ok(()),
                Ok(n) => {
                    if out.buf.len() + n > limit {
                        break Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "the password is too long",
                        ));
                    }
                    out.extend_bytes(&chunk[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => break Err(e),
            }
        };
        for b in chunk.iter_mut() {
            // SAFETY: plain stack bytes.
            unsafe { ptr::write_volatile(b, 0) };
        }
        compiler_fence(Ordering::SeqCst);
        res?;
        if std::str::from_utf8(&out.buf).is_err() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the password is not valid text",
            ));
        }
        Ok(out)
    }

    /// Read one line (without its `\n` / `\r\n`) straight into a secret.
    pub fn read_line(r: &mut impl BufRead, limit: usize) -> io::Result<Self> {
        let mut out = Self::new();
        loop {
            let avail = match r.fill_buf() {
                Ok(b) => b,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            if avail.is_empty() {
                break;
            }
            let (take, done) = match avail.iter().position(|&b| b == b'\n') {
                Some(i) => (i, true),
                None => (avail.len(), false),
            };
            if out.buf.len() + take > limit {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "the password is too long",
                ));
            }
            out.extend_bytes(&avail[..take]);
            r.consume(if done { take + 1 } else { take });
            if done {
                break;
            }
        }
        if out.buf.last() == Some(&b'\r') {
            out.truncate_wiping(out.buf.len() - 1);
        }
        if std::str::from_utf8(&out.buf).is_err() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the password is not valid text",
            ));
        }
        Ok(out)
    }

    /// Make room for `extra` more bytes without leaving the old allocation readable.
    fn reserve_wiping(&mut self, extra: usize) {
        let need = self.buf.len() + extra;
        if need <= self.buf.capacity() {
            return;
        }
        let cap = need.max(self.buf.capacity() * 2).max(INITIAL_CAPACITY);
        let mut grown = Vec::with_capacity(cap);
        grown.extend_from_slice(&self.buf);
        let mut old = std::mem::replace(&mut self.buf, grown);
        wipe_allocation(&mut old);
    }

    fn extend_bytes(&mut self, bytes: &[u8]) {
        self.reserve_wiping(bytes.len());
        self.buf.extend_from_slice(bytes);
    }

    fn truncate_wiping(&mut self, len: usize) {
        let old_len = self.buf.len();
        if len >= old_len {
            return;
        }
        for b in &mut self.buf[len..old_len] {
            // SAFETY: initialized bytes inside the buffer.
            unsafe { ptr::write_volatile(b, 0) };
        }
        compiler_fence(Ordering::SeqCst);
        self.buf.truncate(len);
    }

    pub fn push(&mut self, ch: char) {
        let mut tmp = [0u8; 4];
        let enc = ch.encode_utf8(&mut tmp).len();
        self.extend_bytes(&tmp[..enc]);
        for b in tmp.iter_mut() {
            // SAFETY: plain stack bytes.
            unsafe { ptr::write_volatile(b, 0) };
        }
    }

    /// Remove the last character.
    pub fn pop(&mut self) {
        if let Some((i, _)) = self.as_str().char_indices().next_back() {
            self.truncate_wiping(i);
        }
    }

    pub fn as_str(&self) -> &str {
        // Every constructor and mutator keeps the bytes valid UTF-8.
        std::str::from_utf8(&self.buf).unwrap_or("")
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.buf
    }

    pub fn len(&self) -> usize {
        self.buf.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    pub fn char_count(&self) -> usize {
        self.as_str().chars().count()
    }
}

impl Default for Secret {
    fn default() -> Self {
        Self::new()
    }
}

impl Clone for Secret {
    fn clone(&self) -> Self {
        let mut out = Self {
            buf: Vec::with_capacity(self.buf.capacity().max(INITIAL_CAPACITY)),
        };
        out.buf.extend_from_slice(&self.buf);
        out
    }
}

impl PartialEq for Secret {
    fn eq(&self, other: &Self) -> bool {
        self.buf == other.buf
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        wipe_allocation(&mut self.buf);
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<hidden>)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_pop_and_utf8() {
        let mut s = Secret::new();
        for ch in "пароль-1".chars() {
            s.push(ch);
        }
        assert_eq!(s.as_str(), "пароль-1");
        assert_eq!(s.char_count(), 8);
        s.pop();
        s.pop();
        assert_eq!(s.as_str(), "пароль");
        assert_eq!(format!("{s:?}"), "Secret(<hidden>)");
        assert_eq!(s.clone(), s);
    }

    #[test]
    fn growth_moves_into_a_new_allocation() {
        let mut s = Secret::new();
        let first = s.buf.as_ptr();
        for _ in 0..(INITIAL_CAPACITY * 4) {
            s.push('x');
        }
        assert_eq!(s.len(), INITIAL_CAPACITY * 4);
        assert_ne!(s.buf.as_ptr(), first);
    }

    #[test]
    fn wipe_clears_the_whole_allocation() {
        let mut v = Vec::with_capacity(64);
        v.extend_from_slice(b"secret-bytes");
        let cap = v.capacity();
        let p = v.as_ptr();
        wipe_allocation(&mut v);
        assert!(v.is_empty());
        assert_eq!(v.capacity(), cap);
        // SAFETY: the allocation is still owned by `v` and fully initialized by the wipe.
        let bytes = unsafe { std::slice::from_raw_parts(p, cap) };
        assert!(bytes.iter().all(|&b| b == 0));
    }

    #[test]
    fn reads_lines_and_streams() {
        let mut r = io::Cursor::new(b"hunter2\r\nnext line\n".to_vec());
        assert_eq!(Secret::read_line(&mut r, 1024).unwrap().as_str(), "hunter2");
        let mut r = io::Cursor::new(vec![b'a'; 10_000]);
        assert_eq!(Secret::read_from(&mut r, 20_000).unwrap().len(), 10_000);
        let mut r = io::Cursor::new(vec![b'a'; 10_000]);
        assert!(Secret::read_from(&mut r, 100).is_err());
        let mut r = io::Cursor::new(vec![0xff, 0xfe]);
        assert!(Secret::read_from(&mut r, 100).is_err());
    }
}
