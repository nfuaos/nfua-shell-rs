//! WinZip AES (AE-1 / AE-2): PBKDF2-HMAC-SHA1 keys, AES-CTR with a little-endian counter that
//! starts at 1, and a 10-byte HMAC-SHA1 tag over the ciphertext.

use std::io::{self, Read};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;

use ctr::cipher::{KeyIvInit, StreamCipher};
use hmac::{Hmac, KeyInit, Mac};
use sha1::Sha1;
use zeroize::Zeroize;

use super::pbkdf2::pbkdf2_hmac_sha1;
use crate::{Error, Result};

type HmacSha1 = Hmac<Sha1>;

/// PBKDF2 rounds fixed by the format.
const ROUNDS: u32 = 1000;
/// Bytes of the HMAC kept at the end of the data.
pub const TAG_LEN: usize = 10;
/// Bytes of the password verifier after the salt.
pub const VERIFIER_LEN: usize = 2;

/// Salt length for strength 1 / 2 / 3 (AES-128 / 192 / 256).
pub fn salt_len(strength: u8) -> Option<usize> {
    match strength {
        1 => Some(8),
        2 => Some(12),
        3 => Some(16),
        _ => None,
    }
}

fn key_len(strength: u8) -> usize {
    match strength {
        1 => 16,
        2 => 24,
        _ => 32,
    }
}

/// Keys derived from a password and salt; wiped when dropped.
pub struct Keys {
    material: Vec<u8>,
    key_len: usize,
}

impl Keys {
    /// `strength` must be 1, 2 or 3 (checked by the caller through [`salt_len`]).
    pub fn derive(password: &[u8], salt: &[u8], strength: u8) -> Self {
        let key_len = key_len(strength);
        let mut material = vec![0u8; 2 * key_len + VERIFIER_LEN];
        pbkdf2_hmac_sha1(password, salt, ROUNDS, &mut material);
        Self { material, key_len }
    }

    fn enc(&self) -> &[u8] {
        &self.material[..self.key_len]
    }

    fn auth(&self) -> &[u8] {
        &self.material[self.key_len..2 * self.key_len]
    }

    pub fn verifier(&self) -> [u8; 2] {
        let v = &self.material[2 * self.key_len..];
        [v[0], v[1]]
    }

    /// The running cipher and MAC for one member.
    pub fn stream(&self) -> Result<AesStream> {
        // WinZip's counter block: little-endian, starting at 1.
        let mut iv = [0u8; 16];
        iv[0] = 1;
        let bad = |_| Error::Unsupported("AES key length".into());
        let cipher = match self.key_len {
            16 => Ctr::A128(ctr::Ctr128LE::<aes::Aes128>::new_from_slices(self.enc(), &iv).map_err(bad)?),
            24 => Ctr::A192(ctr::Ctr128LE::<aes::Aes192>::new_from_slices(self.enc(), &iv).map_err(bad)?),
            _ => Ctr::A256(ctr::Ctr128LE::<aes::Aes256>::new_from_slices(self.enc(), &iv).map_err(bad)?),
        };
        let mac = HmacSha1::new_from_slice(self.auth()).map_err(|_| Error::Unsupported("HMAC key".into()))?;
        Ok(AesStream { cipher, mac })
    }
}

impl Drop for Keys {
    fn drop(&mut self) {
        self.material.zeroize();
    }
}

enum Ctr {
    A128(ctr::Ctr128LE<aes::Aes128>),
    A192(ctr::Ctr128LE<aes::Aes192>),
    A256(ctr::Ctr128LE<aes::Aes256>),
}

impl Ctr {
    fn apply(&mut self, buf: &mut [u8]) {
        match self {
            Self::A128(c) => c.apply_keystream(buf),
            Self::A192(c) => c.apply_keystream(buf),
            Self::A256(c) => c.apply_keystream(buf),
        }
    }
}

/// AES-CTR plus the HMAC over the ciphertext.
pub struct AesStream {
    cipher: Ctr,
    mac: HmacSha1,
}

impl AesStream {
    pub fn encrypt(&mut self, buf: &mut [u8]) {
        self.cipher.apply(buf);
        self.mac.update(buf);
    }

    pub fn decrypt(&mut self, buf: &mut [u8]) {
        self.mac.update(buf);
        self.cipher.apply(buf);
    }

    pub fn tag(self) -> [u8; TAG_LEN] {
        let full = self.mac.finalize().into_bytes();
        let mut tag = [0u8; TAG_LEN];
        tag.copy_from_slice(&full[..TAG_LEN]);
        tag
    }

    fn verify(self, tag: &[u8]) -> bool {
        self.mac.verify_truncated_left(tag).is_ok()
    }
}

/// Encrypt `body` in place and frame it: salt, verifier, ciphertext, tag.
pub fn seal(body: &mut Vec<u8>, password: &[u8], salt: &[u8], strength: u8) -> Result<Vec<u8>> {
    let keys = Keys::derive(password, salt, strength);
    let mut stream = keys.stream()?;
    stream.encrypt(body);
    let mut out = Vec::with_capacity(salt.len() + VERIFIER_LEN + body.len() + TAG_LEN);
    out.extend_from_slice(salt);
    out.extend_from_slice(&keys.verifier());
    out.append(body);
    out.extend_from_slice(&stream.tag());
    Ok(out)
}

/// Fill `buf` from the kernel's random source.
pub fn random_bytes(buf: &mut [u8]) -> Result<()> {
    let mut filled = 0;
    while filled < buf.len() {
        let rest = &mut buf[filled..];
        // SAFETY: the pointer and length describe the writable slice `rest`.
        let r = unsafe { libc::getrandom(rest.as_mut_ptr().cast(), rest.len(), 0) };
        if r < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e.into());
        }
        filled += usize::try_from(r).unwrap_or(0);
    }
    Ok(())
}

/// The tag has not been reached yet.
pub const PENDING: u8 = 0;
/// The tag matched.
pub const GOOD: u8 = 1;
/// The tag did not match.
pub const BAD: u8 = 2;

/// Decrypts ciphertext from `inner`; at its end checks the tag and records the result.
pub struct AesReader<R> {
    inner: R,
    stream: Option<AesStream>,
    tag: [u8; TAG_LEN],
    state: Arc<AtomicU8>,
}

impl<R: Read> AesReader<R> {
    pub fn new(inner: R, stream: AesStream, tag: [u8; TAG_LEN], state: Arc<AtomicU8>) -> Self {
        Self { inner, stream: Some(stream), tag, state }
    }
}

fn bad_tag() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        Error::Damaged("the encrypted data does not match its authentication code".into()),
    )
}

impl<R: Read> Read for AesReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let n = self.inner.read(buf)?;
        if n == 0 {
            if let Some(stream) = self.stream.take() {
                let ok = stream.verify(&self.tag);
                self.state.store(if ok { GOOD } else { BAD }, Ordering::SeqCst);
            }
            if self.state.load(Ordering::SeqCst) == BAD {
                return Err(bad_tag());
            }
            return Ok(0);
        }
        match self.stream.as_mut() {
            Some(stream) => stream.decrypt(&mut buf[..n]),
            None => return Err(bad_tag()),
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    /// The expanded key schedules, the counter state and the MAC state wipe themselves.
    #[test]
    fn cipher_and_mac_state_is_wiped_on_drop() {
        fn wiped<T: zeroize::ZeroizeOnDrop>() {}
        wiped::<aes::Aes256>();
        wiped::<ctr::Ctr128LE<aes::Aes256>>();
        // HMAC-SHA1 keeps its inner and outer state in two of these.
        wiped::<sha1::block_api::Sha1Core>();
    }

    use super::*;

    #[test]
    fn seal_then_open_every_strength() {
        for strength in 1..=3u8 {
            let salt = vec![7u8; salt_len(strength).unwrap()];
            let plain: Vec<u8> = (0..1000u32).map(|i| (i * 31 % 251) as u8).collect();
            let framed = seal(&mut plain.clone(), b"secret", &salt, strength).unwrap();
            let keys = Keys::derive(b"secret", &salt, strength);
            let at = salt.len();
            assert_eq!(framed[at..at + 2], keys.verifier());
            let body = &framed[at + 2..framed.len() - TAG_LEN];
            let mut tag = [0u8; TAG_LEN];
            tag.copy_from_slice(&framed[framed.len() - TAG_LEN..]);
            let state = Arc::new(AtomicU8::new(PENDING));
            let mut r = AesReader::new(body, keys.stream().unwrap(), tag, state.clone());
            let mut out = Vec::new();
            r.read_to_end(&mut out).unwrap();
            assert_eq!(out, plain);
            assert_eq!(state.load(Ordering::SeqCst), GOOD);
        }
    }

    #[test]
    fn counter_starts_at_one_little_endian() {
        // Two blocks of zeros encrypt to E(k, 1) and E(k, 2) with the counter in the low bytes.
        use aes::cipher::{BlockCipherEncrypt, KeyInit as _};
        let key = [3u8; 32];
        let keys = Keys { material: [key.to_vec(), vec![0; 34]].concat(), key_len: 32 };
        let mut s = keys.stream().unwrap();
        let mut buf = [0u8; 32];
        s.encrypt(&mut buf);
        let aes = aes::Aes256::new_from_slice(&key).unwrap();
        for (k, chunk) in buf.chunks(16).enumerate() {
            let mut block = [0u8; 16];
            block[0] = k as u8 + 1;
            let mut b = block.into();
            aes.encrypt_block(&mut b);
            assert_eq!(chunk, &b[..]);
        }
    }
}
