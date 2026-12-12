//! NFUA OS shared UI kit for the Modern (**Titanium Neon**) design language.
//!
//! * [`palette`] — the canonical Titanium Neon surface ladder (Dark + Light) and a
//!   drop-in [`nfua_common_rs::modern_ui::ModernTokens`] builder that uses it.
//! * [`widgets`] — rounded pill inputs, buttons, tab pills, hover pills, scrollbar thumbs
//!   and cards drawn on a `ShmSurface`.
//! * [`shape`] — X11 SHAPE bounding masks for override-redirect popups, menus and flyouts
//!   so a non-composited X server never shows black corner triangles.
//! * [`watch`] — cheap live reload of the effective per-app `UiStyle` / theme.
//! * [`math_ui`] — analytical SDF squircles / circles, exact AA coverage, squircle SHAPE
//!   scanlines and the OKLCH perceptual colour engine (readable inks, hover / border tints).
//!
//! Classic (`UiStyle::Classic`) callers never reach any of the Modern paths: every helper
//! that takes a style returns the sharp rectangular result for Classic.
//!
//! Iron Rule #1: any NFUA 3x3 square-grid logo keeps strict 90° corners in every style;
//! nothing in this crate rounds it.

pub mod math_ui;
pub mod palette;
pub mod shape;
pub mod watch;
pub mod widgets;

pub use nfua_common_rs::modern_ui::ModernTokens;
pub use nfua_common_rs::theme::UiStyle;
pub use palette::{NeonSurfaces, Rgb};
