//! Boot counting file names (`name+LEFT-DONE.efi`) and the systemd-boot entry order, modelled
//! here so the fallback rules (bad entries last, newest good kernel first) are unit-tested.

use std::cmp::Ordering;

/// Tries a freshly installed kernel or start-up image gets before it is considered bad.
pub const INITIAL_TRIES: u32 = 3;

/// A file name with an optional boot counter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Counted {
    /// File name without counter and extension (`nfua-7.3.8-nfua2`).
    pub stem: String,
    /// `.efi` or `.conf`.
    pub ext: String,
    /// Tries left / tries done; `None` = no boot counting (blessed or never counted).
    pub left: Option<u32>,
    pub done: u32,
}

impl Counted {
    pub fn parse(file: &str) -> Option<Counted> {
        let (base, ext) = match file.strip_suffix(".efi") {
            Some(b) => (b, ".efi"),
            None => (file.strip_suffix(".conf")?, ".conf"),
        };
        if let Some((stem, tail)) = base.rsplit_once('+') {
            let (l, d) = match tail.split_once('-') {
                Some((l, d)) => (l, Some(d)),
                None => (tail, None),
            };
            let num = |s: &str| (!s.is_empty() && s.len() <= 9 && s.bytes().all(|b| b.is_ascii_digit())).then(|| s.parse::<u32>().ok()).flatten();
            if let (Some(left), Some(done)) = (num(l), d.map_or(Some(0), num)) {
                if !stem.is_empty() {
                    return Some(Counted { stem: stem.into(), ext: ext.into(), left: Some(left), done });
                }
            }
        }
        (!base.is_empty()).then(|| Counted { stem: base.into(), ext: ext.into(), left: None, done: 0 })
    }

    pub fn file_name(&self) -> String {
        match self.left {
            Some(l) => format!("{}+{}-{}{}", self.stem, l, self.done, self.ext),
            None => format!("{}{}", self.stem, self.ext),
        }
    }

    /// The entry identifier (counter removed), as the boot loader matches it.
    pub fn id(&self) -> String {
        format!("{}{}", self.stem, self.ext)
    }

    /// What the boot loader does when it starts a counted entry.
    pub fn after_attempt(&self) -> Counted {
        match self.left {
            Some(l) if l > 0 => Counted { left: Some(l - 1), done: self.done + 1, ..self.clone() },
            _ => self.clone(),
        }
    }

    /// No tries left: the loader sorts it last.
    pub fn is_bad(&self) -> bool {
        self.left == Some(0)
    }

    pub fn blessed(&self) -> Counted {
        Counted { left: None, done: 0, ..self.clone() }
    }
}

/// Which start-up image a UKI carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flavor {
    Lean,
    Full,
}

/// `nfua-<kver>.efi` / `nfua-<kver>-full.efi` (counter included when given).
pub fn uki_file(kver: &str, flavor: Flavor, left: Option<u32>) -> String {
    let stem = match flavor {
        Flavor::Lean => format!("nfua-{kver}"),
        Flavor::Full => format!("nfua-{kver}-full"),
    };
    Counted { stem, ext: ".efi".into(), left, done: 0 }.file_name()
}

/// Parse one of our UKI file names into `(kver, flavor, counter)`.
pub fn parse_uki(file: &str) -> Option<(String, Flavor, Counted)> {
    let c = Counted::parse(file)?;
    if c.ext != ".efi" {
        return None;
    }
    let rest = c.stem.strip_prefix("nfua-")?;
    let (kver, flavor) = match rest.strip_suffix("-full") {
        Some(k) => (k, Flavor::Full),
        None => (rest, Flavor::Lean),
    };
    let kver = kver.to_string();
    (!kver.is_empty() && crate::valid_kver(&kver)).then_some((kver, flavor, c))
}

/// Version comparison in the spirit of systemd's `strverscmp_improved`: digit runs compare
/// numerically, letters lexically, `~` sorts before everything (also before the end).
pub fn vercmp(a: &str, b: &str) -> Ordering {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let (mut i, mut j) = (0, 0);
    loop {
        // skip separators that are not '~'
        while i < a.len() && !a[i].is_ascii_alphanumeric() && a[i] != b'~' {
            i += 1;
        }
        while j < b.len() && !b[j].is_ascii_alphanumeric() && b[j] != b'~' {
            j += 1;
        }
        let ta = a.get(i).copied();
        let tb = b.get(j).copied();
        match (ta, tb) {
            (Some(b'~'), Some(b'~')) => {
                i += 1;
                j += 1;
                continue;
            }
            (Some(b'~'), _) => return Ordering::Less,
            (_, Some(b'~')) => return Ordering::Greater,
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            _ => {}
        }
        let da = a[i].is_ascii_digit();
        let db = b[j].is_ascii_digit();
        if da != db {
            // digits sort after letters
            return if da { Ordering::Greater } else { Ordering::Less };
        }
        let take = |s: &[u8], mut k: usize, digit: bool| {
            let st = k;
            while k < s.len() && (if digit { s[k].is_ascii_digit() } else { s[k].is_ascii_alphabetic() }) {
                k += 1;
            }
            (st, k)
        };
        let (sa, ea) = take(a, i, da);
        let (sb, eb) = take(b, j, db);
        let (ra, rb) = (&a[sa..ea], &b[sb..eb]);
        let ord = if da {
            let za = ra.iter().position(|&c| c != b'0').map_or(&ra[ra.len()..], |p| &ra[p..]);
            let zb = rb.iter().position(|&c| c != b'0').map_or(&rb[rb.len()..], |p| &rb[p..]);
            za.len().cmp(&zb.len()).then_with(|| za.cmp(zb))
        } else {
            ra.cmp(rb)
        };
        if ord != Ordering::Equal {
            return ord;
        }
        i = ea;
        j = eb;
    }
}

/// A boot loader menu entry, as far as ordering goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Entry identifier (file name without counter).
    pub id: String,
    pub sort_key: Option<String>,
    pub version: Option<String>,
    pub tries_left: Option<u32>,
    pub tries_done: u32,
}

/// systemd-boot's `boot_entry_compare`.
pub fn compare(a: &Entry, b: &Entry) -> Ordering {
    let bad = |e: &Entry| e.tries_left == Some(0);
    bad(a)
        .cmp(&bad(b))
        .then_with(|| a.sort_key.is_none().cmp(&b.sort_key.is_none()))
        .then_with(|| match (&a.sort_key, &b.sort_key) {
            (Some(x), Some(y)) => x
                .cmp(y)
                .then_with(|| vercmp(a.version.as_deref().unwrap_or(""), b.version.as_deref().unwrap_or("")).reverse()),
            _ => Ordering::Equal,
        })
        .then_with(|| vercmp(&a.id, &b.id).reverse())
        .then_with(|| match (a.tries_left, b.tries_left) {
            (Some(x), Some(y)) => y.cmp(&x).then_with(|| a.tries_done.cmp(&b.tries_done)),
            _ => Ordering::Equal,
        })
}

/// `*` / `?` glob match (the loader's `efi_fnmatch` without character classes).
pub fn glob(pattern: &str, s: &str) -> bool {
    fn rec(p: &[u8], s: &[u8]) -> bool {
        match p.first() {
            None => s.is_empty(),
            Some(b'*') => (0..=s.len()).any(|k| rec(&p[1..], &s[k..])),
            Some(b'?') => !s.is_empty() && rec(&p[1..], &s[1..]),
            Some(c) => s.first() == Some(c) && rec(&p[1..], &s[1..]),
        }
    }
    rec(pattern.as_bytes(), s.as_bytes())
}

/// The entry the loader boots: the one-shot entry when set and present, else the first entry
/// (in loader order) matching the default pattern, else the first entry.
pub fn select<'a>(entries: &'a [Entry], default_pattern: &str, oneshot: Option<&str>) -> Option<&'a Entry> {
    let mut sorted: Vec<&Entry> = entries.iter().collect();
    sorted.sort_by(|a, b| compare(a, b));
    if let Some(o) = oneshot {
        if let Some(e) = sorted.iter().find(|e| e.id == o) {
            return Some(e);
        }
    }
    sorted.iter().find(|e| glob(default_pattern, &e.id)).or(sorted.first()).copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counter_names() {
        let c = Counted::parse("nfua-7.3.8-nfua2+3-0.efi").unwrap();
        assert_eq!((c.stem.as_str(), c.left, c.done), ("nfua-7.3.8-nfua2", Some(3), 0));
        assert_eq!(c.id(), "nfua-7.3.8-nfua2.efi");
        assert_eq!(c.after_attempt().file_name(), "nfua-7.3.8-nfua2+2-1.efi");
        assert_eq!(Counted::parse("x+5.conf").unwrap().file_name(), "x+5-0.conf");
        let plain = Counted::parse("nfua-7.3.8-nfua2.efi").unwrap();
        assert_eq!(plain.left, None);
        assert_eq!(plain.after_attempt(), plain);
        // '+' inside a version that is not a counter
        let odd = Counted::parse("nfua-7.3.8+git.efi").unwrap();
        assert_eq!((odd.stem.as_str(), odd.left), ("nfua-7.3.8+git", None));
        assert!(Counted::parse("readme.txt").is_none());
    }

    #[test]
    fn three_failed_starts_make_an_entry_bad() {
        let mut c = Counted::parse(&uki_file("7.3.9-nfua1", Flavor::Lean, Some(INITIAL_TRIES))).unwrap();
        for _ in 0..3 {
            assert!(!c.is_bad());
            c = c.after_attempt();
        }
        assert_eq!(c.file_name(), "nfua-7.3.9-nfua1+0-3.efi");
        assert!(c.is_bad());
        assert_eq!(c.blessed().file_name(), "nfua-7.3.9-nfua1.efi");
    }

    #[test]
    fn uki_names() {
        assert_eq!(uki_file("7.3.8-nfua2", Flavor::Lean, Some(3)), "nfua-7.3.8-nfua2+3-0.efi");
        assert_eq!(uki_file("7.3.8-nfua2", Flavor::Full, None), "nfua-7.3.8-nfua2-full.efi");
        let (k, f, c) = parse_uki("nfua-7.3.8-nfua2+1-2.efi").unwrap();
        assert_eq!((k.as_str(), f, c.left), ("7.3.8-nfua2", Flavor::Lean, Some(1)));
        let (k, f, _) = parse_uki("nfua-7.3.8-nfua2-full.efi").unwrap();
        assert_eq!((k.as_str(), f), ("7.3.8-nfua2", Flavor::Full));
        assert!(parse_uki("other.efi").is_none());
        assert!(parse_uki("nfua-.efi").is_none());
    }

    #[test]
    fn version_order() {
        assert_eq!(vercmp("7.3.10-nfua1", "7.3.9-nfua1"), Ordering::Greater);
        assert_eq!(vercmp("7.3.8-nfua2", "7.3.8-nfua10"), Ordering::Less);
        assert_eq!(vercmp("7.0.0-48-generic", "7.0.0-48-generic"), Ordering::Equal);
        assert_eq!(vercmp("1.0~rc1", "1.0"), Ordering::Less);
        assert_eq!(vercmp("1.0", "1.0.1"), Ordering::Less);
        assert_eq!(vercmp("007", "7"), Ordering::Equal);
    }

    fn uki(kver: &str, flavor: Flavor, left: Option<u32>, done: u32) -> Entry {
        let (sort_key, id) = match flavor {
            Flavor::Lean => ("nfua", format!("nfua-{kver}.efi")),
            Flavor::Full => ("nfua-x-full", format!("nfua-{kver}-full.efi")),
        };
        Entry { id, sort_key: Some(sort_key.into()), version: Some(kver.into()), tries_left: left, tries_done: done }
    }

    #[test]
    fn newest_lean_kernel_boots_and_a_bad_one_falls_back_to_the_previous() {
        let generic = Entry {
            id: "nfua-generic-7.0.0-48-generic.conf".into(),
            sort_key: Some("nfua-z-generic".into()),
            version: Some("7.0.0-48-generic".into()),
            tries_left: None,
            tries_done: 0,
        };
        let mut entries = vec![
            uki("7.3.8-nfua2", Flavor::Lean, None, 0),
            uki("7.3.9-nfua1", Flavor::Lean, Some(3), 0),
            uki("7.3.9-nfua1", Flavor::Full, None, 0),
            generic.clone(),
        ];
        assert_eq!(select(&entries, "nfua-*", None).unwrap().id, "nfua-7.3.9-nfua1.efi");
        // three failed starts: the new kernel's entry is bad, the previous kernel boots
        entries[1].tries_left = Some(0);
        entries[1].tries_done = 3;
        assert_eq!(select(&entries, "nfua-*", None).unwrap().id, "nfua-7.3.8-nfua2.efi");
        // the one-shot fallback wins over everything
        assert_eq!(select(&entries, "nfua-*", Some("nfua-7.3.9-nfua1-full.efi")).unwrap().id, "nfua-7.3.9-nfua1-full.efi");
        // a one-shot naming a missing entry is ignored
        assert_eq!(select(&entries, "nfua-*", Some("gone.efi")).unwrap().id, "nfua-7.3.8-nfua2.efi");
        // the full-driver image and the Canonical kernel sort after every lean image
        let mut sorted = entries.clone();
        sorted.sort_by(compare);
        let ids: Vec<&str> = sorted.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, ["nfua-7.3.8-nfua2.efi", "nfua-7.3.9-nfua1-full.efi", "nfua-generic-7.0.0-48-generic.conf", "nfua-7.3.9-nfua1.efi"]);
    }

    #[test]
    fn globbing() {
        assert!(glob("nfua-*", "nfua-7.3.8-nfua2.efi"));
        assert!(!glob("nfua-*", "other.efi"));
        assert!(glob("a?c", "abc"));
        assert!(glob("*", ""));
    }
}
