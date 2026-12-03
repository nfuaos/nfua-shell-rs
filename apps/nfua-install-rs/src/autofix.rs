//! Post-install 1-click auto-fixes (Epic Games Store GPU rendering, Discord lockout prevention)
//! and safe orphaned desktop shortcut cleanup after package removal.

use std::collections::HashSet;
use std::env;
use std::fs;
use std::path::Path;

use nfua_common_rs::config;
use serde_json::{Map, Value};

use crate::launch;

/// Returns true when the host exposes a hardware GPU render node or NVIDIA driver.
pub fn has_hardware_gpu() -> bool {
    Path::new("/dev/dri/renderD128").exists() || Path::new("/proc/driver/nvidia/version").exists()
}

/// Merge a single boolean key into a JSON object settings file cleanly, preserving all other keys.
/// Creates parent directories and a fresh JSON object when the file does not exist.
/// Returns `Ok(true)` if the file was created or modified, `Ok(false)` if already up to date.
fn merge_json_bool(path: &Path, key: &str, value: bool) -> Result<bool, String> {
    let mut map: Map<String, Value> = if path.exists() {
        let raw = fs::read_to_string(path)
            .map_err(|e| format!("could not read {}: {e}", path.display()))?;
        if raw.trim().is_empty() {
            Map::new()
        } else {
            let parsed: Value = serde_json::from_str(&raw)
                .map_err(|e| format!("invalid JSON in {}: {e}", path.display()))?;
            match parsed {
                Value::Object(m) => m,
                _ => {
                    return Err(format!(
                        "{} does not contain a JSON object",
                        path.display()
                    ));
                }
            }
        }
    } else {
        Map::new()
    };

    if map.get(key).and_then(Value::as_bool) == Some(value) {
        return Ok(false);
    }
    map.insert(key.to_string(), Value::Bool(value));
    let mut out = serde_json::to_string_pretty(&Value::Object(map))
        .map_err(|e| format!("could not serialize JSON: {e}"))?;
    out.push('\n');
    config::atomic_write_text(path, &out)
        .map_err(|e| format!("could not write {}: {e}", path.display()))?;
    Ok(true)
}

/// Ensure Epic Games Launcher uses hardware GPU rendering (`"cpuRendering": false`) when a
/// hardware GPU is present, merging cleanly into `~/.local/share/com.epicgames.eglv2/settings/app-settings.json`.
///
/// No-ops and returns `Ok(false)` when `has_hw_gpu` is `false`.
pub fn configure_epic_gpu_rendering(home: &Path, has_hw_gpu: bool) -> Result<bool, String> {
    if !has_hw_gpu {
        return Ok(false);
    }
    let path = home
        .join(".local")
        .join("share")
        .join("com.epicgames.eglv2")
        .join("settings")
        .join("app-settings.json");
    merge_json_bool(&path, "cpuRendering", false)
}

/// Prevent Discord's mandatory `.deb` host-update lockout screen by setting
/// `"SKIP_HOST_UPDATE": true` in `~/.config/discord/settings.json` while preserving all existing keys.
pub fn configure_discord_skip_host_update(home: &Path) -> Result<bool, String> {
    let path = home.join(".config").join("discord").join("settings.json");
    merge_json_bool(&path, "SKIP_HOST_UPDATE", true)
}

/// Extract the primary executable token from a parsed `Exec=` argv, skipping `env` and `KEY=VAL` prefixes.
fn extract_exec_target(argv: &[String]) -> Option<(&str, Option<&str>)> {
    let mut i = 0;
    while i < argv.len() {
        let tok = argv[i].as_str();
        if i == 0 && (tok == "env" || tok == "/usr/bin/env") {
            i += 1;
            continue;
        }
        if i > 0 && tok.contains('=') && !tok.starts_with('/') && !tok.starts_with('-') {
            i += 1;
            continue;
        }
        if tok == "-u" && i > 0 && i + 1 < argv.len() {
            i += 2;
            continue;
        }
        if tok == "-i" && i > 0 {
            i += 1;
            continue;
        }
        // Detect `flatpak run [flags...] <app_id>`
        let base = Path::new(tok)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(tok);
        if base == "flatpak" && argv.get(i + 1).map(String::as_str) == Some("run") {
            let app_id = argv[i + 2..]
                .iter()
                .find(|a| !a.starts_with('-'))
                .map(String::as_str);
            return Some((tok, app_id));
        }
        return Some((tok, None));
    }
    None
}

/// Check if an executable target still exists on disk (either at its explicit path or on `PATH`).
fn executable_exists_on_disk(bin: &str) -> bool {
    let p = Path::new(bin);
    if p.is_absolute() || bin.contains('/') {
        return p.exists();
    }
    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            if dir.join(bin).is_file() {
                return true;
            }
        }
    }
    false
}

/// Parse the `[Desktop Entry]` `Type=` and `Exec=` fields from a `.desktop` file.
fn parse_desktop_exec_if_app(text: &str) -> Option<Vec<String>> {
    let mut inside = false;
    let mut is_non_app = false;
    let mut exec_raw: Option<&str> = None;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            inside = line == "[Desktop Entry]";
            continue;
        }
        if !inside || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        match k.trim_end() {
            "Type" => {
                if v.trim() != "Application" {
                    is_non_app = true;
                }
            }
            "Exec" => {
                exec_raw = Some(v.trim_start());
            }
            _ => {}
        }
    }
    if is_non_app {
        return None;
    }
    let raw = exec_raw?;
    let argv = launch::parse_exec(raw);
    if argv.is_empty() {
        None
    } else {
        Some(argv)
    }
}

/// Scan `*.desktop` files in `desktop_dir` (non-recursive) and remove ONLY shortcuts whose `Exec=`
/// target binary matches the just-removed package/binaries AND no longer exists on disk.
///
/// Never touches directories, non-`.desktop` files, unrelated apps, or shortcuts whose target binary
/// still exists on disk. Returns the number of removed shortcuts.
pub fn cleanup_removed_desktop_shortcuts(
    desktop_dir: &Path,
    removed_pkg: &str,
    removed_bins: &[String],
) -> usize {
    if !desktop_dir.is_dir() {
        return 0;
    }

    let mut exact_targets: HashSet<String> = HashSet::new();
    let mut base_targets: HashSet<String> = HashSet::new();
    if !removed_pkg.trim().is_empty() {
        exact_targets.insert(removed_pkg.trim().to_string());
        base_targets.insert(removed_pkg.trim().to_string());
    }
    for b in removed_bins {
        let trimmed = b.trim();
        if trimmed.is_empty() {
            continue;
        }
        exact_targets.insert(trimmed.to_string());
        if let Some(name) = Path::new(trimmed).file_name().and_then(|s| s.to_str()) {
            if !name.is_empty() {
                base_targets.insert(name.to_string());
            }
        }
    }
    if exact_targets.is_empty() && base_targets.is_empty() {
        return 0;
    }

    let Ok(rd) = fs::read_dir(desktop_dir) else {
        return 0;
    };

    let mut removed = 0usize;
    for entry in rd.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() {
            continue;
        }
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("desktop") {
            continue;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let Some(argv) = parse_desktop_exec_if_app(&text) else {
            continue;
        };
        let Some((exec_bin, flatpak_app_id)) = extract_exec_target(&argv) else {
            continue;
        };

        let should_remove = if let Some(fp_id) = flatpak_app_id {
            // Flatpak launcher shortcut: remove only if this exact Flatpak app ID was removed
            // and its desktop export is gone from standard Flatpak export dirs.
            exact_targets.contains(fp_id)
                && !Path::new(&format!(
                    "/var/lib/flatpak/exports/share/applications/{fp_id}.desktop"
                ))
                .exists()
                && !nfua_common_rs::paths::xdg_base(nfua_common_rs::paths::XdgKind::Data)
                    .join("flatpak/exports/share/applications")
                    .join(format!("{fp_id}.desktop"))
                    .exists()
        } else {
            let exec_base = Path::new(exec_bin)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(exec_bin);
            let matches_removed =
                exact_targets.contains(exec_bin) || base_targets.contains(exec_base);
            matches_removed && !executable_exists_on_disk(exec_bin)
        };

        if should_remove && fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }

    removed
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = env::temp_dir().join(format!("nfua-autofix-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn test_configure_epic_gpu_rendering_creates_merges_flips_and_noops() {
        let tmp = TempDir::new("epic");
        let settings_path = tmp
            .0
            .join(".local/share/com.epicgames.eglv2/settings/app-settings.json");

        // 1. No-op when has_hw_gpu == false (must not create file)
        assert_eq!(configure_epic_gpu_rendering(&tmp.0, false).unwrap(), false);
        assert!(!settings_path.exists());

        // 2. Creates new file with cpuRendering: false when missing
        assert_eq!(configure_epic_gpu_rendering(&tmp.0, true).unwrap(), true);
        let doc: Value =
            serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert_eq!(doc["cpuRendering"], Value::Bool(false));

        // 3. Idempotent when already false
        assert_eq!(configure_epic_gpu_rendering(&tmp.0, true).unwrap(), false);

        // 4. Preserves existing keys and flips cpuRendering: true -> false
        fs::write(
            &settings_path,
            r#"{"cpuRendering": true, "language": "en", "nested": {"fps": 160}}"#,
        )
        .unwrap();
        assert_eq!(configure_epic_gpu_rendering(&tmp.0, true).unwrap(), true);
        let merged: Value =
            serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert_eq!(merged["cpuRendering"], Value::Bool(false));
        assert_eq!(merged["language"], Value::String("en".into()));
        assert_eq!(merged["nested"]["fps"], serde_json::json!(160));
    }

    #[test]
    fn test_configure_discord_skip_host_update_creates_and_preserves_keys() {
        let tmp = TempDir::new("discord");
        let settings_path = tmp.0.join(".config/discord/settings.json");

        // 1. Creates new file cleanly when absent
        assert_eq!(configure_discord_skip_host_update(&tmp.0).unwrap(), true);
        let doc: Value =
            serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert_eq!(doc["SKIP_HOST_UPDATE"], Value::Bool(true));

        // 2. Idempotent when already true
        assert_eq!(configure_discord_skip_host_update(&tmp.0).unwrap(), false);

        // 3. Merges into existing settings without losing user preferences
        fs::write(
            &settings_path,
            r##"{"BACKGROUND_COLOR": "#202225", "MINIMIZE_TO_TRAY": true}"##,
        )
        .unwrap();
        assert_eq!(configure_discord_skip_host_update(&tmp.0).unwrap(), true);
        let merged: Value =
            serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert_eq!(merged["SKIP_HOST_UPDATE"], Value::Bool(true));
        assert_eq!(merged["BACKGROUND_COLOR"], Value::String("#202225".into()));
        assert_eq!(merged["MINIMIZE_TO_TRAY"], Value::Bool(true));
    }

    #[test]
    fn test_cleanup_removed_desktop_shortcuts_only_removes_orphaned_matches() {
        let tmp = TempDir::new("desktop-cleanup");
        let desktop = tmp.0.join("Desktop");
        fs::create_dir_all(&desktop).unwrap();

        // A real existing binary inside our temp dir so this test is 100% deterministic
        let existing_bin = tmp.0.join("still-here-bin");
        fs::write(&existing_bin, "#!/bin/sh\n").unwrap();

        let missing_removed_bin = tmp.0.join("removed-game-launcher");
        let missing_unrelated_bin = tmp.0.join("unrelated-missing-app");

        // 1. Orphaned shortcut whose Exec= matches removed_bins and binary is gone -> MUST REMOVE
        let orphan_by_bin = desktop.join("Removed Game.desktop");
        fs::write(
            &orphan_by_bin,
            format!(
                "[Desktop Entry]\nType=Application\nName=Removed Game\nExec=\"{}\" %u\n",
                missing_removed_bin.display()
            ),
        )
        .unwrap();

        // 2. Orphaned shortcut whose Exec= basename matches removed_pkg and binary is gone -> MUST REMOVE
        let orphan_by_pkg = desktop.join("DemoPkg.desktop");
        fs::write(
            &orphan_by_pkg,
            "[Desktop Entry]\nType=Application\nName=DemoPkg\nExec=/nonexistent/path/demo-removed-pkg\n",
        )
        .unwrap();

        // 3. Shortcut matching removed_bins BUT binary STILL EXISTS on disk -> MUST KEEP
        let still_valid = desktop.join("Still Installed.desktop");
        fs::write(
            &still_valid,
            format!(
                "[Desktop Entry]\nType=Application\nName=Still Installed\nExec={}\n",
                existing_bin.display()
            ),
        )
        .unwrap();

        // 4. Unrelated shortcut whose binary doesn't exist -> MUST KEEP
        let unrelated = desktop.join("Unrelated.desktop");
        fs::write(
            &unrelated,
            format!(
                "[Desktop Entry]\nType=Application\nName=Unrelated\nExec={}\n",
                missing_unrelated_bin.display()
            ),
        )
        .unwrap();

        // 5. Subdirectory and non-.desktop file -> MUST KEEP (non-recursive)
        let sub_dir = desktop.join("nested.desktop");
        fs::create_dir_all(&sub_dir).unwrap();
        let nested_file = sub_dir.join("inner.desktop");
        fs::write(
            &nested_file,
            format!(
                "[Desktop Entry]\nType=Application\nName=Inner\nExec={}\n",
                missing_removed_bin.display()
            ),
        )
        .unwrap();
        let note_file = desktop.join("notes.txt");
        fs::write(&note_file, "hello").unwrap();

        let removed_count = cleanup_removed_desktop_shortcuts(
            &desktop,
            "demo-removed-pkg",
            &[
                missing_removed_bin.to_string_lossy().into_owned(),
                existing_bin.to_string_lossy().into_owned(),
            ],
        );

        assert_eq!(removed_count, 2);
        assert!(!orphan_by_bin.exists());
        assert!(!orphan_by_pkg.exists());
        assert!(still_valid.exists());
        assert!(unrelated.exists());
        assert!(nested_file.exists());
        assert!(note_file.exists());
    }
}
