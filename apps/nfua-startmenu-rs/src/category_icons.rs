//! Bundled NFUA OS 5.0 Titanium Neon Start Menu category vector icons.
//!
//! Embedded directly inside `nfua-startmenu-rs` (and therefore `nfua-shell-bin`) so every
//! installation renders cohesive, high-contrast 200% HiDPI category icons out of the box
//! ahead of legacy disk PNGs or generic XDG theme fallbacks.

/// Canonical Start Menu All Programs category names in visual review order.
#[cfg(test)]
pub const CANONICAL_CATEGORIES: &[&str] = &[
    "Development",
    "Games",
    "Graphics",
    "Internet",
    "Multimedia",
    "NFUA Administrative Tools",
    "NFUA System",
    "Office",
    "Settings",
    "System",
    "Utilities",
    "Lost & Found",
];

struct BundledCategorySvg {
    slug: &'static str,
    multi: &'static str,
    nfua: &'static str,
}

const BUNDLED: &[BundledCategorySvg] = &[
    BundledCategorySvg {
        slug: "development",
        multi: include_str!("../assets/category/development-multi.svg"),
        nfua: include_str!("../assets/category/development-nfua.svg"),
    },
    BundledCategorySvg {
        slug: "games",
        multi: include_str!("../assets/category/games-multi.svg"),
        nfua: include_str!("../assets/category/games-nfua.svg"),
    },
    BundledCategorySvg {
        slug: "graphics",
        multi: include_str!("../assets/category/graphics-multi.svg"),
        nfua: include_str!("../assets/category/graphics-nfua.svg"),
    },
    BundledCategorySvg {
        slug: "internet",
        multi: include_str!("../assets/category/internet-multi.svg"),
        nfua: include_str!("../assets/category/internet-nfua.svg"),
    },
    BundledCategorySvg {
        slug: "multimedia",
        multi: include_str!("../assets/category/multimedia-multi.svg"),
        nfua: include_str!("../assets/category/multimedia-nfua.svg"),
    },
    BundledCategorySvg {
        slug: "nfua-administrative-tools",
        multi: include_str!("../assets/category/nfua-administrative-tools-multi.svg"),
        nfua: include_str!("../assets/category/nfua-administrative-tools-nfua.svg"),
    },
    BundledCategorySvg {
        slug: "nfua-system",
        multi: include_str!("../assets/category/nfua-system-multi.svg"),
        nfua: include_str!("../assets/category/nfua-system-nfua.svg"),
    },
    BundledCategorySvg {
        slug: "office",
        multi: include_str!("../assets/category/office-multi.svg"),
        nfua: include_str!("../assets/category/office-nfua.svg"),
    },
    BundledCategorySvg {
        slug: "settings",
        multi: include_str!("../assets/category/settings-multi.svg"),
        nfua: include_str!("../assets/category/settings-nfua.svg"),
    },
    BundledCategorySvg {
        slug: "system",
        multi: include_str!("../assets/category/system-multi.svg"),
        nfua: include_str!("../assets/category/system-nfua.svg"),
    },
    BundledCategorySvg {
        slug: "utilities",
        multi: include_str!("../assets/category/utilities-multi.svg"),
        nfua: include_str!("../assets/category/utilities-nfua.svg"),
    },
    BundledCategorySvg {
        slug: "lost-and-found",
        multi: include_str!("../assets/category/lost-and-found-multi.svg"),
        nfua: include_str!("../assets/category/lost-and-found-nfua.svg"),
    },
    BundledCategorySvg {
        slug: "help",
        multi: include_str!("../assets/category/help-multi.svg"),
        nfua: include_str!("../assets/category/help-nfua.svg"),
    },
];

/// Return the embedded Titanium Neon SVG source for a normalized category `slug` and `colourway`.
pub fn bundled_category_icon_svg(slug: &str, colourway: &str) -> Option<&'static str> {
    let entry = BUNDLED.iter().find(|e| e.slug == slug)?;
    Some(match colourway.trim() {
        "nfua" => entry.nfua,
        _ => entry.multi,
    })
}
