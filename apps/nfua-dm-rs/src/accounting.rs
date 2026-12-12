//! Login accounting, as LightDM's session child does it: a `USER_PROCESS` / `DEAD_PROCESS`
//! pair in wtmp (and utmp where the system still keeps one) around every user session, and a
//! btmp record for every rejected password. Root-only; the session worker calls it.
//!
//! On systems without `/run/utmp` the utmp half is a no-op (glibc cannot open the file) and
//! `who` reads logind instead; wtmp and btmp are plain append-only files.

use std::ffi::{c_char, CString};

const WTMP_FILE: &str = "/var/log/wtmp";
const BTMP_FILE: &str = "/var/log/btmp";

extern "C" {
    fn updwtmpx(wtmpx_file: *const c_char, utmpx: *const libc::utmpx);
}

/// One session's accounting identity.
#[derive(Debug, Clone)]
pub struct LoginRecord {
    pub user: String,
    /// `ut_line` / `ut_id` / `ut_host`: the X display (`":0"`), as LightDM records it.
    pub display: String,
    pub pid: libc::pid_t,
}

fn fill(dst: &mut [c_char], src: &str) {
    for (d, s) in dst.iter_mut().zip(src.bytes().chain(std::iter::repeat(0))) {
        *d = s as c_char;
    }
}

/// Build a zero-padded `utmpx` record stamped with the current time.
pub fn build_record(ut_type: libc::c_short, rec: &LoginRecord) -> libc::utmpx {
    // SAFETY: `utmpx` is plain old data; all-zero is a valid (empty) record.
    let mut ut: libc::utmpx = unsafe { std::mem::zeroed() };
    ut.ut_type = ut_type;
    ut.ut_pid = rec.pid;
    fill(&mut ut.ut_line, &rec.display);
    fill(&mut ut.ut_id, &rec.display);
    fill(&mut ut.ut_host, &rec.display);
    if ut_type != libc::DEAD_PROCESS {
        fill(&mut ut.ut_user, &rec.user);
    }
    let mut tv: libc::timeval = unsafe { std::mem::zeroed() };
    unsafe {
        libc::gettimeofday(&mut tv, std::ptr::null_mut());
    }
    ut.ut_tv.tv_sec = tv.tv_sec as _;
    ut.ut_tv.tv_usec = tv.tv_usec as _;
    ut
}

fn append(file: &str, ut: &libc::utmpx) {
    if let Ok(c) = CString::new(file) {
        unsafe { updwtmpx(c.as_ptr(), ut) };
    }
}

fn write_utmp(ut: &libc::utmpx) {
    unsafe {
        libc::setutxent();
        let _ = libc::pututxline(ut);
        libc::endutxent();
    }
}

/// A user session started.
pub fn session_started(rec: &LoginRecord) {
    let ut = build_record(libc::USER_PROCESS, rec);
    write_utmp(&ut);
    append(WTMP_FILE, &ut);
}

/// A user session ended.
pub fn session_ended(rec: &LoginRecord) {
    let ut = build_record(libc::DEAD_PROCESS, rec);
    write_utmp(&ut);
    append(WTMP_FILE, &ut);
}

/// A password was rejected (`lastb`).
pub fn failed_login(user: &str, display: &str) {
    let rec = LoginRecord {
        user: user.to_string(),
        display: display.to_string(),
        pid: unsafe { libc::getpid() },
    };
    append(BTMP_FILE, &build_record(libc::USER_PROCESS, &rec));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(buf: &[c_char]) -> String {
        buf.iter()
            .take_while(|&&c| c != 0)
            .map(|&c| c as u8 as char)
            .collect()
    }

    #[test]
    fn test_records_match_lightdm_layout() {
        let rec = LoginRecord {
            user: "alice".into(),
            display: ":0".into(),
            pid: 4242,
        };
        let up = build_record(libc::USER_PROCESS, &rec);
        assert_eq!(up.ut_type, libc::USER_PROCESS);
        assert_eq!(up.ut_pid, 4242);
        assert_eq!(s(&up.ut_line), ":0");
        assert_eq!(s(&up.ut_id), ":0");
        assert_eq!(s(&up.ut_host), ":0");
        assert_eq!(s(&up.ut_user), "alice");
        assert!(up.ut_tv.tv_sec > 0);
        // Logout record: same line/id, no user.
        let dead = build_record(libc::DEAD_PROCESS, &rec);
        assert_eq!(s(&dead.ut_id), ":0");
        assert_eq!(s(&dead.ut_user), "");
        // Over-long fields are truncated, never overflow.
        let long = LoginRecord {
            user: "u".repeat(400),
            display: ":1234567".into(),
            pid: 1,
        };
        let r = build_record(libc::USER_PROCESS, &long);
        assert_eq!(s(&r.ut_id), ":123");
        assert_eq!(r.ut_user.len(), libc::__UT_NAMESIZE);
    }
}
