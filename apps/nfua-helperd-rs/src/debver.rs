//! Debian version ordering: a port of dpkg's `verrevcmp` (epoch, then upstream, then revision).
//!
//! `~` sorts before everything, even the end of the string; letters sort before other characters;
//! runs of digits compare as numbers.

use std::cmp::Ordering;

/// `[epoch:]upstream[-revision]`.
pub struct Version<'a> {
    pub epoch: u64,
    pub upstream: &'a str,
    pub revision: &'a str,
}

/// Split a version; `None` when it is not one (bad epoch, empty upstream, characters dpkg refuses).
pub fn parse(v: &str) -> Option<Version<'_>> {
    let v = v.trim();
    if v.is_empty() || v.len() > 256 || v.contains(char::is_whitespace) {
        return None;
    }
    let (epoch, rest) = match v.split_once(':') {
        Some((e, r)) => (e.parse::<u64>().ok().filter(|_| e.bytes().all(|b| b.is_ascii_digit()))?, r),
        None => (0, v),
    };
    let (upstream, revision) = match rest.rsplit_once('-') {
        // `1.0-` names a revision and gives none: dpkg refuses it.
        Some((_, "")) => return None,
        Some((u, r)) => (u, r),
        None => (rest, ""),
    };
    let ok = |s: &str, extra: &[u8]| s.bytes().all(|b| b.is_ascii_alphanumeric() || extra.contains(&b));
    // The upstream part starts with a digit, as dpkg requires.
    if !upstream.as_bytes().first().is_some_and(u8::is_ascii_digit) || !ok(upstream, b".+~-:") || !ok(revision, b".+~") {
        return None;
    }
    Some(Version { epoch, upstream, revision })
}

fn order(c: Option<u8>) -> i32 {
    match c {
        None => 0,
        Some(b'~') => -1,
        Some(c) if c.is_ascii_digit() => 0,
        Some(c) if c.is_ascii_alphabetic() => i32::from(c),
        Some(c) => i32::from(c) + 256,
    }
}

/// dpkg's `verrevcmp`.
fn verrevcmp(a: &str, b: &str) -> Ordering {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let (mut i, mut j) = (0, 0);
    while i < a.len() || j < b.len() {
        let mut first_diff = 0;
        while (i < a.len() && !a[i].is_ascii_digit()) || (j < b.len() && !b[j].is_ascii_digit()) {
            let ac = order(a.get(i).copied());
            let bc = order(b.get(j).copied());
            if ac != bc {
                return ac.cmp(&bc);
            }
            i += 1;
            j += 1;
        }
        while i < a.len() && a[i] == b'0' {
            i += 1;
        }
        while j < b.len() && b[j] == b'0' {
            j += 1;
        }
        while i < a.len() && a[i].is_ascii_digit() && j < b.len() && b[j].is_ascii_digit() {
            if first_diff == 0 {
                first_diff = i32::from(a[i]) - i32::from(b[j]);
            }
            i += 1;
            j += 1;
        }
        if i < a.len() && a[i].is_ascii_digit() {
            return Ordering::Greater;
        }
        if j < b.len() && b[j].is_ascii_digit() {
            return Ordering::Less;
        }
        if first_diff != 0 {
            return first_diff.cmp(&0);
        }
    }
    Ordering::Equal
}

/// Compare two versions the way dpkg does. Text that is not a version sorts before every version
/// (so a garbage version is never "the newest").
pub fn compare(a: &str, b: &str) -> Ordering {
    match (parse(a), parse(b)) {
        (Some(x), Some(y)) => x
            .epoch
            .cmp(&y.epoch)
            .then_with(|| verrevcmp(x.upstream, y.upstream))
            .then_with(|| verrevcmp(x.revision, y.revision)),
        (None, Some(_)) => Ordering::Less,
        (Some(_), None) => Ordering::Greater,
        (None, None) => a.cmp(b),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Ordering::*;

    #[test]
    fn vectors() {
        for (a, b, want) in [
            ("7.3.8-nfua10-1", "7.3.8-nfua2-1", Greater),
            ("7.0.0-48.48", "7.0.0-9.9", Greater),
            ("1:1.0", "2.0", Greater),
            ("1.0~rc1", "1.0", Less),
            ("1.0~~", "1.0~", Less),
            ("1.0", "1.0", Equal),
            ("1.0-1", "1.0", Greater),
            ("1.0a", "1.0", Greater),
            ("1.0+b1", "1.0a", Greater),
            ("1.01", "1.1", Equal),
            ("7.3.8-nfua2-1", "7.3.8-nfua1-1", Greater),
            ("7.0.14-nfua2-1", "7.3.8-nfua1-1", Less),
            ("595.31-0ubuntu1", "595.24-0ubuntu1", Greater),
            ("2.0", "garbage version", Greater),
        ] {
            assert_eq!(compare(a, b), want, "{a} vs {b}");
            assert_eq!(compare(b, a), want.reverse(), "{b} vs {a}");
        }
    }

    #[test]
    fn parse_refuses_what_dpkg_refuses() {
        for bad in ["", " ", "a b", "x:1.0", "1:", "-1", "1.0_1", "1.0-", "2:1.0-", "abc", "v1.0", "1:a1.0", "~1", ".1", "+1-1"] {
            assert!(parse(bad).is_none(), "{bad:?}");
        }
        // Valid edge cases stay valid.
        for good in ["0", "1.0-1", "1:0.9~rc1-0ubuntu1", "7.3.8-nfua2-1", "1.0-1-2", "2:7.0.0-48.48"] {
            assert!(parse(good).is_some(), "{good:?}");
        }
        let v = parse("2:7.0.0-48.48").unwrap();
        assert_eq!((v.epoch, v.upstream, v.revision), (2, "7.0.0", "48.48"));
    }

    /// Cross-check against the real dpkg, read-only (skipped where dpkg is not installed).
    #[test]
    #[ignore = "needs /usr/bin/dpkg; run with --ignored"]
    fn agrees_with_dpkg() {
        if !std::path::Path::new("/usr/bin/dpkg").exists() {
            return;
        }
        let parts = ["0", "1", "1.0", "1.0~rc1", "1.0+b1", "1a", "1.10", "1.9", "7.3.8-nfua2", "nfua10", "48.48", "9.9", "1~"];
        let epochs = ["", "", "", "1:", "2:"];
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..2000 {
            let mut make = || {
                let e = epochs[(next() % epochs.len() as u64) as usize];
                let u = parts[(next() % parts.len() as u64) as usize];
                let r = parts[(next() % parts.len() as u64) as usize].replace('-', ".");
                format!("{e}{u}-{r}")
            };
            let (a, b) = (make(), make());
            let ok = |op: &str| {
                std::process::Command::new("/usr/bin/dpkg").args(["--compare-versions", &a, op, &b]).status().is_ok_and(|s| s.success())
            };
            let want = if ok("lt") { Less } else if ok("gt") { Greater } else { Equal };
            assert_eq!(compare(&a, &b), want, "{a} vs {b}");
        }
    }
}
