//! `nfua-filedialog-rs`: Native Rust `xdg-desktop-portal` FileChooser backend & standalone
//! Open / Save As / Select Folder dialog (1:1 visual & behavioral parity with `nfua-filedialog`).
//!
//! Zero GTK/Qt: pure `x11rb` MIT-SHM + hand-hinted FreeType Arial + real PNG/SVG icons +
//! native `zbus` `org.freedesktop.impl.portal.FileChooser` v4 backend + 30-min idle auto-exit.

mod fdcore;
mod file_jobs;
mod fs_data;
mod placement;
mod portal;
mod ui;
mod wake;

use std::env;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use fdcore::{
    bus_name, config_file, key_table, path_to_uri, sanitize_entry_name, DialogMode, DialogRequest,
    FileFilter, APP_NAME,
};
use nfua_common_rs::cli;
use nfua_common_rs::i18n;
use nfua_common_rs::ipc::{self, AskResult};
use serde_json::json;
use ui::{run_chooser_ui, RunOptions};

fn print_help() {
    println!(
        "nfua-filedialog-rs — Native xdg-desktop-portal FileChooser & standalone file dialog\n\n\
         Daemon / Portal:\n  \
           --serve | --portal           Run org.freedesktop.impl.portal.FileChooser v4 backend\n  \
           --status                     JSON status (running, pid, dialogs, settings)\n  \
           --get KEY | --set KEY VAL    Read or write idle_minutes, view, save_collapsed\n  \
           --keys [--json]              List supported settings keys\n  \
           --quit                       Ask the running backend to cancel dialogs and quit\n  \
           --try open|save|folder|multi Ask org.freedesktop.portal.FileChooser for a dialog and print JSON\n\n\
         Standalone Dialog:\n  \
           --open | --save | --folder   Choose dialog mode (default: --open)\n  \
           --multi                      Allow selecting multiple files (Open mode)\n  \
           --dir DIR                    Initial folder\n  \
           --name FILE                  Initial file name (Save mode)\n  \
           --title TITLE                Custom window title\n  \
           --accept-label LABEL         Custom primary button label\n  \
           --filter SPEC                Repeatable filter (\"Text Documents|*.txt;*.md\")\n  \
           --theme dark|light           Override theme mode\n  \
           --shot PNG                   Render one 200% HiDPI frame to PNG and exit\n  \
           --test-sock PATH             Remote test/benchmark Unix control socket\n  \
           --print-json                 Print JSON result instead of plain paths"
    );
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    __nfua_orig_main();
    std::process::ExitCode::SUCCESS
}

fn __nfua_orig_main() {
    wake::install_signals();
    let _ = i18n::reload_active_locale();
    let args: Vec<String> = env::args().skip(1).collect();

    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("nfua-filedialog-rs 0.2.0");
        return;
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        print_help();
        return;
    }

    // Bus-scoped: a CLI call on a private test bus talks to that bus's instance only.
    let sock = fdcore::scoped_socket_path();
    let cfg = config_file();
    let keys = key_table();

    if args == ["--quit"] {
        match ipc::ask(&sock, "QUIT", Duration::from_millis(2500)) {
            AskResult::Reply(r) if r.starts_with("OK") => std::process::exit(cli::OK),
            AskResult::Reply(_) => std::process::exit(cli::REFUSED),
            AskResult::NoServer => {
                println!("{APP_NAME}: not running");
                std::process::exit(cli::OK);
            }
            AskResult::NoReply => {
                eprintln!("{APP_NAME}: backend did not reply to QUIT");
                std::process::exit(cli::REFUSED);
            }
        }
    }

    // Standard NFUA OS --status / --get / --set / --keys hooks
    if let Some(code) = cli::run_hooks(
        &args,
        APP_NAME,
        &keys,
        Some(sock.as_path()),
        &cfg,
        true,
        || {
            let mut m = serde_json::Map::new();
            m.insert("dialogs".into(), json!([]));
            m.insert("bus_name".into(), json!(bus_name()));
            m.insert("version".into(), json!(fdcore::PORTAL_VERSION));
            m
        },
        || ipc::lock_pid_at(&fdcore::scoped_lock_path()),
        &mut std::io::stdout(),
        &mut std::io::stderr(),
    ) {
        std::process::exit(code);
    }

    // Portal self-test (`--try open|save|folder|multi`)
    if args.first().map(String::as_str) == Some("--try") {
        if args.len() != 2 {
            eprintln!("{APP_NAME}: --try requires one of: open|save|folder|multi");
            std::process::exit(cli::USAGE);
        }
        std::process::exit(portal::run_try_dialog(&args[1]));
    }

    // Portal backend mode (--serve matches Python run.py 1:1; --portal kept for compat)
    if args.iter().any(|a| a == "--serve" || a == "--portal") {
        let stop = Arc::new(AtomicBool::new(false));
        std::process::exit(portal::run_portal_daemon(stop));
    }

    // Standalone CLI dialog mode
    let mode = if args.iter().any(|a| a == "--save") {
        DialogMode::Save
    } else if args.iter().any(|a| a == "--folder") {
        DialogMode::Folder
    } else {
        DialogMode::Open
    };

    let mut req = DialogRequest::new(mode);
    req.multiple = mode == DialogMode::Open && args.iter().any(|a| a == "--multi");

    let mut theme_override: Option<bool> = None;
    let mut shot: Option<PathBuf> = None;
    let mut test_sock: Option<PathBuf> = None;
    let mut print_json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--open" | "--save" | "--folder" | "--multi" => {}
            "--print-json" => print_json = true,
            "--dir" => {
                if let Some(v) = args.get(i + 1) {
                    req.current_folder = Some(PathBuf::from(v));
                    i += 1;
                }
            }
            "--name" => {
                if let Some(v) = args.get(i + 1) {
                    req.current_name = sanitize_entry_name(v);
                    i += 1;
                }
            }
            "--title" => {
                if let Some(v) = args.get(i + 1) {
                    req.title = v.clone();
                    i += 1;
                }
            }
            "--accept-label" => {
                if let Some(v) = args.get(i + 1) {
                    req.accept_label = v.clone();
                    i += 1;
                }
            }
            "--filter" => {
                if let Some(v) = args.get(i + 1) {
                    req.filters.push(FileFilter::from_cli_spec(v));
                    i += 1;
                }
            }
            "--theme" => {
                if let Some(v) = args.get(i + 1) {
                    theme_override = match v.to_ascii_lowercase().as_str() {
                        "light" => Some(true),
                        "dark" => Some(false),
                        _ => None,
                    };
                    i += 1;
                }
            }
            "--shot" => {
                if let Some(v) = args.get(i + 1) {
                    shot = Some(PathBuf::from(v));
                    i += 1;
                }
            }
            "--test-sock" => {
                if let Some(v) = args.get(i + 1) {
                    test_sock = Some(PathBuf::from(v));
                    i += 1;
                }
            }
            other => {
                eprintln!("{APP_NAME}: unknown argument '{other}' (try --help)");
                std::process::exit(cli::USAGE);
            }
        }
        i += 1;
    }

    // Default "All Files" filter in Open/Save standalone if user passed none?
    // Match chooser.py: Open with no filters hides the inline filter combo; Save shows disabled "All files (*.*)".
    // SIGTERM / SIGINT reach the dialog loop through `wake::signal_fd()` (no watcher thread).
    let res = run_chooser_ui(
        req,
        RunOptions {
            theme_override,
            shot: shot.clone(),
            test_sock,
            cancel_flag: None,
            stop_flag: None,
            cancel_wake: None,
        },
    );

    if shot.is_some() {
        std::process::exit(0);
    }

    if res.code == 0 {
        if print_json {
            let paths_s: Vec<String> = res
                .paths
                .iter()
                .map(|p| p.display().to_string())
                .collect();
            let uris: Vec<String> = res.paths.iter().map(|p| path_to_uri(p)).collect();
            println!(
                "{}",
                json!({
                    "code": 0,
                    "paths": paths_s,
                    "uris": uris,
                })
            );
        } else {
            for p in &res.paths {
                println!("{}", p.display());
            }
        }
        let _ = std::io::Write::flush(&mut std::io::stdout());
        file_jobs::wait_for_all();
        std::process::exit(0);
    }
    file_jobs::wait_for_all();
    std::process::exit(res.code as i32);
}

#[cfg(test)]
pub(crate) struct TestLocaleGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
    prev_code: String,
    prev_env: Option<std::ffi::OsString>,
}

#[cfg(test)]
impl Drop for TestLocaleGuard {
    fn drop(&mut self) {
        match &self.prev_env {
            Some(v) => env::set_var("NFUA_LOCALE_FILE", v),
            None => env::remove_var("NFUA_LOCALE_FILE"),
        }
        let _ = i18n::set_active_locale(&self.prev_code);
    }
}

#[cfg(test)]
pub(crate) fn test_locale_guard(code: &str) -> TestLocaleGuard {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let lock = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let prev_code = i18n::active_locale();
    let prev_env = env::var_os("NFUA_LOCALE_FILE");
    let _ = i18n::set_active_locale(code);
    TestLocaleGuard {
        _lock: lock,
        prev_code,
        prev_env,
    }
}
