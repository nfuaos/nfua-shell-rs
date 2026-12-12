//! Opt-in HDR: the setting and the launch path it opens. Dormant unless turned on.
//!
//! X11 cannot carry HDR: there is no protocol for it, and the NVIDIA X driver exposes no
//! `Colorspace` / `HDR_OUTPUT_METADATA` / `max bpc` output property. So HDR never touches the
//! desktop: no compositor, no change to how the X desktop scans out. It lives in a separate game
//! session that owns the display through DRM/KMS: gamescope with its DRM backend and HDR output.
//! There, games get HDR10 (BT.2020 primaries, PQ, 10 bit) and their own static metadata is passed on
//! through the gamescope WSI layer.
//!
//! Nothing here starts a process, opens a device or writes outside `~/.config/nfua/settings/hdr.json`.
//! While the setting is off, nothing reads it either, except Settings when its page is shown.

use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::edid::{DrmConnector, HdrCaps};
use crate::paths::{self, XdgKind};

/// Set to `1` in the environment of the HDR game session (by its launcher).
pub const SESSION_ENV: &str = "NFUA_HDR_SESSION";
/// Turns the gamescope WSI layer on: without it Vulkan games cannot hand HDR frames to gamescope
/// (`gamescope --help`: "needs Gamescope WSI layer enabled for support from clients").
pub const WSI_ENV: (&str, &str) = ("ENABLE_GAMESCOPE_WSI", "1");
/// Lets DXVK / VKD3D-Proton (Direct3D games through Proton) offer HDR swapchains.
pub const DXVK_ENV: (&str, &str) = ("DXVK_HDR", "1");
/// Brightness of SDR content inside the HDR session when nothing else is set (gamescope's own).
pub const DEFAULT_SDR_NITS: u32 = 400;

/// `~/.config/nfua/settings/hdr.json`.
pub fn config_file() -> PathBuf {
    paths::xdg_base(XdgKind::Config).join(paths::ROOT).join("settings").join("hdr.json")
}

/// The HDR setting.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HdrConfig {
    /// "Use HDR". Off by default.
    pub enabled: bool,
    /// DRM connector the session drives (`HDMI-A-1`); `None` = the first HDR-capable one.
    pub output: Option<String>,
    /// Luminance of SDR content in the session, in nits; `None` = gamescope's default.
    pub sdr_nits: Option<u32>,
}

impl HdrConfig {
    pub fn from_map(m: &Map<String, Value>) -> Self {
        Self {
            enabled: m.get("enabled").and_then(Value::as_bool).unwrap_or(false),
            output: m
                .get("output")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| valid_connector(s))
                .map(String::from),
            sdr_nits: m.get("sdr_nits").and_then(Value::as_u64).filter(|n| (80..=1000).contains(n)).map(|n| n as u32),
        }
    }

    pub fn load_from(path: &Path) -> Self {
        Self::from_map(&crate::config::read(path))
    }

    pub fn load() -> Self {
        Self::load_from(&config_file())
    }

    /// Changes for `config::merge_write`.
    pub fn to_changes(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("enabled".into(), json!(self.enabled));
        m.insert("output".into(), self.output.as_ref().map_or(Value::Null, |o| json!(o)));
        if let Some(n) = self.sdr_nits {
            m.insert("sdr_nits".into(), json!(n));
        }
        m
    }

    /// Write the setting atomically.
    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        crate::config::merge_write(path, &self.to_changes(), &[], true).map(|_| ())
    }
}

/// A DRM connector name as gamescope's `--prefer-output` takes it: letters, digits and dashes.
pub fn valid_connector(s: &str) -> bool {
    !s.is_empty() && s.len() <= 32 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Whether this process runs inside the HDR game session.
pub fn in_session() -> bool {
    std::env::var(SESSION_ENV).is_ok_and(|v| v == "1")
}

/// Extra environment for a game: the WSI layer and DXVK HDR, only when HDR is on *and* the game runs
/// in the HDR session. On the X11 desktop it is always empty: nothing there can show HDR.
pub fn game_env(cfg: &HdrConfig, in_session: bool) -> Vec<(&'static str, &'static str)> {
    if cfg.enabled && in_session {
        vec![WSI_ENV, DXVK_ENV]
    } else {
        Vec::new()
    }
}

/// The connector the session should drive: the configured one while it is connected *and* takes
/// HDR10, else the first connected one that takes HDR10.
///
/// The setting may name the connector alone (`HDMI-A-1`) or with its card (`card1-HDMI-A-1`, what
/// Settings stores): the bare name only counts when exactly one card has it, so with two GPUs that
/// both have a `DP-1` the wrong one is never picked.
pub fn pick_output<'a>(cfg: &HdrConfig, connectors: &'a [DrmConnector]) -> Option<&'a DrmConnector> {
    let hdr10 = |c: &&DrmConnector| c.hdr().is_some_and(|h| h.hdr10());
    if let Some(o) = cfg.output.as_deref() {
        let exact = connectors.iter().find(|c| c.sysfs_name == o);
        let by_name = || {
            let mut same = connectors.iter().filter(|c| c.connector == o);
            match (same.next(), same.next()) {
                (Some(c), None) => Some(c),
                _ => None,
            }
        };
        if let Some(c) = exact.or_else(by_name).filter(hdr10) {
            return Some(c);
        }
    }
    connectors.iter().find(hdr10)
}

/// The mode the session drives the display at: gamescope's output size and rate (`-W`, `-H`,
/// `-r`). Games render at the same size unless they ask for another (gamescope's `-w`/`-h`, which
/// default to the output size, are left alone).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionMode {
    pub w: u32,
    pub h: u32,
    pub hz: u32,
}

/// Command line of the HDR game session: gamescope as the DRM/KMS master with HDR output, running
/// `inner` (for example Steam in Big Picture, or one game). `None` when `inner` is empty.
///
/// gamescope's DRM backend has to be the DRM master of the display: its launcher runs it on a free
/// VT (never inside the X session, whose server holds the device). Callers only get this from
/// [`session_ready`]-gated paths; while HDR is off nothing builds it.
pub fn session_argv(cfg: &HdrConfig, output: Option<&str>, mode: Option<SessionMode>, inner: &[String]) -> Option<Vec<String>> {
    if inner.is_empty() {
        return None;
    }
    let mut a: Vec<String> = ["gamescope", "--backend", "drm", "--hdr-enabled", "-f"].map(String::from).to_vec();
    if let Some(o) = output.filter(|o| valid_connector(o)) {
        a.extend(["-O".into(), o.into()]);
    }
    if let Some(m) = mode.filter(|m| m.w > 0 && m.h > 0) {
        a.extend(["-W".into(), m.w.to_string(), "-H".into(), m.h.to_string()]);
        if m.hz > 0 {
            a.extend(["-r".into(), m.hz.to_string()]);
        }
    }
    if let Some(n) = cfg.sdr_nits {
        a.extend(["--hdr-sdr-content-nits".into(), n.to_string()]);
    }
    a.push("--".into());
    a.extend(inner.iter().cloned());
    Some(a)
}

/// Why the session cannot start, or `None` when it can: HDR is turned on, a connected display
/// takes HDR10, and gamescope and its WSI layer are installed. Checked in that order, so the
/// reason is always the first thing to fix.
pub fn session_blocker(cfg: &HdrConfig, has_output: bool, gamescope: bool, wsi_layer: bool) -> Option<&'static str> {
    if !cfg.enabled {
        Some("HDR is off. Turn on Use HDR in Settings, Display.")
    } else if !has_output {
        Some("No connected display takes HDR10.")
    } else if !gamescope {
        Some("Needs gamescope (App Installer).")
    } else if !wsi_layer {
        Some("Needs the gamescope WSI layer (part of the gamescope package).")
    } else {
        None
    }
}

/// [`session_blocker`] is `None`.
pub fn session_ready(cfg: &HdrConfig, has_output: bool, gamescope: bool, wsi_layer: bool) -> bool {
    session_blocker(cfg, has_output, gamescope, wsi_layer).is_none()
}

/// Environment the session launcher sets for everything inside it.
pub fn session_env() -> [(&'static str, &'static str); 3] {
    [(SESSION_ENV, "1"), WSI_ENV, DXVK_ENV]
}

/// Honest one-line capability: `Supported (HDR10 / PQ · 12-bit · 427 nits)`, or why not.
pub fn capability_line(caps: Option<&HdrCaps>) -> String {
    match caps {
        None => "No display information (EDID) found".into(),
        Some(c) if c.hdr10() => format!("Supported ({})", c.summary().unwrap_or_default()),
        Some(c) if c.any_hdr() => format!("HLG only ({}): no HDR10 for games", c.summary().unwrap_or_default()),
        Some(_) => "Not supported by this display".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::edid::tests::{base_block, cta};

    fn conn(name: &str, hdr: bool) -> DrmConnector {
        let mut e = base_block("AOC", 1, 1, "M", 0x80, 1);
        let blk: &[u8] = if hdr { &[0xE3, 0x06, 0x05, 0x01] } else { &[0xE2, 0x05, 0x00] };
        e.extend(cta(&[blk]));
        DrmConnector { sysfs_name: format!("card1-{name}"), connector: name.into(), connected: true, edid: e }
    }

    #[test]
    fn off_by_default_and_dormant_on_the_desktop() {
        let cfg = HdrConfig::from_map(&Map::new());
        assert!(!cfg.enabled);
        assert!(game_env(&cfg, true).is_empty(), "off: nothing even in the session");
        let on = HdrConfig { enabled: true, ..cfg };
        assert!(game_env(&on, false).is_empty(), "the X11 desktop never gets HDR variables");
        assert_eq!(game_env(&on, true), [("ENABLE_GAMESCOPE_WSI", "1"), ("DXVK_HDR", "1")]);
    }

    #[test]
    fn config_round_trips_and_rejects_junk() {
        let m = json!({"enabled": true, "output": "HDMI-A-1", "sdr_nits": 250}).as_object().cloned().unwrap();
        let c = HdrConfig::from_map(&m);
        assert_eq!(c, HdrConfig { enabled: true, output: Some("HDMI-A-1".into()), sdr_nits: Some(250) });
        assert_eq!(HdrConfig::from_map(&c.to_changes()), c);
        let bad = json!({"enabled": "yes", "output": "HDMI-A-1; rm -rf ~", "sdr_nits": 5000}).as_object().cloned().unwrap();
        assert_eq!(HdrConfig::from_map(&bad), HdrConfig::default());

        let dir = std::env::temp_dir().join(format!("nfua-hdr-cfg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("hdr.json");
        c.save_to(&path).unwrap();
        assert_eq!(HdrConfig::load_from(&path), c);
        let off = HdrConfig { enabled: false, output: None, sdr_nits: None };
        off.save_to(&path).unwrap();
        assert_eq!(HdrConfig::load_from(&path).output, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_command_is_gamescope_on_drm_with_hdr() {
        let cfg = HdrConfig { enabled: true, output: None, sdr_nits: Some(203) };
        let inner = ["steam".to_string(), "-gamepadui".to_string()];
        let mode = SessionMode { w: 3840, h: 2160, hz: 144 };
        let a = session_argv(&cfg, Some("HDMI-A-1"), Some(mode), &inner).unwrap().join(" ");
        assert_eq!(
            a,
            "gamescope --backend drm --hdr-enabled -f -O HDMI-A-1 -W 3840 -H 2160 -r 144 \
             --hdr-sdr-content-nits 203 -- steam -gamepadui"
        );
        assert!(session_argv(&cfg, Some("x;y"), None, &inner).unwrap().iter().all(|s| s != "-O"));
        assert!(session_argv(&cfg, None, None, &[]).is_none());
        assert_eq!(session_env()[0], ("NFUA_HDR_SESSION", "1"));
    }

    #[test]
    fn output_pick_prefers_the_setting_then_the_first_hdr10_display() {
        let list = [conn("DP-1", false), conn("HDMI-A-1", true), conn("DP-2", true)];
        let pick = |cfg: &HdrConfig, l: &[DrmConnector]| pick_output(cfg, l).map(|c| c.sysfs_name.clone());
        let auto = HdrConfig { enabled: true, ..Default::default() };
        assert_eq!(pick(&auto, &list).as_deref(), Some("card1-HDMI-A-1"));
        let chosen = HdrConfig { output: Some("DP-2".into()), ..auto.clone() };
        assert_eq!(pick(&chosen, &list).as_deref(), Some("card1-DP-2"));
        let exact = HdrConfig { output: Some("card1-DP-2".into()), ..auto.clone() };
        assert_eq!(pick(&exact, &list).as_deref(), Some("card1-DP-2"));
        let gone = HdrConfig { output: Some("DP-9".into()), ..auto.clone() };
        assert_eq!(pick(&gone, &list).as_deref(), Some("card1-HDMI-A-1"));
        assert_eq!(pick(&auto, &list[..1]), None);
        // A configured display that cannot take HDR10 is never the session's, connected or not.
        let sdr = HdrConfig { output: Some("DP-1".into()), ..auto.clone() };
        assert_eq!(pick(&sdr, &list).as_deref(), Some("card1-HDMI-A-1"));
        assert_eq!(pick(&sdr, &list[..1]), None);
    }

    #[test]
    fn two_cards_with_the_same_connector_name_are_never_confused() {
        let mut a = conn("DP-1", false);
        a.sysfs_name = "card0-DP-1".into();
        let b = conn("DP-1", true); // card1-DP-1
        let list = [a, b];
        let auto = HdrConfig { enabled: true, ..Default::default() };
        assert_eq!(pick_output(&auto, &list).map(|c| c.sysfs_name.as_str()), Some("card1-DP-1"));
        // The bare name is ambiguous: the HDR10 one is found by the automatic pick, never by name.
        let bare = HdrConfig { output: Some("DP-1".into()), ..auto.clone() };
        assert_eq!(pick_output(&bare, &list).map(|c| c.sysfs_name.as_str()), Some("card1-DP-1"));
        let sdr_card = HdrConfig { output: Some("card0-DP-1".into()), ..auto };
        assert_eq!(pick_output(&sdr_card, &list).map(|c| c.sysfs_name.as_str()), Some("card1-DP-1"));
    }

    #[test]
    fn the_session_is_blocked_until_everything_is_there() {
        let on = HdrConfig { enabled: true, ..Default::default() };
        assert_eq!(session_blocker(&HdrConfig::default(), true, true, true), Some("HDR is off. Turn on Use HDR in Settings, Display."));
        assert_eq!(session_blocker(&on, false, true, true), Some("No connected display takes HDR10."));
        assert_eq!(session_blocker(&on, true, false, true), Some("Needs gamescope (App Installer)."));
        assert!(session_blocker(&on, true, true, false).unwrap().contains("WSI layer"));
        assert!(session_ready(&on, true, true, true));
    }

    #[test]
    fn capability_lines_are_honest() {
        assert_eq!(capability_line(None), "No display information (EDID) found");
        let sdr = conn("DP-1", false).hdr().unwrap();
        assert_eq!(capability_line(Some(&sdr)), "Not supported by this display");
        let hdr = conn("HDMI-A-1", true).hdr().unwrap();
        assert_eq!(capability_line(Some(&hdr)), "Supported (HDR10 / PQ)");
        let hlg = HdrCaps { eotf_hlg: true, ..Default::default() };
        assert_eq!(capability_line(Some(&hlg)), "HLG only (HLG): no HDR10 for games");
    }

    /// The HDR code path never starts anything, never opens a device and never touches X: it only
    /// builds text and reads its own small file.
    #[test]
    fn nothing_here_runs_or_opens_devices() {
        let src = include_str!("hdr.rs");
        let code = src.split("#[cfg(test)]").next().unwrap();
        for banned in ["Command::new", "std::process", "/dev/", "x11rb", "OpenOptions", "libc::"] {
            assert!(!code.contains(banned), "{banned}");
        }
    }
}
