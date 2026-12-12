//! NFUA Archive: standalone archive viewer (`nfua-archive <archive>`).
//!
//! Browse an archive like a folder (tree on the left, files on the right), search the current
//! folder by typing, and extract all, extract to a folder, test or show details. Member names
//! that would leave the destination are left out and counted in the status bar.

pub mod layout;
pub mod model;
mod ui;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use nfua_archive_core::client::ListError;
use nfua_archive_core::JobControl;
use nfua_common_rs::i18n;
use nfua_explorer_rs::archive_job;

/// The whole archive as text (one member per line, then the status line), without X. The
/// archive is read by the sandboxed worker.
pub fn run_headless_list(path: &Path, password: Option<&[u8]>) -> Result<String, ListError> {
    let listing = archive_job::list(path, password, &JobControl::new())?;
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(listing.declared.packed);
    Ok(model::headless_text(&model::Tree::build(&listing, &name, size)))
}

/// The archive argument as an absolute path, a relative one taken from the current folder.
/// Only the folder is looked up: the archive itself is neither opened nor resolved (a symlink
/// keeps its own name in the title), and `.` / `..` are left to the kernel.
pub fn resolve_arg(arg: &Path) -> std::io::Result<PathBuf> {
    if arg.as_os_str().is_empty() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "empty path"));
    }
    std::path::absolute(arg)
}

fn usage() -> ExitCode {
    eprintln!("usage: nfua-archive <archive>\n       nfua-archive --list <archive>");
    ExitCode::from(2)
}

pub fn __nfua_applet_main() -> ExitCode {
    if std::env::args().nth(1).as_deref() == Some(nfua_archive_core::client::WORKER_FLAG) {
        return nfua_arcworker_rs::__nfua_applet_main();
    }
    i18n::reload_active_locale();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        let _ = usage();
        return ExitCode::SUCCESS;
    }
    let list_only = args.iter().any(|a| a == "--list");
    let Some(arg) = args.iter().find(|a| !a.starts_with("--")).map(PathBuf::from) else {
        return usage();
    };
    // The worker takes absolute paths only: `nfua-archive --list a.zip` means `$PWD/a.zip`.
    let path = match resolve_arg(&arg) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("nfua-archive: {}: {e}", arg.display());
            return ExitCode::FAILURE;
        }
    };
    if list_only {
        return match run_headless_list(&path, None) {
            Ok(t) => {
                print!("{t}");
                ExitCode::SUCCESS
            }
            Err(ListError::WrongPassword) => {
                eprintln!("nfua-archive: {}: this archive is protected with a password", path.display());
                ExitCode::from(3)
            }
            Err(e) => {
                eprintln!("nfua-archive: {}: {}", path.display(), model::localize_error(&e.to_string()));
                ExitCode::FAILURE
            }
        };
    }
    if !path.is_file() {
        eprintln!("nfua-archive: {}: no such file", path.display());
        return ExitCode::FAILURE;
    }
    let Some(mut text) = ui::text_engine() else {
        eprintln!("nfua-archive: no usable font");
        return ExitCode::FAILURE;
    };
    match ui::Viewer::open(&path, &mut text) {
        Ok(v) => ExitCode::from(v.run(&mut text) as u8),
        Err(e) => {
            eprintln!("nfua-archive: {e}");
            ExitCode::FAILURE
        }
    }
}
