//! The graphical install wizard (X11, HiDPI), built on the engine's public API
//! ([`crate::probe::probe_system`], [`crate::plan::validate_plan`],
//! [`crate::runner::run_install_with`]) and the shared NFUA drawing stack (`ShmSurface`,
//! `TextEngine`, `detect_scale_strict`).
//!
//! | module | what |
//! |---|---|
//! | [`state`] | the model of the six pages: choices, "Next" rules, the plan, install progress |
//! | [`pages`] | drawing of the step rail, the pages and the footer; click / scroll regions |
//! | [`paint`] | palette (dark / light) and primitives in logical pixels |
//! | [`diskmgmt`] | "Edit partitions…": the partition editor started in the live user's session |
//! | [`display`] | live monitors (RandR) and the recommended scale |
//! | [`keys`] | keymap with every layout group, editing keys |
//! | `app` | the window and its event loop; the install runs on a worker thread |
//! | `shots` | `--screenshot-steps`: every page into PNG files |
//! | [`warning`] | the installer's warning window (`--warning`, `--check-nvidia-warning`) |

mod app;
pub mod diskmgmt;
pub mod display;
pub mod keys;
pub mod pages;
pub mod paint;
mod shots;
pub mod state;
pub mod warning;

/// The shared NFUA shell library and the X11 bindings the wizard uses.
pub use nfua_common_rs as common;
pub use x11rb;

/// How the wizard runs.
#[derive(Debug, Clone, Default)]
pub struct WizardOptions {
    /// A saved probe instead of this computer's disks (demo; dry runs only).
    pub probe: Option<crate::probe::SystemProbe>,
    /// Walk the install without writing anything.
    pub dry_run: bool,
    /// Render every page into this folder and exit.
    pub screenshot_dir: Option<std::path::PathBuf>,
}

/// Run the wizard on this computer. Returns the process exit code.
pub fn run_wizard() -> Result<i32, String> {
    run_wizard_with(WizardOptions::default())
}

pub fn run_wizard_with(opts: WizardOptions) -> Result<i32, String> {
    match &opts.screenshot_dir {
        Some(dir) => shots::capture(&opts, dir),
        None => app::run(opts),
    }
}
