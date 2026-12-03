//! Bluetooth High-Quality Stereo (A2DP) lock helper for WirePlumber 0.5+.
//!
//! Shared by both `nfua-sound-rs` (Sound Settings checkbox) and `nfua-taskbar-rs`
//! (Volume Flyout quick toggle when a Bluetooth sink is present) via `#[path]`.
//!
//! Manages `<config_dir>/wireplumber/wireplumber.conf.d/51-nfua-bt-no-autoswitch.conf`
//! with exact WirePlumber 0.5 SPA-JSON syntax to prevent Bluetooth headphones from
//! automatically dropping to low-quality mono HFP/HSP headset profile when an app opens
//! a microphone stream.

use nfua_common_rs::paths::{self, XdgKind};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const CONF_FILE_NAME: &str = "51-nfua-bt-no-autoswitch.conf";

pub const CONF_CONTENT: &str = "\
wireplumber.settings = {
  bluetooth.autoswitch-to-headset-profile = false
}
";

/// User XDG config directory (`$XDG_CONFIG_HOME`, defaulting to `~/.config`).
pub fn default_config_dir() -> PathBuf {
    paths::xdg_base(XdgKind::Config)
}

/// Full path to `51-nfua-bt-no-autoswitch.conf` under `config_dir`.
pub fn conf_path(config_dir: &Path) -> PathBuf {
    config_dir
        .join("wireplumber")
        .join("wireplumber.conf.d")
        .join(CONF_FILE_NAME)
}

/// Returns true if Bluetooth A2DP stereo lock is enabled in `config_dir`.
pub fn bt_stereo_lock_enabled(config_dir: &Path) -> bool {
    let Ok(text) = fs::read_to_string(conf_path(config_dir)) else {
        return false;
    };
    for raw_line in text.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if let Some((k, v)) = line.split_once('=') {
            if k.trim() == "bluetooth.autoswitch-to-headset-profile" {
                let val = v.trim().trim_end_matches(',').trim();
                return val.eq_ignore_ascii_case("false");
            }
        }
    }
    false
}

/// Atomically write or remove `51-nfua-bt-no-autoswitch.conf` under `config_dir`.
pub fn set_bt_stereo_lock(config_dir: &Path, enabled: bool) -> Result<(), String> {
    let target = conf_path(config_dir);
    if !enabled {
        match fs::remove_file(&target) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(format!("could not remove {}: {e}", target.display())),
        }
    }
    let Some(dir) = target.parent() else {
        return Err("invalid WirePlumber config path".into());
    };
    fs::create_dir_all(dir)
        .map_err(|e| format!("could not create {}: {e}", dir.display()))?;

    let tmp = dir.join(format!(".{CONF_FILE_NAME}.tmp.{}", std::process::id()));
    {
        let mut f = fs::File::create(&tmp)
            .map_err(|e| format!("could not create temp config {}: {e}", tmp.display()))?;
        f.write_all(CONF_CONTENT.as_bytes())
            .and_then(|()| f.sync_all())
            .map_err(|e| format!("could not write temp config {}: {e}", tmp.display()))?;
    }
    fs::rename(&tmp, &target).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("could not install {}: {e}", target.display())
    })
}

/// True when this process is allowed to reload the live user `wireplumber` service.
pub fn may_reload_wireplumber() -> bool {
    !cfg!(test) && !paths::in_automation() && !paths::in_test()
}

/// Reload user `wireplumber` via `systemctl --user restart wireplumber`.
/// Strictly a no-op in automation, test harnesses, and unit tests.
pub fn reload_wireplumber() -> Result<(), String> {
    if !may_reload_wireplumber() {
        return Ok(());
    }
    let mut cmd = Command::new("systemctl");
    cmd.args(["--user", "restart", "wireplumber"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    paths::spawn_reaped(&mut cmd)
        .map(|_| ())
        .map_err(|e| format!("could not restart wireplumber: {e}"))
}

/// Write/remove the WirePlumber config atomically and reload `wireplumber` when live.
pub fn set_bt_stereo_lock_and_reload(config_dir: &Path, enabled: bool) -> Result<(), String> {
    set_bt_stereo_lock(config_dir, enabled)?;
    reload_wireplumber()
}

/// True when a sink name or description refers to a Bluetooth audio output.
pub fn is_bluetooth_sink_name(name: &str, desc: &str) -> bool {
    let n = name.to_ascii_lowercase();
    let d = desc.to_ascii_lowercase();
    n.contains("bluez_output")
        || n.contains("bluez_sink")
        || n.starts_with("bluez.")
        || d.contains("bluetooth")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn temp_cfg(tag: &str) -> PathBuf {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "nfua-bt-stereo-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_bt_stereo_lock_roundtrip_write_read_remove() {
        let cfg = temp_cfg("roundtrip");
        assert!(!bt_stereo_lock_enabled(&cfg));

        set_bt_stereo_lock(&cfg, true).unwrap();
        assert!(bt_stereo_lock_enabled(&cfg));

        let path = conf_path(&cfg);
        assert!(path.is_file());
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(text, CONF_CONTENT);
        assert!(text.contains("wireplumber.settings = {"));
        assert!(text.contains("bluetooth.autoswitch-to-headset-profile = false"));

        // Reload in unit tests must be a safe no-op.
        assert!(!may_reload_wireplumber());
        assert!(set_bt_stereo_lock_and_reload(&cfg, true).is_ok());

        // Disabling removes the file cleanly and is idempotent.
        set_bt_stereo_lock(&cfg, false).unwrap();
        assert!(!path.exists());
        assert!(!bt_stereo_lock_enabled(&cfg));
        set_bt_stereo_lock(&cfg, false).unwrap();

        let _ = fs::remove_dir_all(&cfg);
    }

    #[test]
    fn test_is_bluetooth_sink_detection() {
        assert!(is_bluetooth_sink_name("bluez_output.AA_BB_CC.a2dp-sink", "WH-1000XM5"));
        assert!(is_bluetooth_sink_name("bluez_sink.11_22.headset_head_unit", "Headset"));
        assert!(is_bluetooth_sink_name("alsa_output.0", "Bluetooth Audio"));
        assert!(!is_bluetooth_sink_name("alsa_output.pci-0000_0b_00.4.analog-stereo", "Speakers"));
    }
}
