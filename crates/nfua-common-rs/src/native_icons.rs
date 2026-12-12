//! Built-in native NFUA vector icons compiled into the binary.
//!
//! Shell windows that have no installed icon file must still show an NFUA icon in their title bar,
//! on the taskbar and in the task switcher, never an icon inherited from whatever third-party icon
//! theme happens to be active. These SVGs are the last NFUA-owned stop before the icon theme:
//! an installed file of the same name (user icon slot, `~/.local/share/nfua/icons`,
//! `/usr/share/nfua/icons`) still wins, so packagers and users can override them.
//!
//! Drawing rules: only axis-aligned rectangles and straight polygons, no rounded corners, so every
//! edge stays a sharp 90-degree NFUA corner and snaps cleanly to the pixel grid at 16 px.

/// Personalization: a monitor whose screen shows a two-tone wallpaper, with a strip of three accent
/// swatches (the colour picker) along the bottom of the screen.
pub const PERSONALIZE_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64" width="64" height="64">
<rect x="4" y="8" width="56" height="40" fill="#1b2230"/>
<rect x="7" y="11" width="50" height="34" fill="#0078d7"/>
<polygon points="7,45 7,33 24,21 38,33 57,19 57,45" fill="#00a2ff"/>
<polygon points="7,45 7,39 30,29 57,41 57,45" fill="#7fd0ff"/>
<rect x="40" y="13" width="14" height="6" fill="#ffffff"/>
<rect x="41" y="14" width="4" height="4" fill="#ff8c00"/>
<rect x="45" y="14" width="4" height="4" fill="#10a040"/>
<rect x="49" y="14" width="4" height="4" fill="#e3008c"/>
<rect x="28" y="48" width="8" height="5" fill="#1b2230"/>
<rect x="18" y="53" width="28" height="4" fill="#1b2230"/>
</svg>"##;

/// Icon names (lower-case) that resolve to a built-in native NFUA SVG.
const NATIVE: &[(&str, &str)] = &[
    ("nfua-personalize", PERSONALIZE_SVG),
    ("nfua-personalization", PERSONALIZE_SVG),
    ("nfua-settings-cp-personalization", PERSONALIZE_SVG),
];

/// The built-in SVG source for `name` (case-insensitive, optional `.desktop` / `-rs` suffix).
pub fn native_svg(name: &str) -> Option<&'static str> {
    let low = name.trim().to_lowercase();
    let low = low.strip_suffix(".desktop").unwrap_or(&low);
    let low = low.strip_suffix("-rs").unwrap_or(low);
    NATIVE.iter().find(|(n, _)| *n == low).map(|(_, svg)| *svg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_native_lookup_is_case_insensitive_and_suffix_tolerant() {
        assert!(native_svg("nfua-personalize").is_some());
        assert!(native_svg("NFUA-Personalize.desktop").is_some());
        assert!(native_svg("nfua-personalize-rs").is_some());
        assert!(native_svg("preferences-desktop-theme").is_none());
        assert!(native_svg("").is_none());
    }

    #[test]
    fn test_native_svgs_have_only_sharp_corners() {
        for (name, svg) in NATIVE {
            assert!(!svg.contains("rx=") && !svg.contains("ry="), "{name}: rounded rect");
            assert!(!svg.contains("<circle") && !svg.contains("<ellipse"), "{name}: curved shape");
            assert!(!svg.contains("<path"), "{name}: free paths may carry curves");
            assert!(!svg.contains("<image") && !svg.contains("href"), "{name}: external reference");
        }
    }
}
