//! HTTPS through the system's WinHTTP (TLS is the OS's own; no OpenSSL, no bundled roots).

use std::ffi::c_void;
use std::ptr::{null, null_mut};

use nfua_probe_core::validate::{Reply, Transport, CLIENT_VERSION};

use crate::ffi::*;

struct H(HANDLE);

impl Drop for H {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: a WinHTTP handle this code opened.
            unsafe { WinHttpCloseHandle(self.0) };
        }
    }
}

fn last_error(what: &str) -> String {
    // SAFETY: no arguments.
    let code = unsafe { GetLastError() };
    let why = match code {
        12002 => "timed out",
        12007 => "name not resolved",
        12029 => "cannot connect",
        12030 => "connection aborted",
        12175 | 12045 | 12044 | 12057 => "TLS error",
        _ => "",
    };
    if why.is_empty() {
        format!("{what} failed ({code})")
    } else {
        format!("{what}: {why} ({code})")
    }
}

use crate::url::{allowed, append_capped};

/// The whole request, connect to last byte.
const DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);

fn set_u32(h: HANDLE, option: u32, v: u32) -> bool {
    // SAFETY: a 4-byte option value on a live WinHTTP handle.
    unsafe { WinHttpSetOption(h, option, (&v as *const u32).cast(), 4) != 0 }
}

pub struct WinHttp;

impl Transport for WinHttp {
    fn post_json(&mut self, url: &str, body: &str) -> Result<Reply, String> {
        let t = crate::url::split(url).ok_or("unsupported URL")?;
        if !allowed(&t) {
            return Err("plain HTTP only to this machine".into());
        }
        let started = std::time::Instant::now();
        let agent = wide(CLIENT_VERSION);
        // SAFETY: every call gets valid NUL-terminated strings and handles owned by `H` guards;
        // `body` outlives the synchronous send.
        unsafe {
            let mut s = WinHttpOpen(agent.as_ptr(), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, null(), null(), 0);
            if s.is_null() {
                s = WinHttpOpen(agent.as_ptr(), WINHTTP_ACCESS_TYPE_DEFAULT_PROXY, null(), null(), 0);
            }
            let session = H(s);
            if session.0.is_null() {
                return Err(last_error("WinHttpOpen"));
            }
            if WinHttpSetTimeouts(session.0, 10_000, 10_000, 10_000, 10_000) == 0 {
                return Err(last_error("timeouts"));
            }
            // Never follow a redirect: the run goes to the pinned origin or nowhere.
            if !set_u32(session.0, WINHTTP_OPTION_REDIRECT_POLICY, WINHTTP_OPTION_REDIRECT_POLICY_NEVER) {
                return Err(last_error("redirect policy"));
            }
            if t.secure {
                // TLS 1.2 and 1.3; TLS 1.2 alone where 1.3 is unknown; nothing older.
                let both = WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2 | WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_3;
                if !set_u32(session.0, WINHTTP_OPTION_SECURE_PROTOCOLS, both) && !set_u32(session.0, WINHTTP_OPTION_SECURE_PROTOCOLS, WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2) {
                    return Err(last_error("TLS 1.2"));
                }
            }
            let host = wide(&t.host);
            let conn = H(WinHttpConnect(session.0, host.as_ptr(), t.port, 0));
            if conn.0.is_null() {
                return Err(last_error("WinHttpConnect"));
            }
            let verb = wide("POST");
            let path = wide(&t.path);
            let req = H(WinHttpOpenRequest(conn.0, verb.as_ptr(), path.as_ptr(), null(), null(), null(), if t.secure { WINHTTP_FLAG_SECURE } else { 0 }));
            if req.0.is_null() {
                return Err(last_error("WinHttpOpenRequest"));
            }
            if !set_u32(req.0, WINHTTP_OPTION_DISABLE_FEATURE, WINHTTP_DISABLE_REDIRECTS) {
                return Err(last_error("disable redirects"));
            }
            let headers = wide("Content-Type: application/json\r\nAccept: application/json\r\n");
            let len = u32::try_from(body.len()).map_err(|_| "request too large")?;
            if WinHttpSendRequest(req.0, headers.as_ptr(), u32::MAX, body.as_ptr().cast(), len, len, 0) == 0 {
                return Err(last_error("send"));
            }
            if WinHttpReceiveResponse(req.0, null_mut()) == 0 {
                return Err(last_error("receive"));
            }
            let mut status: u32 = 0;
            let mut slen: u32 = 4;
            if WinHttpQueryHeaders(req.0, WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER, null(), (&mut status as *mut u32).cast::<c_void>(), &mut slen, null_mut()) == 0 {
                return Err(last_error("status"));
            }
            let mut out = Vec::new();
            let mut buf = vec![0u8; 8192];
            loop {
                if started.elapsed() > DEADLINE {
                    return Err("timed out".into());
                }
                let mut read: u32 = 0;
                if WinHttpReadData(req.0, buf.as_mut_ptr().cast(), buf.len() as u32, &mut read) == 0 {
                    return Err(last_error("read"));
                }
                if read == 0 {
                    break;
                }
                append_capped(&mut out, &buf[..(read as usize).min(buf.len())])?;
            }
            Ok(Reply { status: u16::try_from(status).unwrap_or(0), body: String::from_utf8_lossy(&out).into_owned() })
        }
    }
}
