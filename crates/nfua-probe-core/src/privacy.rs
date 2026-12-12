//! What never leaves the machine: user and host names, home directories, device paths, process
//! ids and game names. Every text of a [`ProbeSummary`] is scrubbed before it is drawn on a card
//! or submitted.
//!
//! * Free-form texts (mouse name or Bluetooth alias, scheduler, sync mode, the System rows, the
//!   handle) lose every user / host name **as a whole word** and every path and private field.
//! * Hardware and OS identifiers (`os_name`, `kernel`, `cpu`, `gpu`, `monitor`) come from the
//!   hardware, never from the user: they only lose paths and private fields. A machine called
//!   `RYZEN`, `ubuntu` or `cachyos`, or a user called `ti`, never changes `AMD Ryzen 9 5950X`,
//!   `Ubuntu 26.04` or `RTX 4070 Ti`.

use crate::summary::ProbeSummary;

/// What replaces a removed secret: plain ASCII nfuaos.org keeps as it is.
pub const MASK: &str = "(redacted)";

/// `key=value` fields that name processes or games; dropped whole.
const PRIVATE_KEYS: [&str; 7] = ["names", "name", "game", "game_pids", "pid", "pids", "exe"];

#[derive(Debug, Clone, Default)]
pub struct Scrubber {
    secrets: Vec<String>,
}

impl Scrubber {
    /// A scrubber for these exact secrets (shorter than two characters are ignored).
    pub fn new<I: IntoIterator<Item = String>>(secrets: I) -> Self {
        let mut s = Self::default();
        for v in secrets {
            s.add(&v);
        }
        s
    }

    /// The user, home and machine names of the process environment, on every platform.
    pub fn from_env() -> Self {
        let keys = ["USER", "USERNAME", "LOGNAME", "HOME", "USERPROFILE", "COMPUTERNAME", "HOSTNAME", "USERDOMAIN"];
        Self::new(keys.iter().filter_map(|k| std::env::var(k).ok()))
    }

    pub fn add(&mut self, secret: &str) {
        let v = secret.trim().trim_end_matches(['/', '\\']);
        if v.chars().count() >= 2 && !self.secrets.iter().any(|s| s == v) {
            self.secrets.push(v.to_string());
            // Longest first, so a home directory goes before the user name inside it.
            self.secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
        }
    }

    /// `text` with every secret (as a whole word), device path, home path and private field
    /// removed.
    pub fn scrub(&self, text: &str) -> String {
        let mut out = text.to_string();
        for s in &self.secrets {
            out = replace_word_ci(&out, s, MASK);
        }
        scrub_structure(&out)
    }

    /// Scrub every text of a summary in place: identities out of the free texts, paths and
    /// private fields out of everything.
    pub fn scrub_summary(&self, s: &mut ProbeSummary) {
        for f in [&mut s.os_name, &mut s.kernel, &mut s.cpu, &mut s.gpu, &mut s.monitor] {
            *f = scrub_structure(f);
        }
        for f in [&mut s.mouse, &mut s.scheduler] {
            *f = self.scrub(f);
        }
        if let Some(fr) = s.frames.as_mut() {
            fr.sync_mode = self.scrub(&fr.sync_mode);
        }
        for r in &mut s.system_rows {
            r.value = self.scrub(&r.value);
        }
    }
}

/// `text` without device paths, home paths and private `key=value` fields (no secrets needed).
pub fn scrub_structure(text: &str) -> String {
    let mut words: Vec<String> = Vec::new();
    for w in text.split(' ').filter(|w| !w.is_empty() && !is_private_field(w)) {
        // Dropped fields may leave two separators side by side.
        if w == "·" && words.last().is_none_or(|l| l == "·") {
            continue;
        }
        words.push(scrub_word(w));
    }
    while words.last().is_some_and(|l| l == "·") {
        words.pop();
    }
    words.join(" ")
}

/// Letters, digits and `_` make up a word.
fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn same_ci(a: char, b: char) -> bool {
    a == b || a.to_lowercase().eq(b.to_lowercase())
}

/// Every case-insensitive occurrence of `needle` in `hay` that stands as a whole word (no letter,
/// digit or `_` right before or after it) replaced by `with`.
fn replace_word_ci(hay: &str, needle: &str, with: &str) -> String {
    let h: Vec<char> = hay.chars().collect();
    let n: Vec<char> = needle.chars().collect();
    if n.is_empty() || n.len() > h.len() {
        return hay.to_string();
    }
    let mut out = String::with_capacity(hay.len());
    let mut i = 0;
    while i < h.len() {
        let fits = i + n.len() <= h.len()
            && h[i..i + n.len()].iter().zip(&n).all(|(&a, &b)| same_ci(a, b))
            && (i == 0 || !is_word(h[i - 1]) || !is_word(n[0]))
            && (i + n.len() == h.len() || !is_word(h[i + n.len()]) || !is_word(n[n.len() - 1]));
        if fits {
            out.push_str(with);
            i += n.len();
        } else {
            out.push(h[i]);
            i += 1;
        }
    }
    out
}

fn is_private_field(word: &str) -> bool {
    let w = word.trim_matches(|c: char| c == ',' || c == ';' || c == '(' || c == ')');
    w.split_once('=').is_some_and(|(k, _)| PRIVATE_KEYS.contains(&k.to_ascii_lowercase().as_str()))
}

fn scrub_word(word: &str) -> String {
    let lower = word.to_ascii_lowercase();
    // Device nodes and HID interface paths.
    if lower.contains("/dev/") || lower.starts_with("\\\\?\\") || lower.starts_with("\\??\\") || lower.contains("#vid_") {
        return MASK.to_string();
    }
    // Home directories of any user.
    for prefix in ["/home/", "/users/", "c:\\users\\", "/root/"] {
        if let Some(at) = lower.find(prefix) {
            return format!("{}{MASK}", &word[..at + prefix.len()]);
        }
    }
    word.to_string()
}

/// A display handle for a validation: printable, at most 24 characters, `Anonymous` when empty.
pub fn sanitize_handle(raw: &str) -> String {
    let clean: String = raw
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '<' | '>' | '"' | '\'' | '`' | '\\' | '/' | '&'))
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let short: String = clean.chars().take(24).collect();
    if short.trim().is_empty() {
        "Anonymous".to_string()
    } else {
        short.trim().to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_paths_and_private_fields_are_removed() {
        let s = Scrubber::new(["/home/alice".to_string(), "alice".to_string(), "DESKTOP-K3".to_string()]);
        assert_eq!(s.scrub("/home/alice/rec.evbin"), "(redacted)/rec.evbin");
        assert_eq!(s.scrub("Alice's desktop-k3 rig"), "(redacted)'s (redacted) rig");
        assert_eq!(s.scrub("mode=esports · games=1 · names=secret-game · game_pids=4242"), "mode=esports · games=1");
        assert_eq!(s.scrub("Endgame Gear XM2 /dev/input/event7"), "Endgame Gear XM2 (redacted)");
        assert_eq!(s.scrub("\\\\?\\HID#VID_3367&PID_1970#7&2a"), "(redacted)");
        assert_eq!(s.scrub("C:\\Users\\bob\\Pictures"), "C:\\Users\\(redacted)");
        assert_eq!(s.scrub("/home/bob/x"), "/home/(redacted)");
        assert_eq!(s.scrub("NVIDIA GeForce RTX 4070 Ti"), "NVIDIA GeForce RTX 4070 Ti");
        // Short secrets are not secrets (a one-letter user name would eat every word).
        assert_eq!(Scrubber::new(["a".to_string()]).scrub("a b"), "a b");
        // Non-ASCII text next to a secret survives; Ukrainian names match in any case.
        assert_eq!(s.scrub("Миша alice ok"), "Миша (redacted) ok");
        assert_eq!(Scrubber::new(["Іван".to_string()]).scrub("ІВАН's MX Master"), "(redacted)'s MX Master");
        // Whole words only: a secret inside a longer word is not that secret.
        assert_eq!(s.scrub("malice alicex alice_2 alice"), "malice alicex alice_2 (redacted)");
        // The mask is plain ASCII the server keeps as it is.
        assert!(MASK.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'(' || b == b')'));
    }

    #[test]
    fn hardware_and_os_names_never_match_a_user_or_host_name() {
        use crate::summary::{ClockSource, Platform};
        // COMPUTERNAME=RYZEN, a host called `ubuntu` or `cachyos`, a user called `ti`.
        let scrub = Scrubber::new(["RYZEN", "ubuntu", "cachyos", "ti", "nvidia"].map(String::from));
        let mut sum = ProbeSummary::new(Platform::Windows, ClockSource::Win32RawInputQpcUs);
        sum.cpu = "AMD Ryzen 9 5950X 16-Core Processor".into();
        sum.gpu = "NVIDIA GeForce RTX 4070 Ti".into();
        sum.os_name = "Ubuntu 26.04 LTS".into();
        sum.kernel = "6.18.2-1-cachyos".into();
        sum.monitor = "3840×2160 · 144 Hz".into();
        sum.mouse = "Ryzen's mouse".into();
        sum.scheduler = "scx_lavd on cachyos".into();
        let before = sum.clone();
        scrub.scrub_summary(&mut sum);
        assert_eq!(
            (&sum.cpu, &sum.gpu, &sum.os_name, &sum.kernel, &sum.monitor),
            (&before.cpu, &before.gpu, &before.os_name, &before.kernel, &before.monitor)
        );
        // The free texts are still scrubbed, as whole words.
        assert_eq!(sum.mouse, "(redacted)'s mouse");
        assert_eq!(sum.scheduler, "scx_lavd on (redacted)");
        // Even a free text keeps `Ti` of a model name only when it is not the user name…
        assert_eq!(Scrubber::new(["ti".to_string()]).scrub("Mouse of ti"), "Mouse of (redacted)");
        // …and never cuts a word that merely contains it.
        assert_eq!(Scrubber::new(["ti".to_string()]).scrub("Titan Tiamat"), "Titan Tiamat");
        // Paths are still removed from the hardware fields.
        let mut sum = ProbeSummary::new(Platform::Linux, ClockSource::KernelEvdevUs);
        sum.gpu = "GPU at /dev/dri/card0".into();
        scrub.scrub_summary(&mut sum);
        assert_eq!(sum.gpu, "GPU at (redacted)");
    }

    #[test]
    fn handles_are_short_and_printable() {
        assert_eq!(sanitize_handle(""), "Anonymous");
        assert_eq!(sanitize_handle("  \n "), "Anonymous");
        assert_eq!(sanitize_handle("<script>x"), "scriptx");
        assert_eq!(sanitize_handle("a   b"), "a b");
        assert_eq!(sanitize_handle(&"x".repeat(40)).chars().count(), 24);
        assert_eq!(sanitize_handle("Козак"), "Козак");
    }

    #[test]
    fn a_whole_summary_is_scrubbed() {
        use crate::summary::{ClockSource, Platform, SystemRow};
        let mut sum = ProbeSummary::new(Platform::Linux, ClockSource::KernelEvdevUs);
        sum.mouse = "carol-pc's Pulsar X2 /dev/input/event3".into();
        sum.scheduler = "nfua-sched · names=cs2 · mode=esports".into();
        sum.system_rows.push(SystemRow { key: "Scheduler", value: "pid=77 carol".into() });
        sum.system_rows.push(SystemRow { key: "Power plan", value: "Carol's plan".into() });
        Scrubber::new(["carol-pc".to_string(), "carol".to_string()]).scrub_summary(&mut sum);
        assert_eq!(sum.mouse, "(redacted)'s Pulsar X2 (redacted)");
        assert_eq!(sum.scheduler, "nfua-sched · mode=esports");
        assert_eq!(sum.system_rows[0].value, "(redacted)");
        assert_eq!(sum.system_rows[1].value, "(redacted)'s plan");
    }
}
