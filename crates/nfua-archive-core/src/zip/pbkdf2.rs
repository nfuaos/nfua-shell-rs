//! PBKDF2 with HMAC-SHA1 (RFC 8018), as WinZip AES derives its keys.

use hmac::{Hmac, KeyInit, Mac};
use sha1::Sha1;
use zeroize::Zeroize;

type HmacSha1 = Hmac<Sha1>;

/// Fill `out` with PBKDF2-HMAC-SHA1(`password`, `salt`, `rounds`).
pub fn pbkdf2_hmac_sha1(password: &[u8], salt: &[u8], rounds: u32, out: &mut [u8]) {
    // HMAC takes a key of any length, so this cannot fail.
    let Ok(keyed) = HmacSha1::new_from_slice(password) else { return };
    for (block, chunk) in out.chunks_mut(20).enumerate() {
        let index = u32::try_from(block + 1).unwrap_or(u32::MAX);
        let mut mac = keyed.clone();
        mac.update(salt);
        mac.update(&index.to_be_bytes());
        let mut u: [u8; 20] = mac.finalize().into_bytes().into();
        let mut t = u;
        for _ in 1..rounds {
            let mut mac = keyed.clone();
            mac.update(&u);
            u = mac.finalize().into_bytes().into();
            for (a, b) in t.iter_mut().zip(u.iter()) {
                *a ^= b;
            }
        }
        chunk.copy_from_slice(&t[..chunk.len()]);
        u.zeroize();
        t.zeroize();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    fn check(p: &[u8], s: &[u8], c: u32, len: usize, want: &str) {
        let mut out = vec![0u8; len];
        pbkdf2_hmac_sha1(p, s, c, &mut out);
        assert_eq!(out, hex(want), "rounds {c}");
    }

    #[test]
    fn rfc6070_vectors() {
        check(b"password", b"salt", 1, 20, "0c60c80f961f0e71f3a9b524af6012062fe037a6");
        check(b"password", b"salt", 2, 20, "ea6c014dc72d6f8ccd1ed92ace1d41f0d8de8957");
        check(b"password", b"salt", 4096, 20, "4b007901b765489abead49d926f721d065a429c1");
        check(
            b"passwordPASSWORDpassword",
            b"saltSALTsaltSALTsaltSALTsaltSALTsalt",
            4096,
            25,
            "3d2eec4fe41c849b80c8d83662c0e44a8b291a964cf2f07038",
        );
        check(b"pass\0word", b"sa\0lt", 4096, 16, "56fa6aa75548099dcc37d7f03425e0c3");
    }
}
