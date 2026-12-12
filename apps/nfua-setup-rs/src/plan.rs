//! The immutable install plan and its strict safety validator.
//!
//! A plan is what the wizard (or `--unattended plan.json`) decided; [`validate_plan`] checks it
//! against the [`SystemProbe`] and returns either the human-readable summary steps or every
//! reason it refuses. The runner refuses any plan that does not validate.

use crate::probe::{DiskInfo, PartInfo, SystemProbe, BIOS_GRUB_PARTTYPE};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const GIB: u64 = 1024 * 1024 * 1024;
/// "Erase disk" needs at least this much.
pub const MIN_DISK_BYTES: u64 = 16 * GIB;
/// A root partition needs at least this much.
pub const MIN_ROOT_PART_BYTES: u64 = 15 * GIB;
/// Size of the EFI System Partition "Erase disk" makes.
pub const ESP_SIZE_MIB: u64 = 512;
/// Size of the unencrypted `/boot` partition created when LUKS2 is enabled (required for UEFI Secure Boot).
pub const BOOT_SIZE_MIB: u64 = 1024;
/// Smallest EFI System Partition accepted for reuse (the shipped installer's minimum).
pub const MIN_ESP_BYTES: u64 = 96 * 1024 * 1024;
/// Maximum addressable disk size for a 512-byte-sector MBR partition table (2 TiB).
pub const MBR_MAX_BYTES: u64 = 2 * 1024 * GIB;
/// Minimum passphrase length required for LUKS2 disk encryption.
pub const MIN_LUKS_PASSPHRASE_LEN: usize = 8;

/// True when a BIOS whole-disk install must use GPT + a 1 MiB BIOS boot partition because the
/// target disk exceeds MBR's 2 TiB limit.
pub const fn bios_erase_uses_gpt(uefi: bool, disk_size_bytes: u64) -> bool {
    !uefi && disk_size_bytes > MBR_MAX_BYTES
}

/// Strength rating of a LUKS2 encryption passphrase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassphraseStrength {
    Weak,
    Fair,
    Strong,
    VeryStrong,
}

impl PassphraseStrength {
    pub fn label(self) -> &'static str {
        match self {
            Self::Weak => "Weak",
            Self::Fair => "Fair",
            Self::Strong => "Strong",
            Self::VeryStrong => "Very Strong",
        }
    }

    pub fn level(self) -> u8 {
        match self {
            Self::Weak => 1,
            Self::Fair => 2,
            Self::Strong => 3,
            Self::VeryStrong => 4,
        }
    }
}

/// Score a LUKS2 passphrase into Weak / Fair / Strong / Very Strong.
pub fn passphrase_strength(pass: &str) -> PassphraseStrength {
    let len = pass.chars().count();
    if len < MIN_LUKS_PASSPHRASE_LEN {
        return PassphraseStrength::Weak;
    }
    let has_lower = pass.chars().any(|c| c.is_lowercase());
    let has_upper = pass.chars().any(|c| c.is_uppercase());
    let has_digit = pass.chars().any(|c| c.is_ascii_digit());
    let has_sym = pass.chars().any(|c| !c.is_alphanumeric());
    let classes = usize::from(has_lower) + usize::from(has_upper) + usize::from(has_digit) + usize::from(has_sym);
    if (len >= 16 && classes >= 3) || (len >= 20 && classes >= 2) {
        PassphraseStrength::VeryStrong
    } else if (len >= 12 && classes >= 3) || (len >= 14 && classes >= 2) {
        PassphraseStrength::Strong
    } else if (len >= 8 && classes >= 2) || len >= 10 {
        PassphraseStrength::Fair
    } else {
        PassphraseStrength::Weak
    }
}

/// Validate a LUKS2 encryption passphrase (`>= 8` characters, printable ASCII `0x20..=0x7E` only so
/// non-US keyboard layouts can never lock out the early-boot initramfs prompt).
pub fn validate_luks_passphrase(pass: &str) -> Result<(), String> {
    if pass.chars().count() < MIN_LUKS_PASSPHRASE_LEN {
        return Err(format!("Encryption passphrase must be at least {MIN_LUKS_PASSPHRASE_LEN} characters"));
    }
    if pass.contains(['\n', '\r', '\0']) {
        return Err("Encryption passphrase may not contain line breaks".into());
    }
    if !pass.bytes().all(|b| (b' '..=b'~').contains(&b)) {
        return Err(
            "Encryption passphrase must use printable ASCII characters only (0x20-0x7E) for boot prompt compatibility"
                .into(),
        );
    }
    Ok(())
}

/// Names a new account may not take (system users and pre-existing system groups that would
/// collide with `useradd --user-group`).
pub const RESERVED_USERNAMES: &[&str] = &[
    "root", "live", "nfua", "empower", "daemon", "bin", "sys", "sync", "games", "man", "lp", "mail", "news",
    "uucp", "proxy", "www-data", "backup", "list", "irc", "gnats", "nobody", "nogroup", "messagebus", "lightdm",
    "nfua-dm", "_nfua-dm", "sudo", "admin", "adm", "polkitd", "syslog", "avahi", "colord", "pulse", "rtkit",
    "sshd", "ssh", "dnsmasq", "geoclue", "kernoops", "saned", "cups-pk-helper", "usbmux", "whoopsie",
    "speech-dispatcher", "fwupd-refresh", "tss", "autologin", "cdrom", "dip", "lpadmin", "plugdev",
    "sambashare", "systemd-journal", "audio", "video", "wheel", "netdev", "docker", "disk", "dialout", "fax",
    "voice", "floppy", "tape", "operator", "src", "shadow", "utmp", "sasl", "staff", "users", "tty", "kmem",
    "input", "kvm", "render", "sgx", "bluetooth", "scanner", "crontab", "ssl-cert", "fuse", "libvirt",
    "vboxusers", "pipewire",
];

/// Where the system goes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TargetMode {
    /// Whole disk: UEFI = GPT with a 512 MiB FAT32 ESP + the root partition; BIOS = MBR with
    /// one bootable root partition (what the shipped installer makes; also boots old firmware).
    EraseDisk { disk: String },
    /// Shrink an existing NTFS or ext4 partition and install NFUA OS in a new partition created
    /// from the freed space (dual-boot safe). UEFI requires `efi_part` (reused untouched).
    ShrinkAndInstallAlong {
        source_part: String,
        #[serde(default)]
        efi_part: Option<String>,
        new_existing_bytes: u64,
        nfua_alloc_bytes: u64,
    },
    /// Format only `root_part`; mount the existing `efi_part` without formatting it (dual-boot
    /// safe). UEFI requires `efi_part`.
    ReplacePartition { root_part: String, efi_part: Option<String> },
    /// Full control (expert).
    Manual {
        root_part: String,
        format_root: bool,
        efi_part: Option<String>,
        format_efi: bool,
        home_part: Option<String>,
        format_home: bool,
    },
}

/// Alias for [`TargetMode`].
pub type InstallMode = TargetMode;

/// File system of the system partition. Btrfs (the default, as the shipped installer) gets the
/// subvolumes of `nfua_btrfs::layout::LAYOUT_V2` (`@`, `@home`, `@var_log`, `@var_cache`, `@snapshots`),
/// shared with the snapshot engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RootFs {
    #[default]
    Btrfs,
    Ext4,
}

impl RootFs {
    pub fn as_str(self) -> &'static str {
        match self {
            RootFs::Btrfs => "btrfs",
            RootFs::Ext4 => "ext4",
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountConfig {
    pub full_name: String,
    pub username: String,
    pub password: String,
    pub hostname: String,
    pub autologin: bool,
}

impl std::fmt::Debug for AccountConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccountConfig")
            .field("full_name", &self.full_name)
            .field("username", &self.username)
            .field("password", &"[REDACTED]")
            .field("hostname", &self.hostname)
            .field("autologin", &self.autologin)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegionConfig {
    /// `en_US.UTF-8`
    pub locale: String,
    /// `Europe/Kyiv`
    pub timezone: String,
    /// Main xkb layout, optionally with a variant: `us`, `ua(winkeys)`.
    pub kb_layout: String,
    /// Second layout: `ua`.
    #[serde(default)]
    pub kb_extra: Option<String>,
    /// How the session switches layouts (one of [`KB_SWITCHES`]): `ctrl_shift_release` (default)
    /// and `alt_shift_release` are done by `nfua-sessiond` on key release (no XKB `grp:` option,
    /// so Ctrl+Shift+T / Ctrl+Shift+Esc never flip the layout); `grp:...` is an XKB option; empty
    /// = no switch key.
    #[serde(default = "default_kb_switch")]
    pub kb_switch: String,
}

/// The session's release switch on Ctrl+Shift (the default).
pub const KB_SWITCH_CTRL_SHIFT: &str = "ctrl_shift_release";
/// The session's release switch on Alt+Shift.
pub const KB_SWITCH_ALT_SHIFT: &str = "alt_shift_release";
/// Layout switch choices: (value, label).
pub const KB_SWITCHES: &[(&str, &str)] = &[
    (KB_SWITCH_CTRL_SHIFT, "Ctrl + Shift (on release)"),
    (KB_SWITCH_ALT_SHIFT, "Alt + Shift (on release)"),
    ("grp:win_space_toggle", "Win + Space"),
    ("grp:caps_toggle", "Caps Lock"),
    ("", "None"),
];

pub fn default_kb_switch() -> String {
    KB_SWITCH_CTRL_SHIFT.into()
}

impl RegionConfig {
    /// The switch is done by the session on key release (never an XKB `grp:` option).
    pub fn release_switch(&self) -> bool {
        matches!(self.kb_switch.as_str(), KB_SWITCH_CTRL_SHIFT | KB_SWITCH_ALT_SHIFT)
    }
}

/// A monitor as the live session shows it (RandR), carried into the new user's
/// `~/.config/nfua/settings/display-mode.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MonitorMode {
    /// RandR output name: `eDP-1`, `HDMI-A-0`.
    pub output: String,
    pub w: u32,
    pub h: u32,
    /// Refresh rate (Hz).
    pub rate: f64,
    #[serde(default)]
    pub x: i32,
    #[serde(default)]
    pub y: i32,
    #[serde(default)]
    pub primary: bool,
    /// Physical size (mm), 0 when unknown.
    #[serde(default)]
    pub mm_w: u32,
    #[serde(default)]
    pub mm_h: u32,
}

/// Look and display choices of the wizard's first page, written into the new user's home.
/// Every field is optional so older plans keep working: empty / `None` leaves the session's own
/// first-sign-in defaults.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct OobeConfig {
    /// Shell scale (`1.0`, `1.25`, `1.5`, `2.0`): `~/.config/nfua/shell/scale.json`.
    #[serde(default)]
    pub scale: Option<f64>,
    /// `dark` or `light` (empty: session default): `~/.config/nfua/shell/theme.json`.
    #[serde(default)]
    pub theme: String,
    /// `classic` or `modern` (empty: session default).
    #[serde(default)]
    pub ui_style: String,
    /// Keep the live session's monitor modes (resolution, refresh rate) on the new system.
    #[serde(default)]
    pub apply_live_display: bool,
    /// The live monitors (filled by the wizard from RandR).
    #[serde(default)]
    pub monitors: Vec<MonitorMode>,
}

/// Scales the wizard offers.
pub const OOBE_SCALES: &[f64] = &[1.0, 1.25, 1.5, 1.75, 2.0];

fn yes() -> bool {
    true
}

/// Canonical BCP-47 UI language default (`"en"`).
pub fn default_locale_code() -> String {
    nfua_common_rs::i18n::DEFAULT_LOCALE.into()
}

/// Derive canonical BCP-47 UI `locale_code` from a POSIX `region.locale` (e.g. `uk_UA.UTF-8` -> `"uk"`),
/// falling back to [`default_locale_code`] only when the region locale cannot be resolved.
pub fn derive_locale_code(region_locale: &str) -> String {
    if nfua_common_rs::i18n::is_blocked_locale_tag(region_locale) {
        return default_locale_code();
    }
    nfua_common_rs::i18n::try_resolve_locale(region_locale)
        .map(|m| m.code.to_string())
        .unwrap_or_else(default_locale_code)
}

#[derive(Clone, PartialEq, Serialize)]
pub struct InstallPlan {
    pub mode: TargetMode,
    pub account: AccountConfig,
    pub region: RegionConfig,
    /// Canonical BCP-47 UI language code (`"en"`, `"uk"`, `"de"`, ...), validated via
    /// `nfua_common_rs::i18n::try_resolve_locale` (never `ru*`).
    pub locale_code: String,
    /// Download and install the optional CJK / complex-script IME & font pack for `locale_code`.
    pub install_lang_extras: bool,
    pub uefi: bool,
    pub squashfs_path: PathBuf,
    /// File system for the system partition (and a newly formatted home partition).
    pub root_fs: RootFs,
    /// When the chosen EFI partition already holds another system's `EFI/ubuntu` boot folder:
    /// continue (default; a copy of the folder is kept on the new system) or stop before
    /// anything is written to it.
    pub continue_on_shared_esp: bool,
    /// Display scale, theme and shell style for the new user (wizard page 1).
    pub oobe: OobeConfig,
    /// Encrypt the root system partition with LUKS2 (AES-256-XTS, Argon2id).
    pub encrypt_luks2: bool,
    /// LUKS2 passphrase (required when `encrypt_luks2` is true; never logged).
    pub luks_passphrase: String,
    /// Reboot after installation completes.
    pub reboot: bool,
}

#[derive(Deserialize)]
struct InstallPlanWire {
    mode: TargetMode,
    account: AccountConfig,
    region: RegionConfig,
    #[serde(default)]
    locale_code: Option<String>,
    #[serde(default)]
    install_lang_extras: bool,
    uefi: bool,
    squashfs_path: PathBuf,
    #[serde(default)]
    root_fs: RootFs,
    #[serde(default = "yes")]
    continue_on_shared_esp: bool,
    #[serde(default)]
    oobe: OobeConfig,
    #[serde(default)]
    encrypt_luks2: bool,
    #[serde(default)]
    luks_passphrase: String,
    #[serde(default)]
    reboot: bool,
}

impl<'de> Deserialize<'de> for InstallPlan {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let w = InstallPlanWire::deserialize(deserializer)?;
        let locale_code = match w.locale_code {
            Some(c) => c,
            None => derive_locale_code(&w.region.locale),
        };
        Ok(InstallPlan {
            mode: w.mode,
            account: w.account,
            region: w.region,
            locale_code,
            install_lang_extras: w.install_lang_extras,
            uefi: w.uefi,
            squashfs_path: w.squashfs_path,
            root_fs: w.root_fs,
            continue_on_shared_esp: w.continue_on_shared_esp,
            oobe: w.oobe,
            encrypt_luks2: w.encrypt_luks2,
            luks_passphrase: w.luks_passphrase,
            reboot: w.reboot,
        })
    }
}

impl std::fmt::Debug for InstallPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InstallPlan")
            .field("mode", &self.mode)
            .field("account", &self.account)
            .field("region", &self.region)
            .field("locale_code", &self.locale_code)
            .field("install_lang_extras", &self.install_lang_extras)
            .field("uefi", &self.uefi)
            .field("squashfs_path", &self.squashfs_path)
            .field("root_fs", &self.root_fs)
            .field("continue_on_shared_esp", &self.continue_on_shared_esp)
            .field("oobe", &self.oobe)
            .field("encrypt_luks2", &self.encrypt_luks2)
            .field("luks_passphrase", &"[REDACTED]")
            .field("reboot", &self.reboot)
            .finish()
    }
}

impl InstallPlan {
    /// A plan in the native schema (with `mode` / `account` / `region`).
    pub fn from_json(s: &str) -> Result<Self, String> {
        serde_json::from_str(s).map_err(|e| format!("plan JSON: {e}"))
    }

    /// A plan in either schema: the native one, or the flat `"version": 1` plan of the ISO's
    /// install test (README 6). A version 1 plan takes the firmware mode and the system image
    /// from this computer (`probe`).
    pub fn from_json_any(s: &str, probe: &SystemProbe) -> Result<Self, String> {
        let v: serde_json::Value = serde_json::from_str(s).map_err(|e| format!("plan JSON: {e}"))?;
        if v.get("version").is_some() && v.get("mode").is_none() {
            let flat: PlanV1 = serde_json::from_value(v).map_err(|e| format!("plan JSON (version 1): {e}"))?;
            flat.into_plan(probe)
        } else {
            Self::from_json(s)
        }
    }
}

/// `{"layout": "us", "variant": ""}` of a version 1 plan; `layout` may list several (`us,ua`).
#[derive(Debug, Clone, Deserialize)]
pub struct KeyboardV1 {
    pub layout: String,
    #[serde(default)]
    pub variant: String,
    /// Optional: the layout switch (absent: `ctrl_shift_release`).
    #[serde(default = "default_kb_switch")]
    pub switch: String,
}

/// `user` of a version 1 plan.
#[derive(Clone, Deserialize)]
pub struct UserV1 {
    #[serde(default)]
    pub full_name: String,
    pub login: String,
    pub password: String,
    #[serde(default)]
    pub autologin: bool,
}

impl std::fmt::Debug for UserV1 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UserV1")
            .field("full_name", &self.full_name)
            .field("login", &self.login)
            .field("password", &"[REDACTED]")
            .field("autologin", &self.autologin)
            .finish()
    }
}

fn swap_none() -> String {
    "none".into()
}

fn btrfs_name() -> String {
    "btrfs".into()
}

/// The flat install plan of the ISO's `tests/install.sh` (README 6, "Plan (`--unattended`,
/// version 1)").
#[derive(Clone, Deserialize)]
pub struct PlanV1 {
    pub version: u32,
    pub disk: String,
    #[serde(default)]
    pub erase_disk: bool,
    #[serde(default = "btrfs_name")]
    pub filesystem: String,
    #[serde(default)]
    pub encryption: Option<serde_json::Value>,
    #[serde(default = "swap_none")]
    pub swap: String,
    pub locale: String,
    pub keyboard: KeyboardV1,
    pub timezone: String,
    pub hostname: String,
    pub user: UserV1,
    #[serde(default)]
    pub reboot: bool,
}

impl std::fmt::Debug for PlanV1 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlanV1")
            .field("version", &self.version)
            .field("disk", &self.disk)
            .field("erase_disk", &self.erase_disk)
            .field("filesystem", &self.filesystem)
            .field("encryption", &self.encryption.as_ref().map(|_| "[REDACTED]"))
            .field("swap", &self.swap)
            .field("locale", &self.locale)
            .field("keyboard", &self.keyboard)
            .field("timezone", &self.timezone)
            .field("hostname", &self.hostname)
            .field("user", &self.user)
            .field("reboot", &self.reboot)
            .finish()
    }
}

impl PlanV1 {
    /// The native plan; refuses what this engine does not do (rather than ignoring it).
    pub fn into_plan(self, probe: &SystemProbe) -> Result<InstallPlan, String> {
        if self.version != 1 {
            return Err(format!("plan version {} is not known (only 1)", self.version));
        }
        if !self.erase_disk {
            return Err("a version 1 plan installs with \"erase_disk\": true only; use a native plan (mode \"replace_partition\" or \"manual\") for anything else".into());
        }
        let (encrypt_luks2, luks_passphrase) = match &self.encryption {
            None | Some(serde_json::Value::Null) | Some(serde_json::Value::Bool(false)) => (false, String::new()),
            Some(serde_json::Value::Object(map)) => {
                let pass = map
                    .get("passphrase")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "encryption: expected \"passphrase\" string inside \"encryption\" object".to_string())?;
                validate_luks_passphrase(pass).map_err(|e| format!("encryption: {e}"))?;
                (true, pass.to_string())
            }
            Some(_) => {
                return Err("encryption: use null or {\"passphrase\": \"...\"}".into());
            }
        };
        if self.swap != "none" {
            return Err(format!("swap {:?} is not supported: zram is always on, use \"swap\": \"none\"", self.swap));
        }
        let root_fs = match self.filesystem.as_str() {
            "btrfs" => RootFs::Btrfs,
            "ext4" => RootFs::Ext4,
            other => return Err(format!("file system {other:?} is not offered (btrfs or ext4)")),
        };
        let layouts: Vec<&str> = self.keyboard.layout.split(',').map(str::trim).filter(|l| !l.is_empty()).collect();
        let variants: Vec<&str> = self.keyboard.variant.split(',').map(str::trim).collect();
        let code = |i: usize| -> Option<String> {
            let l = layouts.get(i)?;
            Some(match variants.get(i).filter(|v| !v.is_empty()) {
                Some(v) => format!("{l}({v})"),
                None => l.to_string(),
            })
        };
        let kb_layout = code(0).unwrap_or_else(|| "us".into());
        let locale_code = if nfua_common_rs::i18n::is_blocked_locale_tag(&self.locale) {
            self.locale.clone()
        } else {
            nfua_common_rs::i18n::try_resolve_locale(&self.locale)
                .map(|m| m.code.to_string())
                .unwrap_or_else(default_locale_code)
        };
        Ok(InstallPlan {
            mode: TargetMode::EraseDisk { disk: self.disk },
            account: AccountConfig {
                full_name: self.user.full_name,
                username: self.user.login,
                password: self.user.password,
                hostname: self.hostname,
                autologin: self.user.autologin,
            },
            region: RegionConfig {
                locale: self.locale,
                timezone: self.timezone,
                kb_layout,
                kb_extra: code(1),
                kb_switch: self.keyboard.switch,
            },
            locale_code,
            install_lang_extras: false,
            uefi: probe.uefi,
            squashfs_path: probe.squashfs_path.clone().unwrap_or_default(),
            root_fs,
            continue_on_shared_esp: true,
            oobe: OobeConfig::default(),
            encrypt_luks2,
            luks_passphrase,
            reboot: self.reboot,
        })
    }
}

/// One line of the summary page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanSummaryStep {
    pub title: String,
    pub detail: String,
    /// Erases data (shown in red by the wizard).
    pub destructive: bool,
}

fn step(title: &str, detail: String, destructive: bool) -> PlanSummaryStep {
    PlanSummaryStep { title: title.into(), detail, destructive }
}

/// `^[a-z_][a-z0-9_-]{0,31}$`
pub fn username_valid(u: &str) -> bool {
    let mut c = u.chars();
    matches!(c.next(), Some(f) if f.is_ascii_lowercase() || f == '_')
        && u.len() <= 32
        && c.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// `^[a-zA-Z0-9-]{1,63}$`, not starting or ending with `-`.
pub fn hostname_valid(h: &str) -> bool {
    (1..=63).contains(&h.len())
        && h.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        && !h.starts_with('-')
        && !h.ends_with('-')
}

pub fn gib(b: u64) -> String {
    format!("{:.1} GiB", b as f64 / GIB as f64)
}

fn disk_label(d: &DiskInfo) -> String {
    let model = if d.model.is_empty() { "disk".to_string() } else { d.model.clone() };
    format!("{} ({model}, {})", d.path, gib(d.size_bytes))
}

/// Checks shared by every partition the plan writes to or mounts.
fn check_usable_part<'a>(
    probe: &'a SystemProbe,
    path: &str,
    what: &str,
    errs: &mut Vec<String>,
) -> Option<(&'a DiskInfo, &'a PartInfo)> {
    let Some((d, p)) = probe.partition(path) else {
        errs.push(format!("{what} {path} was not found on this computer"));
        return None;
    };
    if d.is_live_media || probe.live_disk.as_deref() == Some(d.path.as_str()) {
        errs.push(format!("{what} {path} is on the live medium {}: refused", d.path));
    }
    if d.is_active_root || probe.active_root_disk.as_deref() == Some(d.path.as_str()) {
        errs.push(format!("{what} {path} is on the disk of the running system {}: refused", d.path));
    }
    if let Some(m) = &p.mountpoint {
        errs.push(format!("{what} {path} is in use (mounted at {m}): unmount it first"));
    }
    if !p.active_holders.is_empty() {
        errs.push(format!(
            "{what} {path} is in use by active device mapping(s) ({}): close or deactivate them first",
            p.active_holders.join(", ")
        ));
    }
    Some((d, p))
}

fn check_root_part(probe: &SystemProbe, plan: &InstallPlan, path: &str, errs: &mut Vec<String>) -> Option<(DiskInfo, PartInfo)> {
    let (d, p) = check_usable_part(probe, path, "System partition", errs)?;
    if p.is_esp {
        errs.push(format!("System partition {path} is an EFI System Partition: it is never formatted as the system"));
    }
    if p.size_bytes < MIN_ROOT_PART_BYTES {
        errs.push(format!("System partition {path} is {}; at least {} is needed", gib(p.size_bytes), gib(MIN_ROOT_PART_BYTES)));
    }
    if probe.squashfs_unpacked_bytes > 0 && p.size_bytes < probe.squashfs_unpacked_bytes + 4 * GIB {
        errs.push(format!(
            "System partition {path} ({}) is too small for the system ({} + 4 GiB free)",
            gib(p.size_bytes),
            gib(probe.squashfs_unpacked_bytes)
        ));
    }
    if !plan.uefi && d.pttype == "gpt" && !d.partitions.iter().any(|q| q.parttype == BIOS_GRUB_PARTTYPE) {
        errs.push(format!(
            "{} has a GPT partition table but no BIOS boot partition: the boot loader cannot be installed in BIOS mode",
            d.path
        ));
    }
    Some((d.clone(), p.clone()))
}

fn check_esp(probe: &SystemProbe, path: &str, root: &str, errs: &mut Vec<String>) -> Option<PartInfo> {
    if path == root {
        errs.push(format!("EFI partition {path} is the same as the system partition"));
        return None;
    }
    let (_, p) = check_usable_part(probe, path, "EFI partition", errs)?;
    if !p.is_esp {
        errs.push(format!("{path} is not an EFI System Partition"));
    }
    if p.size_bytes < MIN_ESP_BYTES {
        errs.push(format!("EFI partition {path} is {}; at least 96 MiB is needed", gib(p.size_bytes)));
    }
    Some(p.clone())
}

fn check_account(a: &AccountConfig, errs: &mut Vec<String>) {
    if !username_valid(&a.username) {
        errs.push(format!(
            "User name {:?} is not valid: lower-case letters, digits, '_' and '-', starting with a letter or '_', at most 32",
            a.username
        ));
    } else if RESERVED_USERNAMES.contains(&a.username.as_str()) || a.username.starts_with("systemd-") {
        errs.push(format!("User name {:?} is reserved by the system", a.username));
    }
    if !hostname_valid(&a.hostname) {
        errs.push(format!("Computer name {:?} is not valid: letters, digits and '-', 1 to 63", a.hostname));
    }
    if a.password.is_empty() {
        errs.push("The password is empty".into());
    }
    if a.password.contains(['\n', '\r', '\0']) {
        errs.push("The password contains a line break".into());
    }
    if a.full_name.contains([':', '\n', '\r', '\0', ',']) {
        errs.push("The full name may not contain ':', ',' or line breaks".into());
    }
}

fn check_region(r: &RegionConfig, errs: &mut Vec<String>) {
    if !crate::system::locale_allowed(&r.locale) {
        errs.push(format!("Language {:?} is not available", r.locale));
    }
    if !crate::system::timezone_allowed(&r.timezone) {
        errs.push(format!("Time zone {:?} is not available", r.timezone));
    }
    if !crate::system::keyboard_allowed(&r.kb_layout) {
        errs.push(format!("Keyboard layout {:?} is not available", r.kb_layout));
    }
    if let Some(x) = &r.kb_extra {
        if !crate::system::keyboard_allowed(x) {
            errs.push(format!("Keyboard layout {x:?} is not available"));
        }
    }
    let grp_ok = r.kb_switch.strip_prefix("grp:").is_some_and(|n| {
        !n.is_empty() && n.len() <= 40 && n.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    });
    if !(r.kb_switch.is_empty() || r.release_switch() || grp_ok) {
        errs.push(format!("Layout switch {:?} is not known", r.kb_switch));
    }
}

fn check_oobe(o: &OobeConfig, errs: &mut Vec<String>) {
    if let Some(s) = o.scale {
        if !(s.is_finite() && (1.0..=3.0).contains(&s)) {
            errs.push(format!("Display scale {s} is out of range (100 % to 300 %)"));
        }
    }
    if !matches!(o.theme.as_str(), "" | "dark" | "light") {
        errs.push(format!("Theme {:?} is not known (dark or light)", o.theme));
    }
    if !matches!(o.ui_style.as_str(), "" | "classic" | "modern") {
        errs.push(format!("Shell style {:?} is not known (classic or modern)", o.ui_style));
    }
    for m in &o.monitors {
        let name_ok = !m.output.is_empty() && m.output.len() <= 64 && m.output.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
        if !name_ok || m.w == 0 || m.h == 0 || m.w > 16384 || m.h > 16384 || !(m.rate.is_finite() && m.rate > 0.0 && m.rate < 1000.0) {
            errs.push(format!("Monitor {:?} ({}x{} @ {} Hz) is not valid", m.output, m.w, m.h, m.rate));
        }
    }
}

/// Check the plan against this machine. `Ok` = the summary steps; `Err` = every refusal.
pub fn validate_plan(plan: &InstallPlan, probe: &SystemProbe) -> Result<Vec<PlanSummaryStep>, Vec<String>> {
    let mut errs = Vec::new();
    let mut steps = Vec::new();
    check_account(&plan.account, &mut errs);
    check_region(&plan.region, &mut errs);
    if nfua_common_rs::i18n::is_blocked_locale_tag(&plan.locale_code)
        || nfua_common_rs::i18n::try_resolve_locale(&plan.locale_code).is_none()
    {
        errs.push(format!("Language code {:?} is not supported", plan.locale_code));
    }
    check_oobe(&plan.oobe, &mut errs);
    if plan.squashfs_path.as_os_str().is_empty() {
        errs.push("No system image (squashfs) was found on the live medium".into());
    } else if let Err(e) = crate::squashfs::check_plan_image(&plan.squashfs_path, probe.squashfs_path.as_deref()) {
        errs.push(e);
    }
    if plan.uefi != probe.uefi {
        errs.push(format!(
            "The plan is for {} but this computer started in {} mode",
            if plan.uefi { "UEFI" } else { "BIOS" },
            if probe.uefi { "UEFI" } else { "BIOS" }
        ));
    }
    let fs = plan.root_fs.as_str();
    match &plan.mode {
        TargetMode::EraseDisk { disk } => match probe.disk(disk) {
            None => errs.push(format!("Disk {disk} was not found on this computer")),
            Some(d) => {
                if d.is_live_media || probe.live_disk.as_deref() == Some(disk.as_str()) {
                    errs.push(format!("{disk} is the live medium this system runs from: refused"));
                }
                if d.is_active_root || probe.active_root_disk.as_deref() == Some(disk.as_str()) {
                    errs.push(format!("{disk} holds the running system: refused"));
                }
                let min_disk = if plan.encrypt_luks2 {
                    MIN_DISK_BYTES + BOOT_SIZE_MIB * 1024 * 1024
                } else {
                    MIN_DISK_BYTES
                };
                if d.size_bytes < min_disk {
                    errs.push(format!("{disk} is {}; at least {} is needed", gib(d.size_bytes), gib(min_disk)));
                }
                let unpacked_headroom = if plan.encrypt_luks2 { 6 * GIB } else { 5 * GIB };
                if probe.squashfs_unpacked_bytes > 0 && d.size_bytes < probe.squashfs_unpacked_bytes + unpacked_headroom {
                    errs.push(format!("{disk} is too small for the system ({})", gib(probe.squashfs_unpacked_bytes)));
                }
                if let Some(m) = &d.mountpoint {
                    errs.push(format!("{disk} is in use (mounted at {m}): unmount it first"));
                }
                if !d.active_holders.is_empty() {
                    errs.push(format!(
                        "{disk} is in use by active device mapping(s) ({}): close or deactivate them first",
                        d.active_holders.join(", ")
                    ));
                }
                for p in &d.partitions {
                    if let Some(m) = &p.mountpoint {
                        errs.push(format!("{} on {disk} is in use (mounted at {m}): unmount it first", p.path));
                    }
                    if !p.active_holders.is_empty() {
                        errs.push(format!(
                            "{} on {disk} is in use by active device mapping(s) ({}): close or deactivate them first",
                            p.path,
                            p.active_holders.join(", ")
                        ));
                    }
                }
                let lost: Vec<String> = d
                    .partitions
                    .iter()
                    .map(|p| match &p.os_hint {
                        Some(h) => format!("{} ({h})", p.path),
                        None => p.path.clone(),
                    })
                    .collect();
                steps.push(step(
                    "Erase disk",
                    if lost.is_empty() {
                        format!("Erase {}", disk_label(d))
                    } else {
                        format!("Erase {} and everything on it: {}", disk_label(d), lost.join(", "))
                    },
                    true,
                ));
                let bios_gpt = bios_erase_uses_gpt(plan.uefi, d.size_bytes);
                steps.push(step(
                    "Partition",
                    match (plan.uefi, bios_gpt, plan.encrypt_luks2) {
                        (true, _, true) => format!(
                            "New GPT: {ESP_SIZE_MIB} MiB EFI System Partition (FAT32) + {BOOT_SIZE_MIB} MiB ext4 /boot + encrypted {fs} system partition"
                        ),
                        (true, _, false) => format!(
                            "New GPT: {ESP_SIZE_MIB} MiB EFI System Partition (FAT32) + {fs} system partition"
                        ),
                        (false, true, true) => format!(
                            "New GPT (> 2 TiB disk): 1 MiB BIOS boot partition + {BOOT_SIZE_MIB} MiB ext4 /boot + encrypted {fs} system partition"
                        ),
                        (false, true, false) => format!(
                            "New GPT (> 2 TiB disk): 1 MiB BIOS boot partition + {fs} system partition"
                        ),
                        (false, false, true) => format!(
                            "New MBR: {BOOT_SIZE_MIB} MiB bootable ext4 /boot + encrypted {fs} system partition"
                        ),
                        (false, false, false) => format!("New MBR: one bootable {fs} system partition"),
                    },
                    true,
                ));
            }
        },
        TargetMode::ShrinkAndInstallAlong { source_part, efi_part, new_existing_bytes, nfua_alloc_bytes } => {
            if let Some((d, p)) = check_usable_part(probe, source_part, "Partition to shrink", &mut errs) {
                if !plan.uefi && d.pttype == "gpt" && !d.partitions.iter().any(|q| q.parttype == BIOS_GRUB_PARTTYPE) {
                    errs.push(format!(
                        "{} has a GPT partition table but no BIOS boot partition: the boot loader cannot be installed in BIOS mode",
                        d.path
                    ));
                }
                if let Err(e) = crate::shrink::check_mbr_shrink_eligibility(d, p, *nfua_alloc_bytes) {
                    errs.push(e);
                }
                match crate::shrink::shrink_plan_exact(p, *new_existing_bytes, *nfua_alloc_bytes) {
                    Ok(sp) => {
                        if probe.squashfs_unpacked_bytes > 0 && sp.nfua_alloc_bytes < probe.squashfs_unpacked_bytes + 4 * GIB {
                            errs.push(format!(
                                "New NFUA OS partition ({}) is too small for the system ({} + 4 GiB free)",
                                gib(sp.nfua_alloc_bytes),
                                gib(probe.squashfs_unpacked_bytes)
                            ));
                        }
                        steps.push(step(
                            "Shrink partition",
                            format!(
                                "Shrink {source_part} ({}) from {} to {} (files kept)",
                                sp.fs_type.display_label(),
                                gib(sp.old_size_bytes),
                                gib(sp.new_existing_bytes)
                            ),
                            false,
                        ));
                        steps.push(step(
                            "Create partition",
                            format!("Create {} {fs} partition for NFUA OS on {}", gib(sp.nfua_alloc_bytes), d.path),
                            false,
                        ));
                    }
                    Err(e) => errs.push(e),
                }
            }
            match (plan.uefi, efi_part) {
                (true, None) => errs.push("UEFI needs an EFI System Partition: choose one".into()),
                (true, Some(e)) => {
                    if check_esp(probe, e, source_part, &mut errs).is_some() {
                        steps.push(step("EFI partition", format!("Use {e} as /boot/efi (kept, not formatted)"), false));
                    }
                }
                (false, _) => {}
            }
        }
        TargetMode::ReplacePartition { root_part, efi_part } => {
            if let Some((_, p)) = check_root_part(probe, plan, root_part, &mut errs) {
                steps.push(step(
                    "Format",
                    format!("Format {root_part} ({}, {}) as {fs}", gib(p.size_bytes), p.os_hint.as_deref().unwrap_or("empty")),
                    true,
                ));
            }
            match (plan.uefi, efi_part) {
                (true, None) => errs.push("UEFI needs an EFI System Partition: choose one".into()),
                (true, Some(e)) => {
                    if check_esp(probe, e, root_part, &mut errs).is_some() {
                        steps.push(step("EFI partition", format!("Use {e} as /boot/efi (kept, not formatted)"), false));
                    }
                }
                (false, _) => {}
            }
        }
        TargetMode::Manual { root_part, format_root, efi_part, format_efi, home_part, format_home } => {
            if let Some((_, _)) = check_root_part(probe, plan, root_part, &mut errs) {
                if *format_root {
                    steps.push(step("Format", format!("Format {root_part} as {fs} (/)"), true));
                } else {
                    errs.push(format!(
                        "System partition {root_part} must be formatted: installing over an unformatted / is not allowed"
                    ));
                }
            }
            match (plan.uefi, efi_part) {
                (true, None) => errs.push("UEFI needs an EFI System Partition: choose one".into()),
                (true, Some(e)) => {
                    if check_esp(probe, e, root_part, &mut errs).is_some() {
                        steps.push(if *format_efi {
                            step("EFI partition", format!("Format {e} as FAT32 (/boot/efi): other systems' boot files on it are erased"), true)
                        } else {
                            step("EFI partition", format!("Use {e} as /boot/efi (kept, not formatted)"), false)
                        });
                    }
                }
                (false, _) => {}
            }
            if let Some(h) = home_part {
                if h == root_part || efi_part.as_deref() == Some(h.as_str()) {
                    errs.push(format!("Home partition {h} is also used for another purpose"));
                } else if let Some((_, p)) = check_usable_part(probe, h, "Home partition", &mut errs) {
                    if p.is_esp {
                        errs.push(format!("Home partition {h} is an EFI System Partition"));
                    }
                    if *format_home {
                        steps.push(step("Home partition", format!("Format {h} as {fs} (/home)"), true));
                    } else if !matches!(p.fstype.as_str(), "ext4" | "btrfs" | "xfs") {
                        errs.push(format!("{h} has no Linux file system ({:?}): it has to be formatted", p.fstype));
                    } else {
                        steps.push(step("Home partition", format!("Use {h} ({}) as /home, files kept", p.fstype), false));
                    }
                }
            }
        }
    }
    if plan.encrypt_luks2 {
        if let Err(e) = validate_luks_passphrase(&plan.luks_passphrase) {
            errs.push(e);
        }
        if !matches!(plan.mode, TargetMode::EraseDisk { .. }) {
            errs.push(
                "LUKS2 encryption requires Erase disk mode so a separate unencrypted 1024 MiB /boot partition can be created"
                    .into(),
            );
        }
        steps.push(step(
            "Encryption",
            format!(
                "Encrypt NFUA OS system partition with LUKS2 (AES-256-XTS, Argon2id) + unencrypted {BOOT_SIZE_MIB} MiB ext4 /boot"
            ),
            false,
        ));
    }
    let r = &plan.region;
    steps.push(step("Copy system", format!("Copy NFUA OS from {}", plan.squashfs_path.display()), false));
    steps.push(step(
        "Region",
        format!(
            "Language {}, time zone {}, keyboard {}{}{}",
            r.locale,
            r.timezone,
            r.kb_layout,
            r.kb_extra.as_deref().map(|x| format!(" + {x}")).unwrap_or_default(),
            if r.kb_extra.is_some() {
                format!(", switch {}", KB_SWITCHES.iter().find(|s| s.0 == r.kb_switch).map_or(r.kb_switch.as_str(), |s| s.1))
            } else {
                String::new()
            }
        ),
        false,
    ));
    if plan.install_lang_extras {
        if let Some(pack) = crate::system::language_extra_pack(&plan.locale_code) {
            let ime_note = if pack.needs_fcitx5 {
                format!(" + /etc/environment.d/{}", crate::system::IME_DROPIN_FILENAME)
            } else {
                String::new()
            };
            steps.push(step(
                "Language extras",
                format!("{} ({}){}", pack.title, pack.apt_packages.join(", "), ime_note),
                false,
            ));
        }
    }
    let a = &plan.account;
    steps.push(step(
        "Account",
        format!(
            "User {} ({}), computer name {}{}",
            a.username,
            if a.full_name.is_empty() { "no full name" } else { &a.full_name },
            a.hostname,
            if a.autologin { ", signs in automatically" } else { "" }
        ),
        false,
    ));
    steps.push(step("Boot loader", boot_loader_line(plan, probe, BootSetup::detect()), false));
    if errs.is_empty() {
        Ok(steps)
    } else {
        Err(errs)
    }
}

/// How the installer on this system sets up start-up, which decides what the summary may promise.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootSetup {
    /// `nfua-bootctl` runs: the fast start ([`boot_mode`]: systemd-boot or lean GRUB).
    Fast,
    /// The live system's `install-step` does the boot steps (or `nfua-bootctl` is missing): GRUB
    /// with the full start-up image, whatever [`boot_mode`] would pick.
    Grub,
}

impl BootSetup {
    /// The same choice the installer makes when it runs here.
    pub fn detect() -> Self {
        if crate::runner::detect_step_command().is_some() || !std::path::Path::new(crate::runner::BOOTCTL).exists() {
            BootSetup::Grub
        } else {
            BootSetup::Fast
        }
    }
}

/// The "Boot loader" line of the summary: what the installer really puts on the disk.
pub fn boot_loader_line(plan: &InstallPlan, probe: &SystemProbe, setup: BootSetup) -> String {
    let others = if other_os_present(plan, probe) { " with the other systems in its menu" } else { "" };
    match (setup, boot_mode(plan, probe)) {
        (_, BootMode::Bios) => format!("GRUB (BIOS) on {}{others}", boot_disk(plan).unwrap_or_default()),
        (BootSetup::Fast, BootMode::SdBoot) => "systemd-boot + unified kernel image (UEFI); Secure Boot via the signed GRUB router to the Canonical kernel; firmware entry \"NFUA OS\"".into(),
        (BootSetup::Fast, BootMode::GrubLean) => "GRUB (UEFI, Secure Boot) with other systems in its menu; firmware entry \"NFUA OS\"".into(),
        (BootSetup::Grub, _) => format!("GRUB (UEFI, Secure Boot through the signed shim){others}; firmware entry \"NFUA OS\""),
    }
}

/// Another operating system stays on this computer (dual boot): the shrink mode always, or a
/// recognised system on a partition the plan keeps.
pub fn other_os_present(plan: &InstallPlan, probe: &SystemProbe) -> bool {
    if matches!(plan.mode, TargetMode::ShrinkAndInstallAlong { .. }) {
        return true;
    }
    for d in probe.target_disks() {
        if let TargetMode::EraseDisk { disk } = &plan.mode {
            if d.path == *disk {
                continue;
            }
        }
        for p in &d.partitions {
            let skip = match &plan.mode {
                TargetMode::ReplacePartition { root_part, .. } => p.path == *root_part,
                TargetMode::Manual { root_part, home_part, .. } => {
                    p.path == *root_part || home_part.as_deref() == Some(p.path.as_str())
                }
                _ => false,
            };
            if skip || p.is_esp {
                continue;
            }
            if let Some(hint) = &p.os_hint {
                if !matches!(
                    hint.as_str(),
                    "" | "EFI system" | "Reserved (other system)" | "BIOS boot" | "Linux swap" | "exFAT data" | "FAT data"
                ) {
                    return true;
                }
            }
        }
    }
    false
}

/// How the installed system starts (see `nfua-bootctl`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum BootMode {
    /// UEFI, own EFI partition with room: shim → signed GRUB router → systemd-boot + NFUA
    /// unified kernel image (Secure Boot off) or the Canonical kernel (Secure Boot on).
    SdBoot,
    /// UEFI with a small or shared EFI partition, or another system on the computer: the GRUB
    /// menu (hidden when alone) with the same Secure Boot kernel switch and lean start-up image.
    GrubLean,
    /// Legacy BIOS GRUB with the lean start-up image.
    Bios,
}

impl BootMode {
    pub fn as_str(self) -> &'static str {
        match self {
            BootMode::SdBoot => "sdboot",
            BootMode::GrubLean => "grub-lean",
            BootMode::Bios => "bios",
        }
    }
}

/// EFI partition size that leaves room for the start-up image files of systemd-boot mode
/// (two NFUA kernels, the all-drivers image and two Canonical kernels need about 200 MiB).
pub const SDBOOT_MIN_ESP_BYTES: u64 = 300 * 1024 * 1024;

/// The boot mode for a plan: systemd-boot only on UEFI with an EFI partition this install
/// formats itself (fresh, at least 300 MiB) and no other system on the computer.
pub fn boot_mode(plan: &InstallPlan, probe: &SystemProbe) -> BootMode {
    if !plan.uefi {
        return BootMode::Bios;
    }
    if other_os_present(plan, probe) {
        return BootMode::GrubLean;
    }
    let fresh_esp_bytes = match &plan.mode {
        TargetMode::EraseDisk { .. } => Some(ESP_SIZE_MIB * 1024 * 1024),
        TargetMode::Manual { efi_part: Some(e), format_efi: true, .. } => probe.partition(e).map(|(_, p)| p.size_bytes),
        _ => None,
    };
    match fresh_esp_bytes {
        Some(b) if b >= SDBOOT_MIN_ESP_BYTES => BootMode::SdBoot,
        _ => BootMode::GrubLean,
    }
}

/// The disk the BIOS boot loader goes to (the system partition's disk).
pub fn boot_disk(plan: &InstallPlan) -> Option<String> {
    match &plan.mode {
        TargetMode::EraseDisk { disk } => Some(disk.clone()),
        TargetMode::ShrinkAndInstallAlong { source_part: root_part, .. }
        | TargetMode::ReplacePartition { root_part, .. }
        | TargetMode::Manual { root_part, .. } => crate::probe::disk_of_partition(root_part),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::probe::parse_lsblk_json;
    use crate::probe::tests::{LSBLK_ARENA, LSBLK_INSTALLED};

    pub fn live_probe() -> SystemProbe {
        let (disks, live_disk, active_root_disk) = parse_lsblk_json(LSBLK_ARENA).unwrap();
        SystemProbe {
            uefi: true,
            squashfs_path: Some("/cdrom/casper/filesystem.squashfs".into()),
            squashfs_bytes: 3 * GIB,
            squashfs_unpacked_bytes: 9 * GIB,
            disks,
            live_disk,
            active_root_disk,
            gpu_vendor: "amd".into(),
            ram_gb: 16.0,
            screen_res: Some((1920, 1080)),
            safe_graphics: false,
            online: false,
        }
    }

    pub fn plan(mode: TargetMode) -> InstallPlan {
        InstallPlan {
            mode,
            account: AccountConfig {
                full_name: "Anna Smith".into(),
                username: "anna".into(),
                password: "secret pass".into(),
                hostname: "anna-pc".into(),
                autologin: false,
            },
            region: RegionConfig {
                locale: "uk_UA.UTF-8".into(),
                timezone: "Europe/Kyiv".into(),
                kb_layout: "us".into(),
                kb_extra: Some("ua".into()),
                kb_switch: default_kb_switch(),
            },
            locale_code: "uk".into(),
            install_lang_extras: false,
            uefi: true,
            squashfs_path: "/cdrom/casper/filesystem.squashfs".into(),
            root_fs: RootFs::Btrfs,
            continue_on_shared_esp: true,
            oobe: OobeConfig::default(),
            encrypt_luks2: false,
            luks_passphrase: String::new(),
            reboot: false,
        }
    }

    fn errs(p: &InstallPlan, probe: &SystemProbe) -> Vec<String> {
        validate_plan(p, probe).expect_err("plan should be refused")
    }

    fn has(errs: &[String], needle: &str) -> bool {
        errs.iter().any(|e| e.contains(needle))
    }

    #[test]
    fn erase_disk_ok_summary() {
        let p = plan(TargetMode::EraseDisk { disk: "/dev/sda".into() });
        let s = validate_plan(&p, &live_probe()).unwrap();
        assert!(s[0].destructive && s[0].detail.contains("/dev/sda1 (Linux file system)"));
        assert!(s[1].detail.contains("512 MiB EFI"));
        assert!(s.iter().any(|x| x.title == "Account" && x.detail.contains("anna-pc")));
        assert!(s.iter().any(|x| x.title == "Region" && x.detail.contains("us + ua")));
    }

    #[test]
    fn refuses_live_disk() {
        let e = errs(&plan(TargetMode::EraseDisk { disk: "/dev/sdb".into() }), &live_probe());
        assert!(has(&e, "live medium"), "{e:?}");
        let e = errs(
            &plan(TargetMode::ReplacePartition { root_part: "/dev/sdb1".into(), efi_part: Some("/dev/sdb2".into()) }),
            &live_probe(),
        );
        assert!(has(&e, "System partition /dev/sdb1 is on the live medium"));
        assert!(has(&e, "EFI partition /dev/sdb2 is on the live medium"));
    }

    #[test]
    fn refuses_active_root_disk() {
        let (disks, live_disk, active_root_disk) = parse_lsblk_json(LSBLK_INSTALLED).unwrap();
        let probe = SystemProbe { uefi: true, disks, live_disk, active_root_disk, ..Default::default() };
        let e = errs(&plan(TargetMode::EraseDisk { disk: "/dev/sda".into() }), &probe);
        assert!(has(&e, "holds the running system"), "{e:?}");
        assert!(has(&e, "mounted at /boot/efi"));
        // the flag alone (no active_root_disk) also blocks
        let mut probe2 = probe.clone();
        probe2.active_root_disk = None;
        assert!(has(&errs(&plan(TargetMode::EraseDisk { disk: "/dev/sda".into() }), &probe2), "running system"));
    }

    #[test]
    fn refuses_tiny_disk_and_unknown_disk() {
        let (disks, _, active) = parse_lsblk_json(LSBLK_INSTALLED).unwrap();
        let probe = SystemProbe { uefi: true, disks, active_root_disk: active, ..Default::default() };
        let e = errs(&plan(TargetMode::EraseDisk { disk: "/dev/vda".into() }), &probe);
        assert!(has(&e, "at least 16.0 GiB"), "{e:?}");
        let e = errs(&plan(TargetMode::EraseDisk { disk: "/dev/sdq".into() }), &probe);
        assert!(has(&e, "not found"));
    }

    #[test]
    fn replace_partition_arena_ok() {
        let p = plan(TargetMode::ReplacePartition {
            root_part: "/dev/nvme0n1p4".into(),
            efi_part: Some("/dev/nvme0n1p1".into()),
        });
        let s = validate_plan(&p, &live_probe()).unwrap();
        assert!(s.iter().any(|x| x.title == "Format" && x.destructive && x.detail.contains("/dev/nvme0n1p4")));
        let efi = s.iter().find(|x| x.title == "EFI partition").unwrap();
        assert!(!efi.destructive && efi.detail.contains("not formatted"));
    }

    #[test]
    fn replace_partition_blocks() {
        let pr = live_probe();
        // too small
        let e = errs(&plan(TargetMode::ReplacePartition { root_part: "/dev/nvme0n1p5".into(), efi_part: Some("/dev/nvme0n1p1".into()) }), &pr);
        assert!(has(&e, "at least 15.0 GiB"), "{e:?}");
        // ESP as root
        let e = errs(&plan(TargetMode::ReplacePartition { root_part: "/dev/nvme0n1p1".into(), efi_part: Some("/dev/nvme0n1p1".into()) }), &pr);
        assert!(has(&e, "is an EFI System Partition"));
        assert!(has(&e, "same as the system partition"));
        // UEFI without ESP
        let e = errs(&plan(TargetMode::ReplacePartition { root_part: "/dev/nvme0n1p4".into(), efi_part: None }), &pr);
        assert!(has(&e, "UEFI needs an EFI System Partition"));
        // not an ESP
        let e = errs(&plan(TargetMode::ReplacePartition { root_part: "/dev/nvme0n1p4".into(), efi_part: Some("/dev/nvme0n1p3".into()) }), &pr);
        assert!(has(&e, "not an EFI System Partition"));
        // mounted
        let mut pr2 = pr.clone();
        pr2.disks[2].partitions[3].mountpoint = Some("/media/x".into());
        let e = errs(&plan(TargetMode::ReplacePartition { root_part: "/dev/nvme0n1p4".into(), efi_part: Some("/dev/nvme0n1p1".into()) }), &pr2);
        assert!(has(&e, "mounted at /media/x"));
        // unknown partition
        let e = errs(&plan(TargetMode::ReplacePartition { root_part: "/dev/nvme9n1p1".into(), efi_part: Some("/dev/nvme0n1p1".into()) }), &pr);
        assert!(has(&e, "not found"));
    }

    #[test]
    fn bios_rules() {
        let mut pr = live_probe();
        pr.uefi = false;
        let mut p = plan(TargetMode::ReplacePartition { root_part: "/dev/nvme0n1p4".into(), efi_part: None });
        p.uefi = false;
        let e = errs(&p, &pr);
        assert!(has(&e, "no BIOS boot partition"), "{e:?}");
        let mut p = plan(TargetMode::EraseDisk { disk: "/dev/sda".into() });
        p.uefi = false;
        let s = validate_plan(&p, &pr).unwrap();
        assert!(s.iter().any(|x| x.detail.contains("New MBR")));
        assert!(s.iter().any(|x| x.detail.contains("GRUB (BIOS) on /dev/sda")));
        // firmware mode mismatch
        let p = plan(TargetMode::EraseDisk { disk: "/dev/sda".into() });
        assert!(has(&errs(&p, &pr), "started in BIOS mode"));
    }

    #[test]
    fn account_and_region_blocks() {
        let pr = live_probe();
        let base = plan(TargetMode::EraseDisk { disk: "/dev/sda".into() });
        for bad in ["root", "live", "nfua", "Anna", "1anna", "an na", "", "a".repeat(33).as_str(), "anna$", "systemd-x"] {
            let mut p = base.clone();
            p.account.username = bad.into();
            assert!(has(&errs(&p, &pr), "User name"), "{bad:?} accepted");
        }
        for good in ["anna", "_svc", "a-b_c9", &"a".repeat(32)] {
            let mut p = base.clone();
            p.account.username = good.to_string();
            assert!(validate_plan(&p, &pr).is_ok(), "{good:?} refused");
        }
        for bad in ["", "-pc", "pc-", "my pc", "a.b", &"h".repeat(64), "ПК"] {
            let mut p = base.clone();
            p.account.hostname = bad.to_string();
            assert!(has(&errs(&p, &pr), "Computer name"), "{bad:?} accepted");
        }
        let mut p = base.clone();
        p.account.password.clear();
        assert!(has(&errs(&p, &pr), "password is empty"));
        let mut p = base.clone();
        p.account.password = "a\nb".into();
        assert!(has(&errs(&p, &pr), "line break"));
        let mut p = base.clone();
        p.account.full_name = "A:B".into();
        assert!(has(&errs(&p, &pr), "full name"));
        let mut p = base.clone();
        p.region.locale = "ru_RU.UTF-8".into();
        p.region.kb_extra = Some("ru".into());
        p.region.timezone = "../../x".into();
        let e = errs(&p, &pr);
        assert!(has(&e, "Language") && has(&e, "Keyboard") && has(&e, "Time zone"));
        let mut p = base.clone();
        p.squashfs_path = PathBuf::new();
        assert!(has(&errs(&p, &pr), "squashfs"));
        // Any existing file that is not a squashfs image is refused before a disk is touched.
        let mut p = base.clone();
        p.squashfs_path = "/etc/passwd".into();
        assert!(has(&errs(&p, &pr), "/etc/passwd is not a usable system image"));
        let mut p = base.clone();
        p.squashfs_path = "/nonexistent/other.squashfs".into();
        assert!(has(&errs(&p, &pr), "not found"));
        let mut p = base.clone();
        p.squashfs_path = "/".into();
        assert!(has(&errs(&p, &pr), "not a regular file"));
        let mut p = base.clone();
        p.squashfs_path = "relative.squashfs".into();
        assert!(has(&errs(&p, &pr), "absolute"));
    }

    #[test]
    fn manual_mode() {
        let pr = live_probe();
        let m = |format_root, format_efi, home: Option<&str>, format_home| {
            plan(TargetMode::Manual {
                root_part: "/dev/nvme0n1p4".into(),
                format_root,
                efi_part: Some("/dev/nvme0n1p1".into()),
                format_efi,
                home_part: home.map(Into::into),
                format_home,
            })
        };
        let s = validate_plan(&m(true, true, Some("/dev/sda1"), false), &pr).unwrap();
        assert!(s.iter().any(|x| x.title == "EFI partition" && x.destructive));
        assert!(s.iter().any(|x| x.title == "Home partition" && !x.destructive && x.detail.contains("files kept")));
        assert!(has(&errs(&m(false, false, None, false), &pr), "must be formatted"), "unformatted / is refused");
        let e = errs(&m(true, false, Some("/dev/nvme0n1p3"), false), &pr);
        assert!(has(&e, "no Linux file system"), "{e:?}");
        let e = errs(&m(true, false, Some("/dev/nvme0n1p4"), true), &pr);
        assert!(has(&e, "also used"));
        let e = errs(&m(true, false, Some("/dev/sdb1"), true), &pr);
        assert!(has(&e, "live medium"));
    }

    #[test]
    fn version1_plan_from_the_iso_test() {
        let j = r#"{"version": 1, "disk": "/dev/sda", "erase_disk": true, "filesystem": "ext4", "encryption": null,
            "swap": "none", "locale": "en_US.UTF-8", "keyboard": {"layout": "us,ua", "variant": ",winkeys"},
            "timezone": "Etc/UTC", "hostname": "testu-pc",
            "user": {"full_name": "Test User", "login": "testu", "password": "pw", "autologin": true}, "reboot": true}"#;
        let pr = live_probe();
        let p = InstallPlan::from_json_any(j, &pr).unwrap();
        assert_eq!(p.mode, TargetMode::EraseDisk { disk: "/dev/sda".into() });
        assert_eq!(p.root_fs, RootFs::Ext4);
        assert_eq!((p.region.kb_layout.as_str(), p.region.kb_extra.as_deref()), ("us", Some("ua(winkeys)")));
        assert_eq!(p.region.kb_switch, "ctrl_shift_release");
        assert_eq!((p.account.username.as_str(), p.account.hostname.as_str(), p.account.autologin), ("testu", "testu-pc", true));
        assert!(p.uefi && p.reboot);
        assert_eq!(p.squashfs_path, PathBuf::from("/cdrom/casper/filesystem.squashfs"));
        assert!(validate_plan(&p, &pr).is_ok(), "{:?}", validate_plan(&p, &pr));
        let mut bios = pr.clone();
        bios.uefi = false;
        assert!(!InstallPlan::from_json_any(j, &bios).unwrap().uefi, "UEFI or BIOS is what the computer has");
        // the native schema still goes through from_json_any
        let native = serde_json::to_string(&plan(TargetMode::EraseDisk { disk: "/dev/sda".into() })).unwrap();
        assert_eq!(InstallPlan::from_json_any(&native, &pr).unwrap(), plan(TargetMode::EraseDisk { disk: "/dev/sda".into() }));
        let v2 = j.replace("\"version\": 1", "\"version\": 2");
        assert!(InstallPlan::from_json_any(&v2, &pr).unwrap_err().contains("version 2"));
    }

    #[test]
    fn kb_switch_and_oobe_rules() {
        let pr = live_probe();
        let base = plan(TargetMode::EraseDisk { disk: "/dev/sda".into() });
        for ok in ["ctrl_shift_release", "alt_shift_release", "grp:win_space_toggle", "grp:caps_toggle", ""] {
            let mut p = base.clone();
            p.region.kb_switch = ok.into();
            assert!(validate_plan(&p, &pr).is_ok(), "{ok:?} refused");
        }
        for bad in ["grp:", "grp:x;y", "alt_shift_toggle", "GRP:caps"] {
            let mut p = base.clone();
            p.region.kb_switch = bad.into();
            assert!(has(&errs(&p, &pr), "Layout switch"), "{bad:?} accepted");
        }
        assert!(KB_SWITCHES.iter().all(|s| !s.0.contains("alt_shift_toggle")));
        let mut p = base.clone();
        p.oobe = OobeConfig { scale: Some(7.0), theme: "pink".into(), ui_style: "retro".into(), apply_live_display: true, monitors: vec![
            MonitorMode { output: "a b".into(), w: 0, h: 1, rate: 60.0, x: 0, y: 0, primary: true, mm_w: 0, mm_h: 0 },
        ] };
        let e = errs(&p, &pr);
        assert!(has(&e, "Display scale") && has(&e, "Theme") && has(&e, "Shell style") && has(&e, "Monitor"), "{e:?}");
        // old plans without kb_switch / oobe / reboot keep parsing
        let j = serde_json::to_value(&base).unwrap();
        let mut old = j.clone();
        old.as_object_mut().unwrap().remove("oobe");
        old.as_object_mut().unwrap().remove("reboot");
        old["region"].as_object_mut().unwrap().remove("kb_switch");
        let back = InstallPlan::from_json(&old.to_string()).unwrap();
        assert_eq!(back.region.kb_switch, "ctrl_shift_release");
        assert_eq!(back.oobe, OobeConfig::default());
        assert!(!back.reboot);
    }

    #[test]
    fn plan_json_roundtrip_and_defaults() {
        let j = r#"{
          "mode": {"type": "replace_partition", "root_part": "/dev/nvme0n1p4", "efi_part": "/dev/nvme0n1p1"},
          "account": {"full_name": "", "username": "anna", "password": "x", "hostname": "anna-pc", "autologin": true},
          "region": {"locale": "en_US.UTF-8", "timezone": "UTC", "kb_layout": "us"},
          "uefi": true,
          "squashfs_path": "/cdrom/casper/filesystem.squashfs"
        }"#;
        let p = InstallPlan::from_json(j).unwrap();
        assert_eq!(p.root_fs, RootFs::Btrfs);
        assert!(p.continue_on_shared_esp);
        assert_eq!(p.region.kb_extra, None);
        let back = InstallPlan::from_json(&serde_json::to_string(&p).unwrap()).unwrap();
        assert_eq!(back, p);
        assert!(!p.encrypt_luks2);
        assert!(p.luks_passphrase.is_empty());
        assert!(InstallPlan::from_json("{}").is_err());
        assert_eq!(boot_disk(&p).as_deref(), Some("/dev/nvme0n1"));
    }

    #[test]
    fn shrink_and_install_along_validation() {
        let mut pr = live_probe();
        pr.disks[2].partitions[2].used_bytes = Some(150 * GIB);
        // Valid NTFS shrink (500 GiB -> 300 GiB existing + 200 GiB NFUA)
        let ok = plan(TargetMode::ShrinkAndInstallAlong {
            source_part: "/dev/nvme0n1p3".into(),
            efi_part: Some("/dev/nvme0n1p1".into()),
            new_existing_bytes: 300 * GIB,
            nfua_alloc_bytes: 200 * GIB,
        });
        let steps = validate_plan(&ok, &pr).unwrap();
        assert!(steps.iter().any(|s| s.title == "Shrink partition" && s.detail.contains("/dev/nvme0n1p3")));
        assert!(steps.iter().any(|s| s.title == "Create partition" && s.detail.contains("200.0 GiB")));
        assert!(steps.iter().any(|s| s.title == "EFI partition" && s.detail.contains("not formatted")));
        assert_eq!(boot_disk(&ok).as_deref(), Some("/dev/nvme0n1"));

        // Rejects shrinking below used + 10% (150 + 15 = 165 GiB)
        let too_tight = plan(TargetMode::ShrinkAndInstallAlong {
            source_part: "/dev/nvme0n1p3".into(),
            efi_part: Some("/dev/nvme0n1p1".into()),
            new_existing_bytes: 160 * GIB,
            nfua_alloc_bytes: 340 * GIB,
        });
        assert!(has(&errs(&too_tight, &pr), "minimum safe size"));

        // Rejects < 20 GiB for NFUA OS
        let tiny_nfua = plan(TargetMode::ShrinkAndInstallAlong {
            source_part: "/dev/nvme0n1p3".into(),
            efi_part: Some("/dev/nvme0n1p1".into()),
            new_existing_bytes: 481 * GIB,
            nfua_alloc_bytes: 19 * GIB,
        });
        assert!(has(&errs(&tiny_nfua, &pr), "at least 20.0 GiB"));

        // Rejects missing ESP on UEFI
        let no_esp = plan(TargetMode::ShrinkAndInstallAlong {
            source_part: "/dev/nvme0n1p3".into(),
            efi_part: None,
            new_existing_bytes: 300 * GIB,
            nfua_alloc_bytes: 200 * GIB,
        });
        assert!(has(&errs(&no_esp, &pr), "EFI System Partition"));

        // Rejects unknown used_bytes
        pr.disks[2].partitions[2].used_bytes = None;
        assert!(has(&errs(&ok, &pr), "Used space"));
    }

    #[test]
    fn luks2_passphrase_strength_and_validation() {
        assert_eq!(passphrase_strength(""), PassphraseStrength::Weak);
        assert_eq!(passphrase_strength("Ab1!xyz"), PassphraseStrength::Weak);
        assert_eq!(passphrase_strength("aaaaaaaa"), PassphraseStrength::Weak);
        assert_eq!(passphrase_strength("abcd1234"), PassphraseStrength::Fair);
        assert_eq!(passphrase_strength("NfuaPass2026"), PassphraseStrength::Strong);
        assert_eq!(passphrase_strength("Nfua!Pass#2026$Xy"), PassphraseStrength::VeryStrong);
        assert_eq!(PassphraseStrength::VeryStrong.label(), "Very Strong");

        assert!(validate_luks_passphrase("short").is_err());
        assert!(validate_luks_passphrase("1234567").is_err());
        assert!(validate_luks_passphrase("valid\npass").is_err());
        assert!(validate_luks_passphrase("Пароль1234").unwrap_err().contains("ASCII"));
        assert!(validate_luks_passphrase("pass🔑1234").unwrap_err().contains("ASCII"));
        assert!(validate_luks_passphrase("pass\tword").unwrap_err().contains("ASCII"));
        assert!(validate_luks_passphrase("validpass").is_ok());
        assert!(validate_luks_passphrase("Nfua Pass!#2026").is_ok());

        let pr = live_probe();
        let mut p = plan(TargetMode::EraseDisk { disk: "/dev/sda".into() });
        p.encrypt_luks2 = true;
        p.luks_passphrase = "short".into();
        assert!(has(&errs(&p, &pr), "at least 8 characters"));

        p.luks_passphrase = "Пароль1234".into();
        assert!(has(&errs(&p, &pr), "ASCII"));

        p.luks_passphrase = "NfuaPass2026!".into();
        let steps = validate_plan(&p, &pr).unwrap();
        assert!(steps.iter().any(|s| s.title == "Partition" && s.detail.contains("1024 MiB ext4 /boot")));
        assert!(steps.iter().any(|s| s.title == "Encryption" && s.detail.contains("LUKS2") && s.detail.contains("1024 MiB ext4 /boot")));

        // BIOS + EraseDisk + LUKS2 also uses separate unencrypted 1024 MiB ext4 /boot
        let mut pr_bios = live_probe();
        pr_bios.uefi = false;
        let mut p_bios = p.clone();
        p_bios.uefi = false;
        let bios_steps = validate_plan(&p_bios, &pr_bios).unwrap();
        assert!(bios_steps.iter().any(|s| s.title == "Partition" && s.detail.contains("1024 MiB bootable ext4 /boot")));

        // Shrink, Replace, and Manual cannot encrypt (cannot safely create separate unencrypted /boot)
        let mut m = plan(TargetMode::Manual {
            root_part: "/dev/nvme0n1p4".into(),
            format_root: true,
            efi_part: Some("/dev/nvme0n1p1".into()),
            format_efi: false,
            home_part: None,
            format_home: false,
        });
        m.encrypt_luks2 = true;
        m.luks_passphrase = "NfuaPass2026!".into();
        assert!(has(&errs(&m, &pr), "Erase disk mode"));

        let mut rp = plan(TargetMode::ReplacePartition {
            root_part: "/dev/nvme0n1p4".into(),
            efi_part: Some("/dev/nvme0n1p1".into()),
        });
        rp.encrypt_luks2 = true;
        rp.luks_passphrase = "NfuaPass2026!".into();
        assert!(has(&errs(&rp, &pr), "Erase disk mode"));

        let mut pr_shrink = live_probe();
        pr_shrink.disks[2].partitions[2].used_bytes = Some(150 * GIB);
        let mut sh = plan(TargetMode::ShrinkAndInstallAlong {
            source_part: "/dev/nvme0n1p3".into(),
            efi_part: Some("/dev/nvme0n1p1".into()),
            new_existing_bytes: 300 * GIB,
            nfua_alloc_bytes: 200 * GIB,
        });
        sh.encrypt_luks2 = true;
        sh.luks_passphrase = "NfuaPass2026!".into();
        assert!(has(&errs(&sh, &pr_shrink), "Erase disk mode"));
    }

    #[test]
    fn mbr_4primary_and_logical_shrink_refused_in_validate_plan() {
        let mut pr = live_probe();
        pr.uefi = false;
        pr.disks[0] = DiskInfo {
            path: "/dev/sda".into(),
            pttype: "dos".into(),
            size_bytes: 500 * GIB,
            partitions: vec![
                PartInfo { path: "/dev/sda1".into(), size_bytes: 200 * GIB, fstype: "ntfs".into(), used_bytes: Some(50 * GIB), ..Default::default() },
                PartInfo { path: "/dev/sda2".into(), size_bytes: 50 * GIB, fstype: "ext4".into(), ..Default::default() },
                PartInfo { path: "/dev/sda3".into(), size_bytes: 50 * GIB, fstype: "ext4".into(), ..Default::default() },
                PartInfo { path: "/dev/sda4".into(), size_bytes: 50 * GIB, fstype: "ext4".into(), ..Default::default() },
            ],
            ..Default::default()
        };
        let mut p = plan(TargetMode::ShrinkAndInstallAlong {
            source_part: "/dev/sda1".into(),
            efi_part: None,
            new_existing_bytes: 120 * GIB,
            nfua_alloc_bytes: 80 * GIB,
        });
        p.uefi = false;
        assert!(has(&errs(&p, &pr), "4 primary"));

        // Logical partition shrink on MBR refused
        pr.disks[0].partitions = vec![
            PartInfo { path: "/dev/sda1".into(), size_bytes: 50 * GIB, fstype: "ntfs".into(), ..Default::default() },
            PartInfo { path: "/dev/sda2".into(), size_bytes: 200 * GIB, parttype: "0x0f".into(), ..Default::default() },
            PartInfo { path: "/dev/sda5".into(), size_bytes: 200 * GIB, fstype: "ext4".into(), used_bytes: Some(40 * GIB), ..Default::default() },
        ];
        p.mode = TargetMode::ShrinkAndInstallAlong {
            source_part: "/dev/sda5".into(),
            efi_part: None,
            new_existing_bytes: 120 * GIB,
            nfua_alloc_bytes: 80 * GIB,
        };
        assert!(has(&errs(&p, &pr), "logical partition"));
    }

    #[test]
    fn version1_plan_supports_valid_luks2_passphrase() {
        let j = r#"{"version": 1, "disk": "/dev/sda", "erase_disk": true, "filesystem": "btrfs", "encryption": {"passphrase": "Nfua#Ascii2026"},
            "swap": "none", "locale": "uk_UA.UTF-8", "keyboard": {"layout": "us,ua", "variant": ","},
            "timezone": "Europe/Kyiv", "hostname": "nfua-system",
            "user": {"full_name": "Anna", "login": "anna", "password": "pw", "autologin": false}, "reboot": false}"#;
        let pr = live_probe();
        let p = InstallPlan::from_json_any(j, &pr).unwrap();
        assert!(p.encrypt_luks2);
        assert_eq!(p.luks_passphrase, "Nfua#Ascii2026");
        assert!(validate_plan(&p, &pr).is_ok());

        let non_ascii = j.replace("Nfua#Ascii2026", "Пароль2026!");
        assert!(InstallPlan::from_json_any(&non_ascii, &pr).unwrap_err().contains("encryption"));
    }

    #[test]
    fn locale_code_validation_accepts_50_and_rejects_russian() {
        let pr = live_probe();
        for meta in nfua_common_rs::i18n::LOCALES {
            let mut p = plan(TargetMode::EraseDisk { disk: "/dev/sda".into() });
            p.locale_code = meta.code.into();
            p.region = crate::system::region_for_locale(meta.code).unwrap();
            assert!(validate_plan(&p, &pr).is_ok(), "50-lang plan refused for {}", meta.code);
        }
        for bad in ["ru", "ru-RU", "ru_RU.UTF-8", "ru_UA.UTF-8", "rus", "xx-NONE", ""] {
            let mut p = plan(TargetMode::EraseDisk { disk: "/dev/sda".into() });
            p.locale_code = bad.into();
            let e = errs(&p, &pr);
            assert!(has(&e, "Language code"), "{bad:?} should be refused: {e:?}");
        }
    }

    #[test]
    fn install_lang_extras_summary_step_and_json_default() {
        let pr = live_probe();
        let mut p = plan(TargetMode::EraseDisk { disk: "/dev/sda".into() });
        p.locale_code = "ja".into();
        p.region = crate::system::region_for_locale("ja").unwrap();
        p.install_lang_extras = true;
        let steps = validate_plan(&p, &pr).unwrap();
        let ex = steps
            .iter()
            .find(|s| s.title == "Language extras")
            .expect("Language extras summary step");
        assert!(ex.detail.contains("fcitx5-mozc"), "{}", ex.detail);
        assert!(ex.detail.contains("65-nfua-ime.conf"), "{}", ex.detail);
        assert!(!ex.destructive);
    }

    #[test]
    fn debug_redacts_passwords_and_passphrases() {
        let mut p = plan(TargetMode::EraseDisk { disk: "/dev/sda".into() });
        p.account.password = "SuperSecretAcct!".into();
        p.encrypt_luks2 = true;
        p.luks_passphrase = "TopSecretLuks2!".into();
        let dbg_plan = format!("{p:?}");
        assert!(!dbg_plan.contains("SuperSecretAcct!"), "{dbg_plan}");
        assert!(!dbg_plan.contains("TopSecretLuks2!"), "{dbg_plan}");
        assert!(dbg_plan.contains("[REDACTED]"), "{dbg_plan}");

        let v1_json = r#"{"version": 1, "disk": "/dev/sda", "erase_disk": true, "filesystem": "btrfs",
            "encryption": {"luks2": true, "passphrase": "V1SecretLuks!"},
            "swap": "none", "locale": "en_US.UTF-8", "keyboard": {"layout": "us", "variant": ""},
            "timezone": "Etc/UTC", "hostname": "testu-pc",
            "user": {"full_name": "Test", "login": "testu", "password": "V1UserSecret!", "autologin": false}}"#;
        let v1: PlanV1 = serde_json::from_str(v1_json).unwrap();
        let dbg_v1 = format!("{v1:?}");
        assert!(!dbg_v1.contains("V1SecretLuks!"), "{dbg_v1}");
        assert!(!dbg_v1.contains("V1UserSecret!"), "{dbg_v1}");
        assert!(dbg_v1.contains("[REDACTED]"), "{dbg_v1}");
    }

    #[test]
    fn refuses_unmounted_active_dm_crypt_or_lvm_holders() {
        let mut pr = live_probe();
        pr.disks[0].partitions[0].active_holders = vec!["/dev/mapper/vg0-root".into()];
        let e = errs(&plan(TargetMode::EraseDisk { disk: "/dev/sda".into() }), &pr);
        assert!(has(&e, "active device mapping(s) (/dev/mapper/vg0-root)"), "{e:?}");

        let mut pr2 = live_probe();
        pr2.disks[2].partitions[3].active_holders = vec!["/dev/mapper/cryptroot".into()];
        let e2 = errs(
            &plan(TargetMode::ReplacePartition {
                root_part: "/dev/nvme0n1p4".into(),
                efi_part: Some("/dev/nvme0n1p1".into()),
            }),
            &pr2,
        );
        assert!(has(&e2, "active device mapping(s) (/dev/mapper/cryptroot)"), "{e2:?}");
    }

    #[test]
    fn bios_erase_over_2tib_reports_gpt_with_bios_boot() {
        let mut pr = live_probe();
        pr.uefi = false;
        pr.disks[0].size_bytes = 4 * 1024 * GIB;
        let mut p = plan(TargetMode::EraseDisk { disk: "/dev/sda".into() });
        p.uefi = false;
        let s = validate_plan(&p, &pr).unwrap();
        assert!(s.iter().any(|x| x.title == "Partition" && x.detail.contains("New GPT (> 2 TiB disk): 1 MiB BIOS boot")));
    }

    #[test]
    fn erase_disk_refuses_whole_disk_mount_and_holders() {
        let mut pr = live_probe();
        pr.disks[0].mountpoint = Some("/mnt/rawdata".into());
        let e = errs(&plan(TargetMode::EraseDisk { disk: "/dev/sda".into() }), &pr);
        assert!(has(&e, "/dev/sda is in use (mounted at /mnt/rawdata)"), "{e:?}");

        let mut pr2 = live_probe();
        pr2.disks[0].active_holders = vec!["/dev/mapper/cryptraw".into()];
        let e2 = errs(&plan(TargetMode::EraseDisk { disk: "/dev/sda".into() }), &pr2);
        assert!(has(&e2, "/dev/sda is in use by active device mapping(s) (/dev/mapper/cryptraw)"), "{e2:?}");
    }

    #[test]
    fn rejects_system_group_usernames_before_formatting() {
        let pr = live_probe();
        let base = plan(TargetMode::EraseDisk { disk: "/dev/sda".into() });
        for grp in [
            "autologin", "cdrom", "sudo", "adm", "audio", "video", "wheel",
            "plugdev", "netdev", "lpadmin", "docker", "users", "sambashare",
        ] {
            let mut p = base.clone();
            p.account.username = grp.into();
            assert!(has(&errs(&p, &pr), "reserved"), "group name {grp:?} should be rejected");
        }
    }

    #[test]
    fn missing_locale_code_derives_from_region_locale() {
        let j = r#"{
          "mode": {"type": "erase_disk", "disk": "/dev/sda"},
          "account": {"full_name": "Olena", "username": "olena", "password": "pw", "hostname": "olena-pc", "autologin": false},
          "region": {"locale": "uk_UA.UTF-8", "timezone": "Europe/Kyiv", "kb_layout": "us", "kb_extra": "ua"},
          "uefi": true,
          "squashfs_path": "/cdrom/casper/filesystem.squashfs"
        }"#;
        let p = InstallPlan::from_json(j).unwrap();
        assert_eq!(p.locale_code, "uk");
        assert_eq!(crate::postinstall::target_posix_locale(&p), "uk_UA.UTF-8");

        let j_de = j.replace("uk_UA.UTF-8", "de_DE.UTF-8");
        let p_de = InstallPlan::from_json(&j_de).unwrap();
        assert_eq!(p_de.locale_code, "de");
        assert_eq!(crate::postinstall::target_posix_locale(&p_de), "de_DE.UTF-8");
    }

    #[test]
    fn boot_mode_rule() {
        let mut pr = live_probe();
        for d in pr.disks.iter_mut() {
            for part in d.partitions.iter_mut() {
                part.os_hint = None;
            }
        }
        let erase = plan(TargetMode::EraseDisk { disk: "/dev/sda".into() });
        assert_eq!(boot_mode(&erase, &pr), BootMode::SdBoot, "own fresh 512 MiB ESP");
        let mut bios = erase.clone();
        bios.uefi = false;
        assert_eq!(boot_mode(&bios, &pr), BootMode::Bios);
        let shrink = plan(TargetMode::ShrinkAndInstallAlong {
            source_part: "/dev/nvme0n1p3".into(),
            efi_part: Some("/dev/nvme0n1p1".into()),
            new_existing_bytes: 300 * GIB,
            nfua_alloc_bytes: 200 * GIB,
        });
        assert_eq!(boot_mode(&shrink, &pr), BootMode::GrubLean, "dual boot");
        let replace = plan(TargetMode::ReplacePartition { root_part: "/dev/sda2".into(), efi_part: Some("/dev/sda1".into()) });
        assert_eq!(boot_mode(&replace, &pr), BootMode::GrubLean, "kept (shared) ESP");
        // another system on a partition the plan keeps
        let full = live_probe();
        if other_os_present(&erase, &full) {
            assert_eq!(boot_mode(&erase, &full), BootMode::GrubLean);
        }
    }

    /// The summary names the boot loader the installer really puts on the disk: on the live ISO
    /// (`install-step` does the boot steps) that is GRUB through shim, never systemd-boot.
    #[test]
    fn boot_loader_line_matches_what_gets_installed() {
        let mut pr = live_probe();
        for d in pr.disks.iter_mut() {
            for part in d.partitions.iter_mut() {
                part.os_hint = None;
            }
        }
        let erase = plan(TargetMode::EraseDisk { disk: "/dev/sda".into() });
        assert_eq!(boot_mode(&erase, &pr), BootMode::SdBoot);
        let fast = boot_loader_line(&erase, &pr, BootSetup::Fast);
        assert!(fast.starts_with("systemd-boot + unified kernel image"), "{fast}");
        let live = boot_loader_line(&erase, &pr, BootSetup::Grub);
        assert!(live.starts_with("GRUB (UEFI, Secure Boot through the signed shim)"), "{live}");
        assert!(!live.contains("systemd-boot") && !live.contains("unified kernel image"), "{live}");
        assert!(live.contains("firmware entry \"NFUA OS\""));
        let mut bios = erase.clone();
        bios.uefi = false;
        for setup in [BootSetup::Fast, BootSetup::Grub] {
            assert_eq!(boot_loader_line(&bios, &pr, setup), "GRUB (BIOS) on /dev/sda");
        }
        let shrink = plan(TargetMode::ShrinkAndInstallAlong {
            source_part: "/dev/nvme0n1p3".into(),
            efi_part: Some("/dev/nvme0n1p1".into()),
            new_existing_bytes: 300 * GIB,
            nfua_alloc_bytes: 200 * GIB,
        });
        assert!(boot_loader_line(&shrink, &pr, BootSetup::Grub).contains("with the other systems in its menu"));
        // The summary itself uses the installer's own choice for this computer.
        let line = validate_plan(&erase, &pr).unwrap().into_iter().find(|s| s.title == "Boot loader").unwrap();
        assert_eq!(line.detail, boot_loader_line(&erase, &pr, BootSetup::detect()));
    }
}
