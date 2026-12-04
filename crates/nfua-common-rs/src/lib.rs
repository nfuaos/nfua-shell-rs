//! Shared core library for NFUA OS Rust shell daemons.
//!
//! Mirrors `nfua_common` contracts: XDG paths, atomic JSON config, shell theme &
//! font smoothing, Unix socket IPC + single-instance locking, CLI hooks
//! (`--status`, `--get`, `--set`, `--keys`, `--quit`), X11 helpers with RAII grab
//! guards, and fail-closed session lock detection.

pub mod assets;
pub mod cli;
pub mod clipboard;
pub mod config;
pub mod context_menu;
pub mod dialogs;
pub mod icon_loader;
pub mod inotify;
pub mod ipc;
pub mod lockwatch;
pub mod modern_ui;
pub mod paths;
pub mod protected;
pub mod scrollbar;
pub mod session;
pub mod shm_surface;
pub mod simd;
pub mod text;
pub mod theme;
pub mod wheel;
pub mod window_geom;
pub mod window_icon;
pub mod x11;
pub mod xcursor;
pub mod xdnd;
pub mod xkb;
