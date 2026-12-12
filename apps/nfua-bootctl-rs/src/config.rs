//! `/etc/nfua/boot.toml` (flat `key = value` subset of TOML) and the kernel command line
//! composed from `/etc/nfua/boot/cmdline.d/*.conf`.

use std::fmt::Write as _;
use std::path::Path;

pub const BOOT_TOML: &str = "/etc/nfua/boot.toml";
pub const CMDLINE_DIR: &str = "/etc/nfua/boot/cmdline.d";
pub const KERNEL_CMDLINE: &str = "/etc/kernel/cmdline";
pub const GRUB_CMDLINE_CFG: &str = "/etc/default/grub.d/50-nfua.cfg";

/// ESP size below which systemd-boot mode is not chosen (UKIs + Canonical kernels need room).
pub const SDBOOT_MIN_ESP_FREE: u64 = 256 * 1024 * 1024;

/// How the computer boots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// UEFI: shim → signed GRUB router on the ESP → systemd-boot + UKI (Secure Boot off) or
    /// the Canonical kernel (Secure Boot on).
    SdBoot,
    /// UEFI with a small or shared ESP: normal GRUB menu, hidden when alone, plus the Secure Boot
    /// default switch.
    GrubLean,
    /// Legacy BIOS GRUB.
    Bios,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::SdBoot => "sdboot",
            Mode::GrubLean => "grub-lean",
            Mode::Bios => "bios",
        }
    }

    pub fn parse(s: &str) -> Option<Mode> {
        match s {
            "sdboot" => Some(Mode::SdBoot),
            "grub-lean" => Some(Mode::GrubLean),
            "bios" => Some(Mode::Bios),
            _ => None,
        }
    }

    pub fn is_grub(self) -> bool {
        !matches!(self, Mode::SdBoot)
    }
}

/// The deterministic boot mode rule.
pub fn choose_mode(uefi: bool, esp_free_bytes: Option<u64>, other_os: bool) -> Mode {
    if !uefi {
        Mode::Bios
    } else if other_os || esp_free_bytes.is_none_or(|f| f < SDBOOT_MIN_ESP_FREE) {
        Mode::GrubLean
    } else {
        Mode::SdBoot
    }
}

/// Kernel used when Secure Boot is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SbKernel {
    /// Canonical-signed `-generic` (default; works with anti-cheat attestation, no MOK needed).
    Generic,
    /// The MOK-signed NFUA kernel (opt-in; needs the NFUA key enrolled).
    Nfua,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootConfig {
    pub mode: Mode,
    /// ESP mount point (absolute, inside the root).
    pub esp: String,
    /// FAT volume id of the ESP (`ABCD-1234`) for the router's `search`.
    pub esp_uuid: Option<String>,
    /// `lean` or `full`.
    pub initrd: String,
    pub secure_boot_kernel: SbKernel,
    /// GOP mode the splash bitmap is made for.
    pub splash_mode: (u32, u32),
    pub luks: bool,
    /// Another OS is on this computer (keeps the GRUB menu visible in GRUB modes).
    pub dual_boot: bool,
    /// Menu timeout in seconds (0 = hidden).
    pub timeout: u32,
    /// systemd-boot default entry pattern / GRUB default.
    pub default_entry: String,
}

impl Default for BootConfig {
    fn default() -> Self {
        BootConfig {
            mode: Mode::GrubLean,
            esp: "/boot/efi".into(),
            esp_uuid: None,
            initrd: "lean".into(),
            secure_boot_kernel: SbKernel::Generic,
            splash_mode: (1920, 1080),
            luks: false,
            dual_boot: false,
            timeout: 0,
            default_entry: "nfua-*".into(),
        }
    }
}

fn unquote(v: &str) -> String {
    let v = v.trim();
    v.strip_prefix('"').and_then(|x| x.strip_suffix('"')).unwrap_or(v).to_string()
}

impl BootConfig {
    pub fn parse(text: &str) -> Result<BootConfig, String> {
        let mut c = BootConfig::default();
        for (n, line) in text.lines().enumerate() {
            let line = line.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                return Err(format!("boot.toml line {}: expected key = value", n + 1));
            };
            let (k, v) = (k.trim(), unquote(v));
            let bad = || format!("boot.toml line {}: bad value for {k}: {v:?}", n + 1);
            match k {
                "mode" => c.mode = Mode::parse(&v).ok_or_else(bad)?,
                "esp" => {
                    if !v.starts_with('/') || v.contains("..") {
                        return Err(bad());
                    }
                    c.esp = v
                }
                "esp_uuid" => {
                    if v.is_empty() || v.len() > 36 || !v.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
                        return Err(bad());
                    }
                    c.esp_uuid = Some(v)
                }
                "initrd" => {
                    if !matches!(v.as_str(), "lean" | "full") {
                        return Err(bad());
                    }
                    c.initrd = v
                }
                "secure_boot_kernel" => {
                    c.secure_boot_kernel = match v.as_str() {
                        "generic" => SbKernel::Generic,
                        "nfua" => SbKernel::Nfua,
                        _ => return Err(bad()),
                    }
                }
                "splash_mode" => c.splash_mode = nfua_bootlogo::parse_mode(&v).ok_or_else(bad)?,
                "luks" => c.luks = v.parse().map_err(|_| bad())?,
                "dual_boot" => c.dual_boot = v.parse().map_err(|_| bad())?,
                "timeout" => c.timeout = v.parse().ok().filter(|t| *t <= 600).ok_or_else(bad)?,
                "default_entry" => {
                    if !valid_default_entry(&v) {
                        return Err(bad());
                    }
                    c.default_entry = v
                }
                _ => {} // unknown keys from newer versions are kept out of the way
            }
        }
        Ok(c)
    }

    pub fn render(&self) -> String {
        let sb = match self.secure_boot_kernel {
            SbKernel::Generic => "generic",
            SbKernel::Nfua => "nfua",
        };
        let mut s = String::from("# NFUA OS boot configuration (nfua-bootctl). Change it with nfua-bootctl or System Properties.\n");
        let _ = writeln!(s, "mode = \"{}\"", self.mode.as_str());
        let _ = writeln!(s, "esp = \"{}\"", self.esp);
        if let Some(u) = &self.esp_uuid {
            let _ = writeln!(s, "esp_uuid = \"{u}\"");
        }
        let _ = writeln!(s, "initrd = \"{}\"", self.initrd);
        let _ = writeln!(s, "secure_boot_kernel = \"{sb}\"");
        let _ = writeln!(s, "splash_mode = \"{}x{}\"", self.splash_mode.0, self.splash_mode.1);
        let _ = writeln!(s, "luks = {}", self.luks);
        let _ = writeln!(s, "dual_boot = {}", self.dual_boot);
        let _ = writeln!(s, "timeout = {}", self.timeout);
        let _ = writeln!(s, "default_entry = \"{}\"", self.default_entry);
        s
    }
}

/// systemd-boot default pattern / GRUB default: one value, letters, digits and `-_.*?+@>`.
pub fn valid_default_entry(v: &str) -> bool {
    !v.is_empty() && v.len() <= 128 && v.chars().all(|ch| ch.is_ascii_alphanumeric() || "-_.*?+@>".contains(ch))
}

/// A kernel command-line word that is safe to put into GRUB scripts, loader entries and shell
/// drop-ins without quoting.
pub fn safe_word(w: &str) -> bool {
    !w.is_empty() && w.len() <= 512 && w.bytes().all(|b| b.is_ascii_graphic() && !b"'\"\\$;{}`|&<>#".contains(&b))
}

/// Words of one fragment file (comments and blank lines ignored).
pub fn fragment_words(text: &str) -> Vec<String> {
    text.lines()
        .map(|l| l.split('#').next().unwrap_or(""))
        .flat_map(str::split_whitespace)
        .map(str::to_string)
        .collect()
}

/// Valid fragment name: `NN-name` (`50-nfua`, `70-gpu`).
pub fn valid_fragment(name: &str) -> bool {
    let b = name.as_bytes();
    b.len() >= 4
        && b.len() <= 40
        && b[0].is_ascii_digit()
        && b[1].is_ascii_digit()
        && b[2] == b'-'
        && b[3..].iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

/// Compose the command line from the fragment directory (sorted by file name). Later
/// duplicates of the same `key=` replace earlier ones; plain flags are kept once.
pub fn compose(dir: &Path) -> Result<Vec<String>, String> {
    let names: Vec<String> = match std::fs::read_dir(dir) {
        Ok(rd) => rd
            .flatten()
            .filter_map(|e| e.file_name().to_str().map(str::to_string))
            .filter(|n| n.strip_suffix(".conf").is_some_and(valid_fragment))
            .collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(format!("{}: {e}", dir.display())),
    };
    let mut files = Vec::new();
    for n in names {
        let text = std::fs::read_to_string(dir.join(&n)).map_err(|e| format!("{n}: {e}"))?;
        files.push((n, text));
    }
    compose_files(files)
}

/// [`compose`] over already-read `(file name, text)` fragments.
pub fn compose_files(mut files: Vec<(String, String)>) -> Result<Vec<String>, String> {
    files.retain(|(n, _)| n.strip_suffix(".conf").is_some_and(valid_fragment));
    files.sort();
    let mut words: Vec<String> = Vec::new();
    for (n, text) in files {
        for w in fragment_words(&text) {
            if !safe_word(&w) {
                return Err(format!("{n}: unsupported character in kernel argument {w:?}"));
            }
            push_word(&mut words, w);
        }
    }
    Ok(words)
}

fn key_of(w: &str) -> &str {
    w.split_once('=').map_or(w, |(k, _)| k)
}

/// Add a word; a `key=value` replaces an earlier word with the same key.
pub fn push_word(words: &mut Vec<String>, w: String) {
    let k = key_of(&w).to_string();
    // `video=` may appear once per connector, so compare whole words for it
    if k == "video" || k == "console" {
        if !words.contains(&w) {
            words.push(w);
        }
        return;
    }
    words.retain(|x| key_of(x) != k);
    words.push(w);
}

/// Words GRUB adds itself (`root=`, `ro`) or that only the UKI path uses.
pub fn grub_words(words: &[String]) -> Vec<String> {
    words
        .iter()
        .filter(|w| !matches!(key_of(w), "root" | "rootflags" | "ro" | "rw" | "nfua.boot"))
        .cloned()
        .collect()
}

/// `/etc/default/grub.d/50-nfua.cfg` for the GRUB modes.
pub fn render_grub_cmdline_cfg(words: &[String]) -> String {
    format!(
        "# NFUA OS kernel command line (nfua-bootctl, from {CMDLINE_DIR}). Change the fragments, not this file.\n\
         GRUB_CMDLINE_LINUX_DEFAULT=\"$GRUB_CMDLINE_LINUX_DEFAULT {}\"\n",
        grub_words(words).join(" ")
    )
}

/// Command line for the Secure Boot (Canonical kernel) path: without the UKI mode word.
pub fn sb_words(words: &[String]) -> Vec<String> {
    words.iter().filter(|w| key_of(w) != "nfua.boot").cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_rule() {
        let mib = 1024 * 1024;
        assert_eq!(choose_mode(false, Some(512 * mib), false), Mode::Bios);
        assert_eq!(choose_mode(true, Some(480 * mib), false), Mode::SdBoot);
        assert_eq!(choose_mode(true, Some(256 * mib), false), Mode::SdBoot);
        assert_eq!(choose_mode(true, Some(255 * mib), false), Mode::GrubLean, "small ESP");
        assert_eq!(choose_mode(true, Some(70 * mib), false), Mode::GrubLean, "100 MiB Windows ESP");
        assert_eq!(choose_mode(true, Some(900 * mib), true), Mode::GrubLean, "another OS");
        assert_eq!(choose_mode(true, None, false), Mode::GrubLean, "unknown free space");
    }

    #[test]
    fn config_round_trip_and_validation() {
        let c = BootConfig {
            mode: Mode::SdBoot,
            secure_boot_kernel: SbKernel::Nfua,
            splash_mode: (3840, 2160),
            luks: true,
            timeout: 3,
            esp_uuid: Some("1A2B-3C4D".into()),
            ..Default::default()
        };
        assert_eq!(BootConfig::parse(&c.render()).unwrap(), c);
        assert!(BootConfig::parse("mode = \"uefi\"").is_err());
        assert!(BootConfig::parse("esp = \"../x\"").is_err());
        assert!(BootConfig::parse("timeout = 9999").is_err());
        assert!(BootConfig::parse("default_entry = \"a;b\"").is_err());
        assert!(valid_default_entry("nfua-*") && valid_default_entry("gnulinux-advanced-0f>gnulinux-7.3.8-advanced-0f"));
        for bad in ["", "a b", "x\"\ndefault_entry = \"y", "$(reboot)", "a`b`", "a\nb"] {
            assert!(!valid_default_entry(bad), "{bad:?}");
        }
        assert!(BootConfig::parse("garbage").is_err());
        assert_eq!(BootConfig::parse("future_key = 1\n# c\n").unwrap(), BootConfig::default());
    }

    #[test]
    fn words_and_fragments() {
        assert!(safe_word("rootflags=subvol=@"));
        assert!(safe_word("video=HDMI-A-1:3840x2160@144"));
        assert!(!safe_word("a;reboot"));
        assert!(!safe_word("x=\"y z\""));
        assert!(!safe_word("$x"));
        assert!(valid_fragment("50-nfua"));
        assert!(valid_fragment("70-gpu"));
        assert!(!valid_fragment("nfua"));
        assert!(!valid_fragment("5-x"));
        assert!(!valid_fragment("50-../x"));
        let mut w = vec!["quiet".to_string(), "loglevel=3".to_string()];
        push_word(&mut w, "loglevel=4".into());
        push_word(&mut w, "quiet".into());
        push_word(&mut w, "video=DP-1:1920x1080@60".into());
        push_word(&mut w, "video=HDMI-A-1:3840x2160@144".into());
        assert_eq!(w, ["loglevel=4", "quiet", "video=DP-1:1920x1080@60", "video=HDMI-A-1:3840x2160@144"]);
        let all: Vec<String> = ["root=UUID=x", "rootflags=subvol=@", "ro", "quiet", "nfua.boot=lean"].iter().map(|s| s.to_string()).collect();
        assert_eq!(grub_words(&all), ["quiet"]);
        assert_eq!(sb_words(&all), ["root=UUID=x", "rootflags=subvol=@", "ro", "quiet"]);
        assert!(render_grub_cmdline_cfg(&all).contains("GRUB_CMDLINE_LINUX_DEFAULT=\"$GRUB_CMDLINE_LINUX_DEFAULT quiet\""));
    }
}
