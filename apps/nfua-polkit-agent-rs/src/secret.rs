//! Memory hardening and zeroized secret buffer for authentication responses.
//!
//! Guarantees that password/token bytes are overwritten in place across their full
//! heap capacity before release and never logged or formatted via `Debug`/`Display`.

use std::fmt;
use std::sync::atomic::{compiler_fence, Ordering};

const PR_SET_DUMPABLE: libc::c_int = 4;

/// Mutable UTF-8 secret buffer whose entire allocated capacity is volatile-zeroed on clear/drop.
#[derive(Default)]
pub struct SecretBuf {
    bytes: Vec<u8>,
}

impl SecretBuf {
    pub fn new() -> Self {
        Self { bytes: Vec::new() }
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    pub fn len_bytes(&self) -> usize {
        self.bytes.len()
    }

    pub fn char_count(&self) -> usize {
        self.as_str().chars().count()
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.bytes).unwrap_or("")
    }

    /// Insert `s` at character index `char_idx` (clamped). Returns the new character index.
    pub fn insert_str_at_char(&mut self, char_idx: usize, s: &str) -> usize {
        if s.is_empty() {
            return char_idx.min(self.char_count());
        }
        let byte_idx = self.char_to_byte_idx(char_idx);
        let added_chars = s.chars().count();
        let old_len = self.bytes.len();
        let new_len = old_len.saturating_add(s.len());
        // If reallocation is needed, wipe old buffer before dropping it.
        if new_len > self.bytes.capacity() {
            let mut next = Vec::with_capacity(new_len.max(64));
            next.extend_from_slice(&self.bytes[..byte_idx]);
            next.extend_from_slice(s.as_bytes());
            next.extend_from_slice(&self.bytes[byte_idx..]);
            self.wipe_and_replace(next);
        } else {
            self.bytes.splice(byte_idx..byte_idx, s.bytes());
        }
        char_idx.min(self.char_count()).saturating_add(added_chars).min(self.char_count())
    }

    /// Remove character range `[start_char, end_char)`. Returns `start_char` clamped.
    pub fn remove_char_range(&mut self, start_char: usize, end_char: usize) -> usize {
        let count = self.char_count();
        let a = start_char.min(count);
        let b = end_char.min(count);
        if a >= b {
            return a;
        }
        let ba = self.char_to_byte_idx(a);
        let bb = self.char_to_byte_idx(b);
        self.bytes.drain(ba..bb);
        // Zero trailing spare capacity so removed bytes never linger in memory.
        wipe_spare_capacity(&mut self.bytes);
        a
    }

    /// Overwrite every allocated byte with zero and empty the buffer.
    pub fn clear(&mut self) {
        wipe_vec_full(&mut self.bytes);
    }

    /// Move the secret bytes out, leaving `self` empty (caller takes ownership and MUST wipe).
    pub fn take_secret(&mut self) -> SecretBuf {
        let mut out = SecretBuf::new();
        std::mem::swap(&mut self.bytes, &mut out.bytes);
        out
    }

    fn char_to_byte_idx(&self, char_idx: usize) -> usize {
        let s = self.as_str();
        s.char_indices()
            .nth(char_idx)
            .map(|(i, _)| i)
            .unwrap_or(self.bytes.len())
    }

    fn wipe_and_replace(&mut self, next: Vec<u8>) {
        wipe_vec_full(&mut self.bytes);
        self.bytes = next;
    }
}

impl fmt::Debug for SecretBuf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretBuf([REDACTED])")
    }
}

impl Drop for SecretBuf {
    fn drop(&mut self) {
        wipe_vec_full(&mut self.bytes);
    }
}

/// Volatile-zero every byte in a slice so the compiler cannot elide the wipe.
pub fn wipe_slice(buf: &mut [u8]) {
    for slot in buf.iter_mut() {
        // SAFETY: `slot` is a valid, aligned mutable reference to a `u8`.
        unsafe {
            std::ptr::write_volatile(slot, 0);
        }
    }
    compiler_fence(Ordering::SeqCst);
}

/// Volatile-zero the entire allocated capacity of a `Vec<u8>` and set length to 0.
pub fn wipe_vec_full(v: &mut Vec<u8>) {
    let cap = v.capacity();
    if cap > 0 {
        let ptr = v.as_mut_ptr();
        for i in 0..cap {
            // SAFETY: `i < v.capacity()` lies within the Vec's live allocation.
            unsafe {
                std::ptr::write_volatile(ptr.add(i), 0);
            }
        }
        compiler_fence(Ordering::SeqCst);
    }
    v.clear();
}

/// Volatile-zero unused tail capacity of a `Vec<u8>` after shrinking/draining.
fn wipe_spare_capacity(v: &mut Vec<u8>) {
    let len = v.len();
    let cap = v.capacity();
    if cap > len {
        let ptr = v.as_mut_ptr();
        for i in len..cap {
            // SAFETY: `len..cap` is within the Vec's allocated buffer.
            unsafe {
                std::ptr::write_volatile(ptr.add(i), 0);
            }
        }
        compiler_fence(Ordering::SeqCst);
    }
}

/// True when `bytes` contains forbidden wire control bytes (`\n`, `\r`, or NUL).
pub fn has_bad_wire_chars(bytes: &[u8]) -> bool {
    bytes.iter().any(|&b| b == b'\n' || b == b'\r' || b == 0)
}

/// True when test-only overrides are permitted (requires explicit test env + non-`/usr/` binary).
pub fn is_test_mode() -> bool {
    if let Ok(exe) = std::env::current_exe() {
        if exe.starts_with("/usr/") {
            return false;
        }
    }
    if std::env::var("NFUA_POLKIT_TEST").as_deref() != Ok("1") {
        return false;
    }
    if std::env::var("NFUA_HARNESS")
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false)
    {
        return true;
    }
    if let Ok(disp) = std::env::var("NFUA_HIDDEN_DISPLAY") {
        let base = disp.trim().split('.').next().unwrap_or("");
        if !base.is_empty() && base != ":" && base != ":0" {
            return true;
        }
    }
    if let Ok(disp) = std::env::var("DISPLAY") {
        let base = disp.trim().split('.').next().unwrap_or("");
        if let Some(num_s) = base.strip_prefix(':') {
            if let Ok(n) = num_s.parse::<u32>() {
                if n >= 100 {
                    return true;
                }
            }
        }
    }
    // Also allow explicit unit/integration test harness marker
    std::env::var("NFUA_POLKIT_USE_SESSION_BUS").as_deref() == Ok("1")
}

/// Disable core dumps (`RLIMIT_CORE = 0`) and ptrace/dumpability (`PR_SET_DUMPABLE = 0`)
/// when handling secrets outside a test harness.
pub fn harden_memory(force: bool) -> bool {
    if !force && is_test_mode() {
        return false;
    }
    let mut ok = true;
    let lim = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `setrlimit` with a valid `rlimit` struct pointer.
    if unsafe { libc::setrlimit(libc::RLIMIT_CORE, &lim) } != 0 {
        ok = false;
    }
    // SAFETY: `prctl(PR_SET_DUMPABLE, 0, 0, 0, 0)` is a standard Linux syscall.
    if unsafe { libc::prctl(PR_SET_DUMPABLE, 0, 0, 0, 0) } != 0 {
        ok = false;
    }
    ok
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_secret_buf_edit_and_zeroize() {
        let mut s = SecretBuf::new();
        let c = s.insert_str_at_char(0, "abc");
        assert_eq!(c, 3);
        let c = s.insert_str_at_char(1, "XYZ");
        assert_eq!(c, 4);
        assert_eq!(s.as_str(), "aXYZbc");
        assert_eq!(format!("{s:?}"), "SecretBuf([REDACTED])");

        let c = s.remove_char_range(1, 4);
        assert_eq!(c, 1);
        assert_eq!(s.as_str(), "abc");

        s.clear();
        assert!(s.is_empty());
        assert_eq!(s.len_bytes(), 0);
    }

    #[test]
    fn test_bad_wire_chars() {
        assert!(!has_bad_wire_chars(b"normal-pass_123!"));
        assert!(has_bad_wire_chars(b"bad\nline"));
        assert!(has_bad_wire_chars(b"bad\rline"));
        assert!(has_bad_wire_chars(b"bad\0nul"));
    }

    #[test]
    fn test_wipe_slice_zeroes_all_bytes() {
        let mut arr = *b"super-secret-token";
        wipe_slice(&mut arr);
        assert!(arr.iter().all(|&b| b == 0));
    }
}
