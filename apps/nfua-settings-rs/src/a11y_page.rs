//! Accessibility & Color Filters (Color Vision) backend for `nfua-settings-rs`.
//!
//! Wires `nfua_common_rs::a11y::{A11yConfig, ColorVisionMode, ColorVisionStrengthPreset,
//! ORCA_APT_PACKAGES, apply_config_to_gate, daltonize_rgb, load_from, save_to,
//! semantic_status_colors}` into Settings with strict sandbox/test guards so tests
//! and automation sessions never read or mutate real `$HOME/.config/nfua/shell/a11y.json`
//! or start package installs. The optional Orca pack installs through the root helper
//! `io.github.nfuaos.Install1` ([`crate::pkg_install`]): no terminal, no `pkexec`, no `sudo`.

use std::env;
use std::path::{Path, PathBuf};

use nfua_common_rs::a11y::color_vision::Rgb;
use nfua_common_rs::a11y::{
    self, daltonize_rgb, semantic_status_colors, A11yConfig, ColorVisionMode,
    ColorVisionStrengthPreset, ORCA_APT_PACKAGES,
};
use nfua_common_rs::paths;

use crate::backends;
use crate::pkg_install::{install_packages, PkgError, PkgOps, Stage};

/// One preview swatch entry `(name, original_rgb, corrected_rgb)`.
pub type PreviewSwatch = (&'static str, Rgb, Rgb);

/// `(ok_rgb, warn_rgb, err_rgb)` semantic status pill RGB triple.
pub type StatusPillColors = (Rgb, Rgb, Rgb);

/// Vivid 6-color reference strip rendered in Card 1 (Original vs. Live Corrected).
pub const REFERENCE_SWATCHES: [(&str, Rgb); 6] = [
    ("Red", (239, 68, 68)),
    ("Orange", (249, 115, 22)),
    ("Yellow", (234, 179, 8)),
    ("Green", (34, 197, 94)),
    ("Cyan", (6, 182, 212)),
    ("Blue", (59, 130, 246)),
];

/// Recommended strength presets shown as 1-click chips below the strength slider.
pub const STRENGTH_PRESETS: [(ColorVisionStrengthPreset, &str); 3] = [
    (ColorVisionStrengthPreset::Mild, "Mild 35%"),
    (ColorVisionStrengthPreset::Moderate, "Moderate 65%"),
    (ColorVisionStrengthPreset::Strong, "Strong 100%"),
];

/// Outcome of persisting `a11y.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum A11ySaveOutcome {
    Saved(PathBuf),
    DryRun(String),
}

/// Canonical user path for `a11y.json` (`$NFUA_SHELL_A11Y_FILE` or `~/.config/nfua/shell/a11y.json`).
pub fn a11y_config_path() -> PathBuf {
    a11y::a11y_file()
}

pub fn is_safe_temp_path(path: &Path) -> bool {
    path.starts_with("/tmp") || path.starts_with(env::temp_dir())
}

pub fn is_live_write_blocked(target: &Path) -> bool {
    !is_safe_temp_path(target)
        && (cfg!(test) || backends::is_sandboxed() || paths::in_test() || paths::in_automation())
}

fn is_live_read_blocked(target: &Path) -> bool {
    !is_safe_temp_path(target) && (cfg!(test) || paths::in_test())
}

/// Concise UI pill label matching the Accessibility page design.
pub const fn mode_pill_label(mode: ColorVisionMode) -> &'static str {
    match mode {
        ColorVisionMode::Off => "Off",
        ColorVisionMode::Protanopia => "Protanopia (Red-Weak)",
        ColorVisionMode::Deuteranopia => "Deuteranopia (Green-Weak)",
        ColorVisionMode::Tritanopia => "Tritanopia (Blue-Yellow)",
        ColorVisionMode::Grayscale => "Grayscale",
    }
}

/// Short badge label for card headers and status banners.
pub const fn mode_short_label(mode: ColorVisionMode) -> &'static str {
    match mode {
        ColorVisionMode::Off => "Off",
        ColorVisionMode::Protanopia => "Protanopia",
        ColorVisionMode::Deuteranopia => "Deuteranopia",
        ColorVisionMode::Tritanopia => "Tritanopia",
        ColorVisionMode::Grayscale => "Grayscale",
    }
}

/// Format speech rate slider readout (`-100..=+100`).
pub fn format_speech_rate(rate: i32) -> String {
    let clamped = rate.clamp(-100, 100);
    if clamped == 0 {
        "0 (Normal)".to_string()
    } else if clamped > 0 {
        format!("+{clamped}")
    } else {
        format!("{clamped}")
    }
}

/// Effective mode for semantic status pills (treats 0% strength as `Off`).
pub fn effective_status_mode(cfg: &A11yConfig) -> ColorVisionMode {
    if cfg.clamped_color_vision_strength() == 0 {
        ColorVisionMode::Off
    } else {
        cfg.color_vision_mode
    }
}

/// Return `(name, original_rgb, corrected_rgb)` for all 6 reference swatches.
pub fn preview_swatches(cfg: &A11yConfig) -> [PreviewSwatch; 6] {
    let mode = cfg.color_vision_mode;
    let strength = cfg.clamped_color_vision_strength();
    REFERENCE_SWATCHES.map(|(name, orig)| (name, orig, daltonize_rgb(orig, mode, strength)))
}

/// Return live `(ok_rgb, warn_rgb, err_rgb)` semantic status pill colors for `cfg` and polarity.
pub fn preview_status_pills(cfg: &A11yConfig, dark: bool) -> StatusPillColors {
    semantic_status_colors(effective_status_mode(cfg), dark)
}

/// Load the active [`A11yConfig`] without touching real `$HOME` during unit/harness tests.
pub fn load_config() -> A11yConfig {
    load_config_from(&a11y_config_path())
}

/// Load [`A11yConfig`] from `path` (guarded against real `$HOME` reads during tests).
pub fn load_config_from(path: &Path) -> A11yConfig {
    if is_live_read_blocked(path) {
        return A11yConfig::default();
    }
    a11y::load_from(path)
}

/// Persist `cfg` into the active `a11y.json` path (sandbox/test-guarded).
pub fn save_config(cfg: &A11yConfig) -> Result<A11ySaveOutcome, String> {
    save_config_to(&a11y_config_path(), cfg)
}

/// Persist `cfg` into `path` via [`nfua_common_rs::a11y::save_to`] and refresh the fast gate.
/// Strictly refuses writes outside temp paths during tests / agent / automation sessions.
pub fn save_config_to(path: &Path, cfg: &A11yConfig) -> Result<A11ySaveOutcome, String> {
    let normalized = A11yConfig {
        speech_rate: cfg.clamped_speech_rate(),
        color_vision_strength: cfg.clamped_color_vision_strength(),
        ..cfg.clone()
    };
    if is_live_write_blocked(path) {
        return Ok(A11ySaveOutcome::DryRun(format!(
            "Dry-run: would save accessibility settings to {}",
            path.display()
        )));
    }
    a11y::save_to(path, &normalized)?;
    a11y::apply_config_to_gate(&normalized);
    Ok(A11ySaveOutcome::Saved(path.to_path_buf()))
}

pub fn command_exists_on_path(bin: &str) -> bool {
    let Some(path_var) = env::var_os("PATH") else {
        return false;
    };
    env::split_paths(&path_var).any(|dir| dir.join(bin).is_file())
}

/// Whether the `orca` screen-reader binary is installed on `PATH`.
pub fn is_orca_installed() -> bool {
    command_exists_on_path("orca")
}

/// One-line reason shown by the package helper (and in its restore point list).
pub const ORCA_INSTALL_NOTE: &str = "Orca screen reader (from Settings)";

/// The dry-run text when this session must not install anything (tests, sandbox, automation
/// sessions), else `None`. Checked before any bus connection exists.
pub fn orca_install_gate() -> Option<String> {
    if cfg!(test) || backends::is_sandboxed() || paths::in_test() || paths::in_automation() {
        Some(format!(
            "Dry-run: would ask the package helper to install {}.",
            ORCA_APT_PACKAGES.join(" ")
        ))
    } else {
        None
    }
}

/// Install [`ORCA_APT_PACKAGES`] through `pkg` (the root helper `io.github.nfuaos.Install1`:
/// polkit password, restore point, stale package lists refreshed once). Blocks; run it on a
/// worker thread.
pub fn install_orca_with(pkg: &dyn PkgOps, stage: &mut dyn FnMut(Stage)) -> Result<(), PkgError> {
    install_packages(pkg, ORCA_APT_PACKAGES, ORCA_INSTALL_NOTE, stage)
}

/// Status text for a running Orca install (English; the banner translates it).
pub fn orca_stage_text(stage: Stage) -> String {
    match stage {
        Stage::Authorizing => "Waiting for the administrator password to install Orca…".into(),
        Stage::Checking => "Preparing the Orca screen reader installation…".into(),
        Stage::Refreshing => "Refreshing the package lists…".into(),
        Stage::Downloading(p) => format!("Downloading the Orca screen reader: {}%", p.round() as u32),
        Stage::Installing(p) => format!("Installing the Orca screen reader: {}%", p.round() as u32),
    }
}

/// The banner after the install finished, or `None` when the user closed the password dialog
/// (nothing to report then). `true` = success.
pub fn orca_result_text(res: &Result<(), PkgError>) -> Option<(bool, String)> {
    match res {
        Ok(()) => Some((true, "Orca screen reader installed.".into())),
        Err(e) if e.dismissed() => None,
        Err(e) => Some((false, format!("Could not install the Orca screen reader: {}", e.summary()))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_a11y_path(tag: &str) -> (PathBuf, PathBuf) {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!(
            "nfua-settings-a11y-test-{tag}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let shell_dir = dir.join("nfua/shell");
        fs::create_dir_all(&shell_dir).unwrap();
        let file = shell_dir.join("a11y.json");
        (dir, file)
    }

    #[test]
    fn a11y_json_roundtrip_in_temp_dir_and_sandbox_blocks_real_home() {
        let non_tmp = Path::new("/nonexistent-home-guard/.config/nfua/shell/a11y.json");
        assert!(is_live_write_blocked(non_tmp));
        assert!(is_live_read_blocked(non_tmp));
        assert_eq!(load_config_from(non_tmp), A11yConfig::default());
        let dry = save_config_to(non_tmp, &A11yConfig::default()).unwrap();
        assert!(matches!(dry, A11ySaveOutcome::DryRun(_)));

        let (dir, path) = temp_a11y_path("roundtrip");
        assert!(!is_live_write_blocked(&path));

        let cfg = A11yConfig {
            screen_reader: true,
            atspi_bridge: true,
            high_contrast: true,
            always_show_focus_ring: true,
            reduce_motion: true,
            speech_rate: 45,
            speech_locale: Some("uk".into()),
            color_vision_mode: ColorVisionMode::Deuteranopia,
            color_vision_strength: 65,
        };
        let saved = save_config_to(&path, &cfg).expect("save temp a11y.json");
        assert_eq!(saved, A11ySaveOutcome::Saved(path.clone()));

        let reloaded = load_config_from(&path);
        assert_eq!(reloaded, cfg);

        let clamped = A11yConfig {
            speech_rate: 999,
            color_vision_strength: 220,
            color_vision_mode: ColorVisionMode::Tritanopia,
            ..Default::default()
        };
        save_config_to(&path, &clamped).expect("save clamped a11y.json");
        let reloaded_clamped = load_config_from(&path);
        assert_eq!(reloaded_clamped.speech_rate, 100);
        assert_eq!(reloaded_clamped.color_vision_strength, 100);
        assert_eq!(reloaded_clamped.color_vision_mode, ColorVisionMode::Tritanopia);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn color_vision_preview_swatches_and_status_pills_update_per_mode_and_strength() {
        let mut cfg = A11yConfig::default();
        let off_swatches = preview_swatches(&cfg);
        assert_eq!(off_swatches.len(), 6);
        for (_, orig, corr) in off_swatches {
            assert_eq!(orig, corr, "Off mode keeps original swatches intact");
        }
        assert_eq!(
            preview_status_pills(&cfg, true),
            semantic_status_colors(ColorVisionMode::Off, true)
        );

        cfg.color_vision_mode = ColorVisionMode::Deuteranopia;
        cfg.color_vision_strength = 65;
        let deut = preview_swatches(&cfg);
        assert_ne!(deut[0].1, deut[0].2, "Deuteranopia daltonizes Red swatch");
        assert_ne!(deut[3].1, deut[3].2, "Deuteranopia daltonizes Green swatch");
        assert_eq!(
            preview_status_pills(&cfg, true),
            semantic_status_colors(ColorVisionMode::Deuteranopia, true)
        );

        cfg.color_vision_mode = ColorVisionMode::Grayscale;
        cfg.color_vision_strength = 100;
        let gray = preview_swatches(&cfg);
        for (_, _, corr) in gray {
            assert_eq!(corr.0, corr.1);
            assert_eq!(corr.1, corr.2);
        }
        let (ok, warn, err) = preview_status_pills(&cfg, false);
        assert_ne!(ok, warn);
        assert_ne!(warn, err);

        // Strength 0% acts as identity for both swatches and pills.
        cfg.color_vision_strength = 0;
        for (_, orig, corr) in preview_swatches(&cfg) {
            assert_eq!(orig, corr);
        }
        assert_eq!(
            preview_status_pills(&cfg, true),
            semantic_status_colors(ColorVisionMode::Off, true)
        );
    }

    #[test]
    fn orca_installs_through_the_package_helper_only() {
        use std::cell::RefCell;
        struct Fake {
            answers: RefCell<Vec<Result<(), PkgError>>>,
            seen: RefCell<Vec<(Vec<String>, String)>>,
        }
        impl PkgOps for Fake {
            fn install(&self, packages: &[&str], note: &str, p: &mut dyn FnMut(&str, f64)) -> Result<(), PkgError> {
                self.seen.borrow_mut().push((packages.iter().map(|s| s.to_string()).collect(), note.to_string()));
                p("download", 25.0);
                p("install", 90.0);
                self.answers.borrow_mut().remove(0)
            }
            fn refresh(&self, _: &mut dyn FnMut(&str, f64)) -> Result<(), PkgError> {
                Ok(())
            }
        }
        let fake = Fake { answers: RefCell::new(vec![Ok(())]), seen: RefCell::default() };
        let mut texts = Vec::new();
        let res = install_orca_with(&fake, &mut |st| texts.push(orca_stage_text(st)));
        assert_eq!(res, Ok(()));
        let (pkgs, note) = fake.seen.borrow()[0].clone();
        assert_eq!(pkgs, ORCA_APT_PACKAGES.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(note, ORCA_INSTALL_NOTE);
        assert_eq!(
            texts,
            [
                "Waiting for the administrator password to install Orca…",
                "Downloading the Orca screen reader: 25%",
                "Installing the Orca screen reader: 90%",
            ]
        );
        assert_eq!(orca_result_text(&res), Some((true, "Orca screen reader installed.".into())));

        // A closed password dialog stays silent; real failures say why.
        let dismissed = crate::pkg_install::error_from_reply("io.github.nfuaos.Install1.Error.Dismissed", "x");
        assert_eq!(orca_result_text(&Err(dismissed)), None);
        let failed = PkgError { kind: "Failed".into(), message: "The package manager stopped with exit code 100.".into(), tail: vec!["E: broken".into()] };
        let (ok, msg) = orca_result_text(&Err(failed)).unwrap();
        assert!(!ok && msg.starts_with("Could not install the Orca screen reader:") && msg.contains("E: broken"), "{msg}");

        // Tests, sandbox and automation sessions only dry-run, and never mention pkexec or sudo.
        let dry = orca_install_gate().expect("dry run in tests");
        assert!(dry.starts_with("Dry-run:"));
        assert!(dry.contains("orca") && dry.contains("at-spi2-core"));
        assert!(!dry.contains("pkexec") && !dry.contains("sudo"));
    }
}
