//! In-process yescrypt password hashing via `dlopen("libcrypt.so.1")` (`crypt_gensalt_rn` +
//! `crypt_rn`), 1:1 with `nfua-accounts/hashing.py`.
//!
//! Passwords are never placed in argv, environment variables, files, or logs, and raw buffers
//! are overwritten with volatile zero writes immediately after hashing.

use std::ffi::{CStr, CString};
use std::ptr;
use std::sync::atomic::{compiler_fence, Ordering};
use std::sync::Mutex;

const CRYPT_DATA_SIZE: usize = 32_768;
const DEFAULT_PREFIX: &str = "$y$";

type CryptGensaltRn = unsafe extern "C" fn(
    prefix: *const libc::c_char,
    count: libc::c_ulong,
    rbytes: *const libc::c_char,
    nrbytes: libc::c_int,
    output: *mut libc::c_char,
    output_size: libc::c_int,
) -> *mut libc::c_char;

type CryptRn = unsafe extern "C" fn(
    phrase: *const libc::c_char,
    setting: *const libc::c_char,
    data: *mut libc::c_void,
    size: libc::c_int,
) -> *mut libc::c_char;

struct CryptLib {
    _handle: *mut libc::c_void,
    gensalt_rn: CryptGensaltRn,
    crypt_rn: CryptRn,
}

// SAFETY: `CryptLib` calls reentrant `crypt_gensalt_rn`/`crypt_rn` under a `Mutex`.
unsafe impl Send for CryptLib {}

static LIB: Mutex<Option<CryptLib>> = Mutex::new(None);

fn load_lib() -> Result<CryptLib, String> {
    let candidates = [c"libcrypt.so.1", c"libcrypt.so.2", c"libcrypt.so"];
    for cand in candidates {
        let handle = unsafe { libc::dlopen(cand.as_ptr(), libc::RTLD_LAZY) };
        if handle.is_null() {
            continue;
        }
        let p_salt = unsafe { libc::dlsym(handle, c"crypt_gensalt_rn".as_ptr()) };
        let p_crypt = unsafe { libc::dlsym(handle, c"crypt_rn".as_ptr()) };
        if !p_salt.is_null() && !p_crypt.is_null() {
            return Ok(CryptLib {
                _handle: handle,
                gensalt_rn: unsafe { std::mem::transmute::<*mut libc::c_void, CryptGensaltRn>(p_salt) },
                crypt_rn: unsafe { std::mem::transmute::<*mut libc::c_void, CryptRn>(p_crypt) },
            });
        }
        unsafe {
            libc::dlclose(handle);
        }
    }
    Err("libxcrypt (libcrypt.so.1) could not be loaded".into())
}

fn wipe_bytes(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        unsafe {
            ptr::write_volatile(b, 0);
        }
    }
    compiler_fence(Ordering::SeqCst);
}

/// Hash `password` using libxcrypt yescrypt (`$y$`).
pub fn make_hash(password: &str) -> Result<String, String> {
    make_hash_with_prefix(password, DEFAULT_PREFIX)
}

pub fn make_hash_with_prefix(password: &str, prefix: &str) -> Result<String, String> {
    if password.is_empty() {
        return Err("an empty password has no hash: use 'no password' instead".into());
    }
    if password.as_bytes().contains(&0) {
        return Err("a password can't contain a NUL character".into());
    }
    let c_prefix = CString::new(prefix).map_err(|_| "invalid hash prefix".to_string())?;
    let mut phrase = Vec::with_capacity(password.len() + 1);
    phrase.extend_from_slice(password.as_bytes());
    phrase.push(0);

    let mut salt = vec![0u8; 256];
    let mut data = vec![0u8; CRYPT_DATA_SIZE];

    let res = (|| {
        let mut guard = LIB.lock().map_err(|_| "crypt lock poisoned".to_string())?;
        let lib = match guard.as_ref() {
            Some(lib) => lib,
            None => guard.insert(load_lib()?),
        };
        let s_ptr = unsafe {
            (lib.gensalt_rn)(
                c_prefix.as_ptr(),
                0,
                ptr::null(),
                0,
                salt.as_mut_ptr().cast(),
                salt.len() as libc::c_int,
            )
        };
        if s_ptr.is_null() {
            return Err("libxcrypt could not make a salt".into());
        }
        let h_ptr = unsafe {
            (lib.crypt_rn)(
                phrase.as_ptr().cast(),
                salt.as_ptr().cast(),
                data.as_mut_ptr().cast(),
                CRYPT_DATA_SIZE as libc::c_int,
            )
        };
        if h_ptr.is_null() {
            return Err("libxcrypt could not hash the password".into());
        }
        let hashed = unsafe { CStr::from_ptr(h_ptr) }
            .to_str()
            .map_err(|_| "non-ascii hash returned by libxcrypt".to_string())?
            .to_string();
        if !hashed.starts_with(prefix) {
            return Err("libxcrypt returned an unexpected hash prefix".into());
        }
        Ok(hashed)
    })();

    wipe_bytes(&mut phrase);
    wipe_bytes(&mut salt);
    wipe_bytes(&mut data);
    res
}

/// Verify a password against an existing crypt hash (used by unit tests).
#[cfg(test)]
pub fn verify(password: &str, hashed: &str) -> bool {
    if password.as_bytes().contains(&0) || hashed.as_bytes().contains(&0) {
        return false;
    }
    let mut phrase = Vec::with_capacity(password.len() + 1);
    phrase.extend_from_slice(password.as_bytes());
    phrase.push(0);
    let Ok(c_setting) = CString::new(hashed) else {
        wipe_bytes(&mut phrase);
        return false;
    };
    let mut data = vec![0u8; CRYPT_DATA_SIZE];
    let ok = (|| {
        let mut guard = LIB.lock().ok()?;
        if guard.is_none() {
            *guard = load_lib().ok();
        }
        let lib = guard.as_ref()?;
        let h_ptr = unsafe {
            (lib.crypt_rn)(
                phrase.as_ptr().cast(),
                c_setting.as_ptr(),
                data.as_mut_ptr().cast(),
                CRYPT_DATA_SIZE as libc::c_int,
            )
        };
        if h_ptr.is_null() {
            return Some(false);
        }
        let got = unsafe { CStr::from_ptr(h_ptr) }.to_str().ok()?;
        Some(got == hashed)
    })()
    .unwrap_or(false);
    wipe_bytes(&mut phrase);
    wipe_bytes(&mut data);
    ok
}

/// Safe log description of a hash (never prints the hash itself).
pub fn describe(hashed: &str) -> &'static str {
    if hashed.is_empty() {
        return "(none)";
    }
    match hashed.get(..3) {
        Some("$y$") => "yescrypt hash",
        Some("$6$") => "sha512crypt hash",
        Some("$5$") => "sha256crypt hash",
        _ => "hash",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_yescrypt_roundtrip() {
        let h = make_hash("correct-horse-battery-staple").expect("yescrypt hash");
        assert!(h.starts_with("$y$"));
        assert_eq!(describe(&h), "yescrypt hash");
        assert!(verify("correct-horse-battery-staple", &h));
        assert!(!verify("wrong-password", &h));
        assert!(make_hash("").is_err());
    }
}
