//! NFUA OS installer engine (`nfua-setup`).
//!
//! Public API for the wizard UI and the CLI:
//!
//! | module | what |
//! |---|---|
//! | [`probe`] | [`probe::probe_system`] -> [`probe::SystemProbe`] (disks, partitions, live medium, UEFI, GPU, RAM, screen) |
//! | [`plan`] | [`plan::InstallPlan`] + [`plan::validate_plan`] (strict safety blocks, summary steps) |
//! | [`shrink`] | [`shrink::shrink_plan`] (pure dual-boot shrink math, bounds, command preview) |
//! | [`runner`] | [`runner::run_install`] streaming [`runner::ProgressEvent`]s; dry run; mount guard |
//! | [`postinstall`] | pure generators of every file written into the new system |
//! | [`system`] | curated languages, time zones, keyboard layouts; name suggestions |
//! | [`gpu_warning`] | the live session's NVIDIA driver notice (pure decision over sysfs) |
//! | [`ui`] | the graphical wizard and the warning window |
//!
//! Typical wizard flow:
//!
//! ```no_run
//! use nfua_setup::{plan::*, probe, runner, system};
//! let probe = probe::probe_system().unwrap();
//! let disk = probe.target_disks().next().unwrap().path.clone();
//! let plan = InstallPlan {
//!     mode: TargetMode::EraseDisk { disk },
//!     account: AccountConfig {
//!         full_name: "Anna Smith".into(), username: "anna".into(), password: "pw".into(),
//!         hostname: system::suggest_hostname("anna"), autologin: false,
//!     },
//!     region: system::region_for_locale("uk_UA.UTF-8").unwrap(),
//!     locale_code: "uk".into(),
//!     install_lang_extras: false,
//!     uefi: probe.uefi,
//!     squashfs_path: probe.squashfs_path.clone().unwrap(),
//!     root_fs: RootFs::Btrfs,
//!     continue_on_shared_esp: true,
//!     oobe: OobeConfig { scale: Some(2.0), theme: "dark".into(), ..Default::default() },
//!     encrypt_luks2: false,
//!     luks_passphrase: String::new(),
//!     reboot: false,
//! };
//! let summary = validate_plan(&plan, &probe).expect("refused");
//! let (tx, rx) = std::sync::mpsc::channel();
//! let worker = std::thread::spawn(move || runner::run_install(&plan, &probe, true, tx));
//! for ev in rx { println!("{:5.1}% {}: {}", ev.percent, ev.stage, ev.detail); }
//! worker.join().unwrap().unwrap();
//! # let _ = summary;
//! ```

pub mod gpu_warning;
pub mod plan;
pub mod postinstall;
pub mod probe;
pub mod runner;
pub mod shrink;
pub mod squashfs;
pub mod stale_mounts;
pub mod system;
pub mod ui;

pub use plan::{
    passphrase_strength, validate_luks_passphrase, validate_plan, AccountConfig, InstallMode, InstallPlan,
    MonitorMode, OobeConfig, PassphraseStrength, PlanSummaryStep, RegionConfig, RootFs, TargetMode,
};
pub use probe::{probe_system, DiskInfo, PartInfo, SystemProbe};
pub use runner::{run_install, run_install_with, ProgressEvent, RunOptions, RunReport, STAGES};
pub use shrink::{shrink_bounds, shrink_plan, shrink_plan_exact, ShrinkBounds, ShrinkFs, ShrinkPlan, ShrinkPreset};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(test)]
pub(crate) mod testutil {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, Ordering};

    static N: AtomicU32 = AtomicU32::new(0);

    /// A temporary folder removed on drop.
    pub struct TempDir(PathBuf);

    impl TempDir {
        pub fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!(
                "nfua-setup-test-{tag}-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::SeqCst)
            ));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            TempDir(p)
        }

        pub fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}
