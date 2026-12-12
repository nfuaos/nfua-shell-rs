//! Zip-bomb budget: what an archive says it unpacks to, checked before anything is written.
//!
//! Going over a limit is not a hard refusal: the user sees the numbers in a red warning and may
//! confirm. Only too little free space is a hard stop. While extracting, every member is capped
//! at its declared size and the whole job at the approved total.

use std::path::Path;

/// Limits (Settings -> Archive, `~/.config/nfua/archive.conf`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub max_total: u64,
    pub max_entry: u64,
    /// Ratio unpacked : packed, checked once the total passes `ratio_floor`.
    pub max_ratio: u64,
    pub ratio_floor: u64,
    pub max_entries: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_total: 16 << 30,
            max_entry: 8 << 30,
            max_ratio: 200,
            ratio_floor: 256 << 20,
            max_entries: 1_000_000,
        }
    }
}

impl Limits {
    /// Limits from `archive.conf` (`key = value` lines, sizes in bytes or with K/M/G/T).
    pub fn load(path: &Path) -> Self {
        let mut l = Self::default();
        let Ok(text) = std::fs::read_to_string(path) else { return l };
        for line in text.lines() {
            let line = line.split('#').next().unwrap_or("").trim();
            let Some((k, v)) = line.split_once('=') else { continue };
            let Some(n) = parse_size(v.trim()) else { continue };
            match k.trim() {
                "max_total" => l.max_total = n,
                "max_entry" => l.max_entry = n,
                "max_ratio" => l.max_ratio = n.max(1),
                "ratio_floor" => l.ratio_floor = n,
                "max_entries" => l.max_entries = n.max(1),
                _ => {}
            }
        }
        l
    }
}

fn parse_size(v: &str) -> Option<u64> {
    let (num, mul) = match v.chars().last()?.to_ascii_uppercase() {
        'K' => (&v[..v.len() - 1], 1u64 << 10),
        'M' => (&v[..v.len() - 1], 1 << 20),
        'G' => (&v[..v.len() - 1], 1 << 30),
        'T' => (&v[..v.len() - 1], 1 << 40),
        _ => (v, 1),
    };
    num.trim().parse::<u64>().ok()?.checked_mul(mul)
}

/// What an archive declares.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Declared {
    pub total: u64,
    pub largest: u64,
    pub entries: u64,
    /// Size of the archive file.
    pub packed: u64,
    /// Overlapping ZIP members (several names share bytes).
    pub overlapping: bool,
}

/// Why an archive needs confirmation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub declared: Declared,
    pub reasons: Vec<String>,
}

impl Report {
    /// One line for the warning dialog.
    pub fn summary(&self) -> String {
        let d = &self.declared;
        let ratio = d.total / d.packed.max(1);
        format!(
            "This archive expands to {} from {} ({ratio}:1). {}",
            human(d.total),
            human(d.packed),
            self.reasons.join(" ")
        )
    }
}

/// The warning text for a single compressed file that passed the limits while unpacking.
pub fn ratio_summary(written: u64, consumed: u64) -> String {
    format!(
        "This file has unpacked to {} so far from {} ({}:1) and is still growing.",
        human(written),
        human(consumed),
        written / consumed.max(1)
    )
}

/// Preflight verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Ok,
    /// Over a limit: show the red warning, extract only after "I understand".
    NeedsConfirm(Report),
    /// Not enough free space (bytes needed, bytes free): a hard stop.
    Impossible { need: u64, free: u64 },
}

/// Check the declared sizes against the limits and the free space at the destination.
pub fn preflight(d: Declared, l: &Limits, free: Option<u64>) -> Verdict {
    if let Some(free) = free {
        if d.total > free {
            return Verdict::Impossible { need: d.total, free };
        }
    }
    let mut reasons = Vec::new();
    if d.total > l.max_total {
        reasons.push(format!("Over the limit of {}.", human(l.max_total)));
    }
    if d.largest > l.max_entry {
        reasons.push(format!("One file is {}, over the limit of {}.", human(d.largest), human(l.max_entry)));
    }
    if d.total > l.ratio_floor && d.total / d.packed.max(1) > l.max_ratio {
        reasons.push(format!("Packed more than {}:1.", l.max_ratio));
    }
    if d.entries > l.max_entries {
        reasons.push(format!("{} files, over the limit of {}.", d.entries, l.max_entries));
    }
    if d.overlapping {
        reasons.push("Several files share the same packed bytes.".into());
    }
    if reasons.is_empty() {
        Verdict::Ok
    } else {
        Verdict::NeedsConfirm(Report { declared: d, reasons })
    }
}

/// Free bytes for an unprivileged user on the file system of `path`.
pub fn free_space(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: zeroed statvfs is a valid out-buffer and `c` a valid path.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: as above.
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    Some((st.f_bavail as u64).saturating_mul(st.f_frsize as u64))
}

/// Free bytes for an unprivileged user on the file system of an open descriptor.
pub fn free_space_fd(fd: std::os::fd::RawFd) -> Option<u64> {
    // SAFETY: zeroed statvfs is a valid out-buffer for an open descriptor.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: as above.
    if unsafe { libc::fstatvfs(fd, &mut st) } != 0 {
        return None;
    }
    Some((st.f_bavail as u64).saturating_mul(st.f_frsize as u64))
}

/// `12 KB`, `48.0 GB`.
pub fn human(n: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if n < 1024 {
        return format!("{n} B");
    }
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if v >= 100.0 || i == 1 {
        format!("{v:.0} {}", U[i])
    } else {
        format!("{v:.1} {}", U[i])
    }
}

/// Watchdog for streams without a declared size (single `.gz` / `.zst` / `.xz` / `.bz2` files):
/// output over compressed input, checked every 64 MiB. Over the total limit, or over the ratio
/// once past the ratio floor, the job pauses and asks (the same red warning as the preflight).
#[derive(Debug, Clone, Copy)]
pub struct RatioWatch {
    pub limit: u64,
    pub max_ratio: u64,
    pub floor: u64,
    next_check: u64,
}

impl RatioWatch {
    pub fn new(limit: u64, max_ratio: u64, floor: u64) -> Self {
        Self { limit, max_ratio, floor, next_check: 64 << 20 }
    }

    /// The watch for a job's limits.
    pub fn for_limits(l: &Limits) -> Self {
        Self::new(l.max_total, l.max_ratio, l.ratio_floor)
    }

    /// `true` when the stream should pause and ask (over the limit or the ratio).
    pub fn over(&mut self, out: u64, consumed: u64) -> bool {
        if out < self.next_check {
            return false;
        }
        self.next_check = out.saturating_add(64 << 20);
        out > self.limit || out > self.floor && out / consumed.max(1) > self.max_ratio
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(total: u64, packed: u64) -> Declared {
        Declared { total, largest: total, entries: 1, packed, overlapping: false }
    }

    #[test]
    fn verdicts() {
        let l = Limits::default();
        assert_eq!(preflight(d(1 << 20, 1 << 19), &l, Some(1 << 40)), Verdict::Ok);
        // 10 GB declared from 10 KB: confirm, not refuse.
        let v = preflight(d(10_000_000_000, 10_000), &l, Some(1 << 40));
        let Verdict::NeedsConfirm(r) = v else { panic!("{v:?}") };
        assert!(r.summary().contains(":1"), "{}", r.summary());
        assert!(r.reasons.iter().any(|x| x.contains("One file")));
        // Small archives with a high ratio are fine (below the floor).
        assert_eq!(preflight(d(100 << 20, 1), &l, None), Verdict::Ok);
        let many = Declared { entries: 1_000_001, ..d(10, 10) };
        assert!(matches!(preflight(many, &l, None), Verdict::NeedsConfirm(_)));
        let ov = Declared { overlapping: true, ..d(10, 10) };
        assert!(matches!(preflight(ov, &l, None), Verdict::NeedsConfirm(_)));
        assert_eq!(preflight(d(100, 10), &l, Some(50)), Verdict::Impossible { need: 100, free: 50 });
    }

    #[test]
    fn limits_file_and_units() {
        let p = std::env::temp_dir().join(format!("nfua-arc-limits-{}.conf", std::process::id()));
        std::fs::write(&p, "max_total = 2G\nmax_ratio=50 # comment\nbogus = x\n").unwrap();
        let l = Limits::load(&p);
        assert_eq!((l.max_total, l.max_ratio, l.max_entry), (2 << 30, 50, 8 << 30));
        let _ = std::fs::remove_file(&p);
        assert_eq!(human(12 * 1024), "12 KB");
        assert_eq!(human(48 << 30), "48.0 GB");
        assert!(free_space(&std::env::temp_dir()).is_some());
    }

    #[test]
    fn ratio_watch() {
        let mut w = RatioWatch::new(1 << 30, 200, 0);
        assert!(!w.over(10 << 20, 1));
        assert!(w.over(64 << 20, 1024), "65536:1 after 64 MiB");
        let mut w = RatioWatch::new(1 << 40, 200, 0);
        assert!(!w.over(64 << 20, 32 << 20));
        // Below the floor a high ratio is fine; over the total limit is not.
        let mut w = RatioWatch::new(100 << 20, 200, 256 << 20);
        assert!(!w.over(64 << 20, 1));
        assert!(w.over(128 << 20, 1 << 20), "over the total limit");
        let mut w = RatioWatch::new(u64::MAX, 200, 0);
        assert!(!w.over(u64::MAX - 1, u64::MAX), "no overflow at the very end");
    }
}
