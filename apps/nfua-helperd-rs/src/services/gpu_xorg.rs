//! Display initializer of `io.github.nfuaos.Gpu1`: one Xorg snippet that makes the X server start in
//! the saved display mode, so signing in needs no second mode switch (no HDMI re-sync).
//!
//! `ApplyDisplayXorg(spec_json)` writes `/etc/X11/xorg.conf.d/25-nfua-display.conf` from a strictly
//! checked list of monitors; `ClearDisplayXorg()` removes it. Only a file with this helper's header is
//! ever replaced or removed. NVIDIA gets an `OutputClass` with `MetaModes` (and keeps G-SYNC
//! Compatible off when another snippet blocks it); AMD, Intel and modesetting get one `Monitor` section
//! per output (`PreferredMode`, `Position`, `Primary`, `Rotate`): those drivers pick the rate of the
//! named mode themselves, the session sets the exact rate if it differs.

use super::*;
use serde::Deserialize;

pub(super) const XORG_FILE: &str = "/etc/X11/xorg.conf.d/25-nfua-display.conf";
const XORG_DIR: &str = "/etc/X11/xorg.conf.d";
pub(super) const XORG_HEADER: &str =
    "# Managed by NFUA OS Display Initializer — undo: sudo rm /etc/X11/xorg.conf.d/25-nfua-display.conf";
const NVIDIA_MODULE: &str = "/sys/module/nvidia_drm";
const MAX_MONITORS: usize = 16;
const MAX_SPEC_BYTES: usize = 16 * 1024;
const ROTATIONS: &[&str] = &["normal", "left", "right", "inverted"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Driver {
    Nvidia,
    Amd,
    Intel,
    Modesetting,
}

impl Driver {
    fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "nvidia" => Self::Nvidia,
            "amd" => Self::Amd,
            "intel" => Self::Intel,
            "modesetting" => Self::Modesetting,
            other => {
                return Err(HelperError::invalid(format!(
                    "unknown driver {:?}: one of nvidia, amd, intel, modesetting", super::super::brief(other)
                )))
            }
        })
    }

    fn name(self) -> &'static str {
        match self {
            Self::Nvidia => "nvidia",
            Self::Amd => "amd",
            Self::Intel => "intel",
            Self::Modesetting => "modesetting",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawMonitor {
    output: String,
    width: u32,
    height: u32,
    rate: f64,
    x: i64,
    y: i64,
    #[serde(default)]
    primary: bool,
    #[serde(default)]
    rotation: Option<String>,
    #[serde(default)]
    driver: Option<String>,
    #[serde(default)]
    allow_gsync_compatible: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSpec {
    monitors: Vec<RawMonitor>,
    #[serde(default)]
    driver: Option<String>,
    #[serde(default)]
    allow_gsync_compatible: Option<bool>,
}

/// A plain list, or an object with the list and the settings shared by all monitors.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawInput {
    List(Vec<RawMonitor>),
    Spec(RawSpec),
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct XMonitor {
    pub output: String,
    pub width: u32,
    pub height: u32,
    pub rate: f64,
    pub x: i32,
    pub y: i32,
    pub primary: bool,
    pub rotation: &'static str,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct XSpec {
    pub monitors: Vec<XMonitor>,
    pub driver: Option<Driver>,
    pub allow_gsync_compatible: Option<bool>,
}

/// Corrupt-input ceiling for a refresh rate, never a product cap. Same value as the desktop's
/// `display_hz::MAX_SANE_HZ`; the root helper keeps its own copy so it does not link the X11
/// client library.
const MAX_SANE_HZ: f64 = 100_000.0;

/// `1..=32` characters of `[A-Za-z0-9_.-]`: nothing that could end a quoted Xorg value or a token.
pub(super) fn valid_output(s: &str) -> bool {
    (1..=32).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// One value shared by every monitor (and the top level); disagreement is refused.
fn agree<T: PartialEq + Copy>(what: &str, top: Option<T>, each: impl Iterator<Item = Option<T>>) -> Result<Option<T>> {
    let mut seen = top;
    for v in each.flatten() {
        match seen {
            Some(s) if s != v => return Err(HelperError::invalid(format!("the monitors disagree on {what}"))),
            _ => seen = Some(v),
        }
    }
    Ok(seen)
}

pub(super) fn parse_spec(text: &str) -> Result<XSpec> {
    if text.len() > MAX_SPEC_BYTES {
        return Err(HelperError::invalid("the display list is too long"));
    }
    let raw: RawInput =
        serde_json::from_str(text).map_err(|e| HelperError::invalid(format!("the display list cannot be read: {e}")))?;
    let (list, top_driver, top_gsync) = match raw {
        RawInput::List(l) => (l, None, None),
        RawInput::Spec(s) => (s.monitors, s.driver, s.allow_gsync_compatible),
    };
    if list.is_empty() {
        return Err(HelperError::invalid("the display list is empty"));
    }
    if list.len() > MAX_MONITORS {
        return Err(HelperError::invalid(format!("more than {MAX_MONITORS} monitors")));
    }
    let top_driver = top_driver.as_deref().map(Driver::parse).transpose()?;
    let drivers: Vec<Option<Driver>> =
        list.iter().map(|m| m.driver.as_deref().map(Driver::parse).transpose()).collect::<Result<_>>()?;
    let driver = agree("the driver", top_driver, drivers.into_iter())?;
    let gsync = agree("G-SYNC Compatible", top_gsync, list.iter().map(|m| m.allow_gsync_compatible))?;
    let mut monitors: Vec<XMonitor> = Vec::with_capacity(list.len());
    for m in list {
        if !valid_output(&m.output) {
            return Err(HelperError::invalid(format!(
                "output name {:?}: 1 to 32 letters, digits, '_', '.' or '-'", super::super::brief(&m.output)
            )));
        }
        let o = &m.output;
        if !(640..=15360).contains(&m.width) || !(480..=8640).contains(&m.height) {
            return Err(HelperError::invalid(format!("{o}: {}x{} is outside 640x480 to 15360x8640", m.width, m.height)));
        }
        if !m.rate.is_finite() || !(24.0..=MAX_SANE_HZ).contains(&m.rate) {
            return Err(HelperError::invalid(format!("{o}: the refresh rate must be 24 to 100000 Hz")));
        }
        if !(-32768..=32768).contains(&m.x) || !(-32768..=32768).contains(&m.y) {
            return Err(HelperError::invalid(format!("{o}: the position is outside -32768 to 32768")));
        }
        let rotation = match m.rotation.as_deref() {
            None => "normal",
            Some(r) => ROTATIONS
                .iter()
                .copied()
                .find(|k| *k == r)
                .ok_or_else(|| HelperError::invalid(format!("{o}: unknown rotation")))?,
        };
        if monitors.iter().any(|n| n.output == m.output) {
            return Err(HelperError::invalid(format!("{o} is listed twice")));
        }
        monitors.push(XMonitor {
            output: m.output,
            width: m.width,
            height: m.height,
            // Two decimals are all a mode name or a rate ever needs.
            rate: (m.rate * 100.0).round() / 100.0,
            x: m.x as i32,
            y: m.y as i32,
            primary: m.primary,
            rotation,
        });
    }
    if monitors.iter().filter(|m| m.primary).count() > 1 {
        return Err(HelperError::invalid("more than one primary monitor"));
    }
    Ok(XSpec { monitors, driver, allow_gsync_compatible: gsync })
}

/// `AllowGSYNCCompatible=Off` in a `*no-gsync*` snippet, with or without spaces, any case.
pub(super) fn blocks_gsync(text: &str) -> bool {
    text.lines().filter(|l| !l.trim_start().starts_with('#')).any(|l| {
        let flat: String = l.chars().filter(|c| !c.is_whitespace()).collect::<String>().to_ascii_lowercase();
        flat.contains("allowgsynccompatible=off")
    })
}

fn signed(v: i32) -> String {
    if v < 0 { v.to_string() } else { format!("+{v}") }
}

/// The whole snippet. `gsync_off` adds `AllowGSYNCCompatible=Off` to every NVIDIA output.
pub(super) fn render(spec: &XSpec, driver: Driver, gsync_off: bool) -> String {
    let mut t = format!(
        "{XORG_HEADER}\n# Xorg and the sign-in screen start in the saved display mode, so signing in needs no\n\
         # second mode switch. Written by nfua-helperd (io.github.nfuaos.Gpu1.ApplyDisplayXorg) for the {} driver.\n\n",
        driver.name()
    );
    if driver == Driver::Nvidia {
        let tokens: Vec<String> = spec
            .monitors
            .iter()
            .map(|m| {
                let mut opts: Vec<String> = Vec::new();
                if m.rotation != "normal" {
                    opts.push(format!("Rotation={}", m.rotation));
                }
                if gsync_off {
                    opts.push("AllowGSYNCCompatible=Off".into());
                }
                let braces = if opts.is_empty() { String::new() } else { format!(" {{{}}}", opts.join(", ")) };
                format!(
                    "{}: {}x{}_{} {}{}{braces}",
                    m.output, m.width, m.height, m.rate.round() as u32, signed(m.x), signed(m.y)
                )
            })
            .collect();
        t.push_str("Section \"OutputClass\"\n    Identifier \"nfua-display-init\"\n    MatchDriver \"nvidia-drm\"\n");
        t.push_str(&format!("    Option \"MetaModes\" \"{}; nvidia-auto-select\"\n", tokens.join(", ")));
        if spec.monitors.len() > 1 {
            // The first output of this list is the primary one.
            let mut order: Vec<&str> = spec.monitors.iter().filter(|m| m.primary).map(|m| m.output.as_str()).collect();
            order.extend(spec.monitors.iter().filter(|m| !m.primary).map(|m| m.output.as_str()));
            t.push_str(&format!("    Option \"nvidiaXineramaInfoOrder\" \"{}\"\n", order.join(", ")));
        }
        t.push_str("EndSection\n");
    } else {
        for (i, m) in spec.monitors.iter().enumerate() {
            if i > 0 {
                t.push('\n');
            }
            t.push_str(&format!(
                "# {}: {}x{} at {} Hz (the driver picks the rate of this mode; the session sets the exact one)\n",
                m.output, m.width, m.height, m.rate
            ));
            t.push_str(&format!("Section \"Monitor\"\n    Identifier \"{}\"\n", m.output));
            t.push_str(&format!("    Option \"PreferredMode\" \"{}x{}\"\n", m.width, m.height));
            t.push_str(&format!("    Option \"Position\" \"{} {}\"\n", m.x, m.y));
            if m.primary {
                t.push_str("    Option \"Primary\" \"true\"\n");
            }
            if m.rotation != "normal" {
                t.push_str(&format!("    Option \"Rotate\" \"{}\"\n", m.rotation));
            }
            t.push_str("EndSection\n");
        }
    }
    t
}

fn ours(text: &str) -> bool {
    text.lines().next() == Some(XORG_HEADER)
}

impl Gpu {
    fn xorg_driver(&self, spec: &XSpec) -> Driver {
        spec.driver.unwrap_or_else(|| {
            if self.cfg.path(NVIDIA_MODULE).exists() { Driver::Nvidia } else { Driver::Modesetting }
        })
    }

    /// Another snippet in `xorg.conf.d` named `*no-gsync*` that turns G-SYNC Compatible off.
    fn xorg_gsync_blocked(&self) -> bool {
        let Ok(dir) = std::fs::read_dir(self.cfg.path(XORG_DIR)) else { return false };
        dir.flatten().any(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            name.contains("no-gsync")
                && name.ends_with(".conf")
                && e.file_type().is_ok_and(|t| t.is_file())
                && std::fs::read_to_string(e.path()).is_ok_and(|t| blocks_gsync(&t))
        })
    }

    /// The current file: `Ok(None)` absent, `Err` when it is not this helper's (left alone).
    fn xorg_current(&self) -> Result<Option<String>> {
        let file = self.cfg.path(XORG_FILE);
        match std::fs::symlink_metadata(&file) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(HelperError::failed(format!("{XORG_FILE}: {e}"))),
            Ok(m) if !m.file_type().is_file() => {
                return Err(HelperError::failed(format!("{XORG_FILE} is not a regular file: left alone")))
            }
            Ok(_) => {}
        }
        let text = read_optional(&file).map_err(|e| HelperError::failed(format!("{XORG_FILE}: {e}")))?;
        match text {
            Some(t) if !ours(&t) => {
                Err(HelperError::failed(format!("{XORG_FILE} was not written by this helper: left alone")))
            }
            other => Ok(other),
        }
    }

    /// Validate requested outputs & `WxH` modes against connected `/sys/class/drm/card*-*/status`
    /// and `/modes` whenever `/sys/class/drm` exposes connector status files.
    fn validate_drm_spec(&self, spec: &XSpec) -> Result<()> {
        let drm_dir = self.cfg.path("/sys/class/drm");
        let Ok(entries) = std::fs::read_dir(&drm_dir) else {
            return Ok(());
        };
        struct DrmConnector {
            conn: String,
            modes: Vec<String>,
        }
        let mut has_connectors = false;
        let mut connected: Vec<DrmConnector> = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let Some((card, conn)) = name.split_once('-') else { continue };
            if !card.starts_with("card") || !card[4..].bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let status_path = entry.path().join("status");
            let Ok(status) = std::fs::read_to_string(&status_path) else { continue };
            has_connectors = true;
            if !status.trim().eq_ignore_ascii_case("connected") {
                continue;
            }
            let modes = std::fs::read_to_string(entry.path().join("modes"))
                .unwrap_or_default()
                .lines()
                .map(|l| l.trim().trim_end_matches(['i', 'p']).to_string())
                .filter(|l| !l.is_empty())
                .collect();
            connected.push(DrmConnector { conn: conn.to_string(), modes });
        }
        if !has_connectors {
            return Ok(());
        }
        if connected.is_empty() {
            return Err(HelperError::invalid("no connected display found in /sys/class/drm"));
        }
        let driver = self.xorg_driver(spec);
        let strip_dash = |s: &str| s.chars().filter(|c| *c != '-').collect::<String>();
        let connector_family = |s: &str| -> &'static str {
            let u = s.to_ascii_uppercase();
            if u.starts_with("EDP") {
                "EDP"
            } else if u.starts_with("HDMI") {
                "HDMI"
            } else if u.starts_with("DP") || u.starts_with("DISPLAYPORT") || u.starts_with("USB-C") {
                "DP"
            } else if u.starts_with("DVI-D") {
                "DVI-D"
            } else if u.starts_with("DVI-I") {
                "DVI-I"
            } else if u.starts_with("DVI") {
                "DVI"
            } else if u.starts_with("VGA") {
                "VGA"
            } else {
                "OTHER"
            }
        };
        let exact_match = |conn: &str, out: &str| -> bool {
            if conn.eq_ignore_ascii_case(out) || strip_dash(conn).eq_ignore_ascii_case(&strip_dash(out)) {
                return true;
            }
            if let Some(rest) = conn.strip_prefix("HDMI-A-") {
                if out.eq_ignore_ascii_case(&format!("HDMI-{rest}"))
                    || out.eq_ignore_ascii_case(&format!("HDMI{rest}"))
                {
                    return true;
                }
            }
            false
        };
        for m in &spec.monitors {
            let want_mode = format!("{}x{}", m.width, m.height);
            let mut matched: Vec<&DrmConnector> = connected
                .iter()
                .filter(|c| exact_match(&c.conn, &m.output))
                .collect();
            // Proprietary NVIDIA X driver names outputs 0-based (HDMI-0, DP-2) while nvidia-drm
            // exposes 1-based DRM connectors (HDMI-A-1, DP-1); match by connector family in that case.
            if matched.is_empty() && driver == Driver::Nvidia {
                let fam = connector_family(&m.output);
                if fam != "OTHER" {
                    matched = connected
                        .iter()
                        .filter(|c| connector_family(&c.conn) == fam)
                        .collect();
                }
            }
            if matched.is_empty() {
                return Err(HelperError::invalid(format!(
                    "{}: output is not connected in /sys/class/drm", m.output
                )));
            }
            let any_mode_list = matched.iter().any(|c| !c.modes.is_empty());
            if any_mode_list && !matched.iter().any(|c| c.modes.iter().any(|md| md == &want_mode)) {
                return Err(HelperError::invalid(format!(
                    "{}: mode {want_mode} is not supported by connected display", m.output
                )));
            }
        }
        Ok(())
    }

    /// Also checked before the password prompt: a foreign file is never asked about.
    pub(super) fn xorg_check(&self, spec_json: &str) -> Result<XSpec> {
        let spec = parse_spec(spec_json)?;
        self.validate_drm_spec(&spec)?;
        self.xorg_current()?;
        Ok(spec)
    }

    pub(super) fn apply_display_xorg(&self, spec_json: &str) -> Result<Value> {
        let spec = self.xorg_check(spec_json)?;
        let driver = self.xorg_driver(&spec);
        let blocked = self.xorg_gsync_blocked();
        let gsync_off = driver == Driver::Nvidia
            && (spec.allow_gsync_compatible == Some(false) || (blocked && spec.allow_gsync_compatible != Some(true)));
        let text = render(&spec, driver, gsync_off);
        let file = self.cfg.path(XORG_FILE);
        let changed = self.xorg_current()?.as_deref() != Some(text.as_str());
        if changed {
            let fail = |e: std::io::Error| HelperError::failed(format!("{XORG_FILE} was not written: {e}"));
            store::ensure_dir(&self.cfg.path(XORG_DIR), 0o755).map_err(fail)?;
            store::write_atomic(&file, text.as_bytes(), 0o644).map_err(fail)?;
            // A file kept from an older run may have another mode.
            std::fs::set_permissions(&file, std::os::unix::fs::PermissionsExt::from_mode(0o644)).map_err(fail)?;
        }
        Ok(json!({
            "file": XORG_FILE, "written": true, "changed": changed, "driver": driver.name(),
            "gsync_compatible_off": gsync_off, "gsync_blocked_elsewhere": blocked,
            "monitors": spec.monitors.len(), "applies": "at the next start of Xorg",
        }))
    }

    pub(super) fn clear_display_xorg(&self) -> Result<Value> {
        let removed = match self.xorg_current()? {
            None => false,
            Some(_) => {
                std::fs::remove_file(self.cfg.path(XORG_FILE))
                    .map_err(|e| HelperError::failed(format!("{XORG_FILE} was not removed: {e}")))?;
                true
            }
        };
        Ok(json!({"file": XORG_FILE, "removed": removed}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{ok, refusals, temp_root, Bench, MockRunner, TempRoot};

    const NO_GSYNC: &str = "/etc/X11/xorg.conf.d/20-nvidia-no-gsync.conf";
    const NO_GSYNC_TEXT: &str = "Section \"OutputClass\"\n    Identifier \"nvidia-no-gsync\"\n    MatchDriver \"nvidia-drm\"\n    Option \"MetaModes\" \"HDMI-0: 3840x2160_144 +0+0 {AllowGSYNCCompatible=Off}\"\nEndSection\n";

    fn bench(r: &TempRoot) -> Bench {
        let run = MockRunner::new(|_, _| ok(""));
        Bench::new(&r.config(), Arc::new(Gpu::new(r.config(), run)))
    }

    fn one(driver: &str) -> String {
        format!(r#"[{{"output":"HDMI-0","width":3840,"height":2160,"rate":143.99,"x":0,"y":0,"primary":true,"driver":"{driver}"}}]"#)
    }

    #[test]
    fn nvidia_single_monitor_matches_the_reference_snippet() {
        let r = temp_root("xorg-nv1");
        let v = bench(&r).json("ApplyDisplayXorg", &(one("nvidia"),));
        assert_eq!((&v["changed"], &v["driver"], &v["gsync_compatible_off"]), (&json!(true), &json!("nvidia"), &json!(false)));
        let t = r.read(XORG_FILE);
        assert!(t.starts_with(XORG_HEADER), "{t}");
        assert!(t.contains("Section \"OutputClass\"\n    Identifier \"nfua-display-init\"\n    MatchDriver \"nvidia-drm\"\n"));
        assert!(t.contains("    Option \"MetaModes\" \"HDMI-0: 3840x2160_144 +0+0; nvidia-auto-select\"\n"), "{t}");
        assert!(!t.contains("nvidiaXineramaInfoOrder"));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(r.path(XORG_FILE)).unwrap().permissions().mode() & 0o777, 0o644);
        // The same list again changes nothing.
        assert_eq!(bench(&r).json("ApplyDisplayXorg", &(one("nvidia"),))["changed"], json!(false));
    }

    #[test]
    fn nvidia_multi_monitor_negative_positions_and_primary_order() {
        let r = temp_root("xorg-nv2");
        let spec = r#"{"driver":"nvidia","monitors":[
            {"output":"DP-2","width":1920,"height":1080,"rate":60,"x":-1920,"y":540},
            {"output":"HDMI-0","width":3840,"height":2160,"rate":159.97,"x":0,"y":0,"primary":true,"rotation":"normal"},
            {"output":"DP-4","width":2560,"height":1440,"rate":59.95,"x":3840,"y":0,"rotation":"left"}]}"#;
        bench(&r).json("ApplyDisplayXorg", &(spec,));
        let t = r.read(XORG_FILE);
        assert!(t.contains(
            "Option \"MetaModes\" \"DP-2: 1920x1080_60 -1920+540, HDMI-0: 3840x2160_160 +0+0, DP-4: 2560x1440_60 +3840+0 {Rotation=left}; nvidia-auto-select\""
        ), "{t}");
        assert!(t.contains("Option \"nvidiaXineramaInfoOrder\" \"HDMI-0, DP-2, DP-4\""), "{t}");
    }

    #[test]
    fn a_blocked_gsync_stays_blocked() {
        // Blocked by another snippet: kept off unless the list asks for it explicitly.
        let r = temp_root("xorg-gs1");
        r.write(NO_GSYNC, NO_GSYNC_TEXT);
        let v = bench(&r).json("ApplyDisplayXorg", &(one("nvidia"),));
        assert_eq!((&v["gsync_compatible_off"], &v["gsync_blocked_elsewhere"]), (&json!(true), &json!(true)));
        assert!(r.read(XORG_FILE).contains("\"HDMI-0: 3840x2160_144 +0+0 {AllowGSYNCCompatible=Off}; nvidia-auto-select\""));
        assert_eq!(r.read(NO_GSYNC), NO_GSYNC_TEXT, "the other snippet is never touched");
        let on = r#"{"allow_gsync_compatible":true,"monitors":[{"output":"HDMI-0","width":3840,"height":2160,"rate":144,"x":0,"y":0,"driver":"nvidia"}]}"#;
        bench(&r).json("ApplyDisplayXorg", &(on,));
        assert!(!r.read(XORG_FILE).contains("AllowGSYNCCompatible"));
        // Asked off without any other snippet; a commented-out line blocks nothing.
        let r = temp_root("xorg-gs2");
        r.write("/etc/X11/xorg.conf.d/30-old-no-gsync.conf", "# Option \"MetaModes\" \"HDMI-0: nvidia-auto-select {AllowGSYNCCompatible=Off}\"\n");
        let off = one("nvidia").replace("\"driver\"", "\"allow_gsync_compatible\":false,\"driver\"");
        let v = bench(&r).json("ApplyDisplayXorg", &(off,));
        assert_eq!((&v["gsync_compatible_off"], &v["gsync_blocked_elsewhere"]), (&json!(true), &json!(false)));
        assert!(blocks_gsync("Option \"MetaModes\" \"X: a { AllowGSYNCCompatible = off }\""));
    }

    #[test]
    fn rates_far_above_a_thousand_hz_are_saved() {
        let r = temp_root("xorg-fast");
        for (rate, want) in [
            ("1000.5", "1920x1080_1001"),
            ("1024", "1920x1080_1024"),
            ("4000", "1920x1080_4000"),
            ("100000", "1920x1080_100000"),
        ] {
            let spec = format!(r#"[{{"output":"DP-0","width":1920,"height":1080,"rate":{rate},"x":0,"y":0,"driver":"nvidia"}}]"#);
            let v = bench(&r).json("ApplyDisplayXorg", &(spec,));
            assert_eq!(v["driver"], json!("nvidia"));
            let t = r.read(XORG_FILE);
            assert!(t.contains(&format!("\"DP-0: {want} +0+0; nvidia-auto-select\"")), "{t}");
        }
        let amd = r#"[{"output":"DisplayPort-0","width":1920,"height":1080,"rate":4000,"x":0,"y":0,"driver":"amd"}]"#;
        bench(&r).json("ApplyDisplayXorg", &(amd,));
        assert!(r.read(XORG_FILE).contains("# DisplayPort-0: 1920x1080 at 4000 Hz"));
    }

    #[test]
    fn the_driver_is_detected_when_not_given() {
        let r = temp_root("xorg-detect");
        let spec = r#"[{"output":"HDMI-0","width":3840,"height":2160,"rate":144,"x":0,"y":0}]"#;
        assert_eq!(bench(&r).json("ApplyDisplayXorg", &(spec,))["driver"], json!("modesetting"));
        r.write("/sys/module/nvidia_drm/refcnt", "3\n");
        assert_eq!(bench(&r).json("ApplyDisplayXorg", &(spec,))["driver"], json!("nvidia"));
        assert!(r.read(XORG_FILE).contains("MatchDriver \"nvidia-drm\""));
    }

    #[test]
    fn amd_intel_and_modesetting_get_monitor_sections() {
        for driver in ["amd", "intel", "modesetting"] {
            let r = temp_root("xorg-amd");
            r.write(NO_GSYNC, NO_GSYNC_TEXT);
            let spec = format!(
                r#"[{{"output":"HDMI-A-0","width":2560,"height":1440,"rate":164.96,"x":1920,"y":0,"primary":true,"driver":"{driver}"}},
                   {{"output":"DisplayPort-1","width":1920,"height":1080,"rate":60,"x":0,"y":-100,"rotation":"inverted"}}]"#
            );
            let v = bench(&r).json("ApplyDisplayXorg", &(spec,));
            assert_eq!((&v["driver"], &v["gsync_compatible_off"]), (&json!(driver), &json!(false)));
            let t = r.read(XORG_FILE);
            assert!(t.starts_with(XORG_HEADER) && !t.contains("OutputClass") && !t.contains("AllowGSYNC"), "{t}");
            assert!(t.contains(
                "Section \"Monitor\"\n    Identifier \"HDMI-A-0\"\n    Option \"PreferredMode\" \"2560x1440\"\n    Option \"Position\" \"1920 0\"\n    Option \"Primary\" \"true\"\nEndSection\n"
            ), "{t}");
            assert!(t.contains(
                "Section \"Monitor\"\n    Identifier \"DisplayPort-1\"\n    Option \"PreferredMode\" \"1920x1080\"\n    Option \"Position\" \"0 -100\"\n    Option \"Rotate\" \"inverted\"\nEndSection\n"
            ), "{t}");
            assert_eq!(t.matches("Section \"Monitor\"").count(), 2);
        }
    }

    #[test]
    fn bad_lists_never_reach_the_prompt_or_the_disk() {
        let m = |o: &str, w: u32, h: u32, rate: &str, x: i64| {
            format!(r#"[{{"output":{o},"width":{w},"height":{h},"rate":{rate},"x":{x},"y":0}}]"#)
        };
        let bad = [
            "".to_string(),
            "[]".into(),
            "{\"monitors\":[]}".into(),
            "not json".into(),
            m("\"HDMI-0\\\" +0+0\\nEndSection\"", 1920, 1080, "60", 0),
            m("\"HDMI 0\"", 1920, 1080, "60", 0),
            m("\"HDMI-0;rm\"", 1920, 1080, "60", 0),
            m("\"$(id)\"", 1920, 1080, "60", 0),
            m("\"\"", 1920, 1080, "60", 0),
            m(&format!("\"{}\"", "A".repeat(33)), 1920, 1080, "60", 0),
            m("\"HDMI-0\"", 639, 1080, "60", 0),
            m("\"HDMI-0\"", 15361, 1080, "60", 0),
            m("\"HDMI-0\"", 1920, 479, "60", 0),
            m("\"HDMI-0\"", 1920, 8641, "60", 0),
            m("\"HDMI-0\"", 1920, 1080, "23.9", 0),
            m("\"HDMI-0\"", 1920, 1080, "100000.5", 0),
            m("\"HDMI-0\"", 1920, 1080, "1e9", 0),
            m("\"HDMI-0\"", 1920, 1080, "\"60\"", 0),
            m("\"HDMI-0\"", 1920, 1080, "60", 32769),
            m("\"HDMI-0\"", 1920, 1080, "60", -32769),
            r#"[{"output":"A","width":1920,"height":1080,"rate":60,"x":0,"y":0,"extra":1}]"#.into(),
            r#"[{"output":"A","width":1920,"height":1080,"rate":60,"x":0,"y":0,"rotation":"sideways"}]"#.into(),
            r#"[{"output":"A","width":1920,"height":1080,"rate":60,"x":0,"y":0,"driver":"vesa"}]"#.into(),
            r#"[{"output":"A","width":1920,"height":1080,"rate":60,"x":0,"y":0},{"output":"A","width":1920,"height":1080,"rate":60,"x":1920,"y":0}]"#.into(),
            r#"[{"output":"A","width":1920,"height":1080,"rate":60,"x":0,"y":0,"primary":true},{"output":"B","width":1920,"height":1080,"rate":60,"x":1920,"y":0,"primary":true}]"#.into(),
            r#"[{"output":"A","width":1920,"height":1080,"rate":60,"x":0,"y":0,"driver":"amd"},{"output":"B","width":1920,"height":1080,"rate":60,"x":1920,"y":0,"driver":"nvidia"}]"#.into(),
            format!("[{}]", vec![r#"{"output":"A","width":1920,"height":1080,"rate":60,"x":0,"y":0}"#; 17].join(",")),
            "[".repeat(20000),
        ];
        let r = temp_root("xorg-bad");
        let b = bench(&r);
        for spec in &bad {
            assert_eq!(b.error("ApplyDisplayXorg", &(spec.as_str(),)), "Invalid", "{spec}");
        }
        assert!(b.auth.asked.lock().unwrap().is_empty());
        assert!(!r.path(XORG_FILE).exists() && !r.path(XORG_DIR).exists());
        assert!(valid_output("HDMI-A-0") && valid_output("DP-1.2") && valid_output("eDP_1"));
    }

    #[test]
    fn a_foreign_file_is_left_alone_and_clear_removes_only_ours() {
        let r = temp_root("xorg-clear");
        let b = bench(&r);
        // Nothing there: no error.
        assert_eq!(b.json("ClearDisplayXorg", &())["removed"], json!(false));
        b.json("ApplyDisplayXorg", &(one("nvidia"),));
        assert_eq!(b.json("ClearDisplayXorg", &())["removed"], json!(true));
        assert!(!r.path(XORG_FILE).exists());
        assert_eq!(b.json("ClearDisplayXorg", &())["removed"], json!(false));
        // Somebody else's file of that name stays as it is.
        r.write(XORG_FILE, "Section \"Device\"\nEndSection\n");
        let asked = b.auth.asked.lock().unwrap().len();
        assert_eq!(b.error("ApplyDisplayXorg", &(one("nvidia"),)), "Failed");
        assert_eq!(b.auth.asked.lock().unwrap().len(), asked, "refused before the prompt");
        assert_eq!(b.error("ClearDisplayXorg", &()), "Failed");
        assert_eq!(r.read(XORG_FILE), "Section \"Device\"\nEndSection\n");
        // A link is never followed.
        std::fs::remove_file(r.path(XORG_FILE)).unwrap();
        r.write("/elsewhere.conf", &format!("{XORG_HEADER}\n"));
        std::os::unix::fs::symlink(r.path("/elsewhere.conf"), r.path(XORG_FILE)).unwrap();
        assert_eq!(b.error("ApplyDisplayXorg", &(one("amd"),)), "Failed");
        assert_eq!(b.error("ClearDisplayXorg", &()), "Failed");
        assert_eq!(r.read("/elsewhere.conf"), format!("{XORG_HEADER}\n"));
    }

    #[test]
    fn refused_callers_write_nothing() {
        let with = |r: &TempRoot, i: usize| {
            let (answer, gate, kind) = refusals().into_iter().nth(i).unwrap();
            let run = MockRunner::new(|_, _| ok(""));
            (Bench::with(&r.config(), Arc::new(Gpu::new(r.config(), run)), answer, gate), kind)
        };
        for i in 0..refusals().len() {
            let r = temp_root("xorg-deny");
            let (b, kind) = with(&r, i);
            assert_eq!(b.error("ApplyDisplayXorg", &(one("nvidia"),)), kind);
            assert!(!r.path(XORG_FILE).exists());
            r.write(XORG_FILE, &format!("{XORG_HEADER}\n"));
            let (b, kind) = with(&r, i);
            assert_eq!(b.error("ClearDisplayXorg", &()), kind);
            assert!(r.path(XORG_FILE).exists());
        }
    }

    #[test]
    fn drm_validation_rejects_disconnected_outputs_and_unsupported_modes() {
        let r = temp_root("xorg-drm-val");
        r.write("/sys/class/drm/card0-eDP-1/status", "connected\n");
        r.write("/sys/class/drm/card0-eDP-1/modes", "1920x1200\n1920x1080\n");
        r.write("/sys/class/drm/card0-HDMI-A-1/status", "disconnected\n");
        r.write("/sys/class/drm/card0-HDMI-A-1/modes", "");
        let b = bench(&r);

        // Supported connected output & mode passes and uses dedicated display-xorg polkit action.
        let ok_spec = r#"[{"output":"eDP-1","width":1920,"height":1200,"rate":60,"x":0,"y":0,"driver":"intel"}]"#;
        let v = b.json("ApplyDisplayXorg", &(ok_spec,));
        assert_eq!(v["driver"], json!("intel"));
        assert_eq!(
            b.auth.asked.lock().unwrap().last().map(|a| a.0.as_str()),
            Some(DISPLAY_XORG_ACTION)
        );

        // Unsupported mode on connected output is rejected before Polkit prompt.
        let asked_before = b.auth.asked.lock().unwrap().len();
        let bad_mode = r#"[{"output":"eDP-1","width":3840,"height":2160,"rate":60,"x":0,"y":0,"driver":"intel"}]"#;
        assert_eq!(b.error("ApplyDisplayXorg", &(bad_mode,)), "Invalid");
        // Disconnected output is rejected before Polkit prompt.
        let disconnected = r#"[{"output":"HDMI-1","width":1920,"height":1080,"rate":60,"x":0,"y":0,"driver":"intel"}]"#;
        assert_eq!(b.error("ApplyDisplayXorg", &(disconnected,)), "Invalid");
        assert_eq!(b.auth.asked.lock().unwrap().len(), asked_before);

        // NVIDIA 0-based output (HDMI-0) validates against connected DRM HDMI-A-1 modes.
        let r_nv = temp_root("xorg-drm-nv");
        r_nv.write("/sys/class/drm/card0-HDMI-A-1/status", "connected\n");
        r_nv.write("/sys/class/drm/card0-HDMI-A-1/modes", "3840x2160\n2560x1440\n");
        let b_nv = bench(&r_nv);
        assert_eq!(b_nv.json("ApplyDisplayXorg", &(one("nvidia"),))["written"], json!(true));
        let bad_nv_mode = r#"[{"output":"HDMI-0","width":7680,"height":4320,"rate":60,"x":0,"y":0,"driver":"nvidia"}]"#;
        assert_eq!(b_nv.error("ApplyDisplayXorg", &(bad_nv_mode,)), "Invalid");
        let missing_dp = r#"[{"output":"DP-0","width":3840,"height":2160,"rate":60,"x":0,"y":0,"driver":"nvidia"}]"#;
        assert_eq!(b_nv.error("ApplyDisplayXorg", &(missing_dp,)), "Invalid");
    }
}
