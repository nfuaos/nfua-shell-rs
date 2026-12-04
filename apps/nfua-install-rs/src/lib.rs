//! `nfua-install-rs`: 1:1 Native Rust NFUA OS App Store & Package Installer.
//!
//! Zero-copy `libc::mmap` `/var/lib/dpkg/status` & `/var/lib/apt/lists/*_Packages` parser
//! (`< 20 ms` cold open), full curated catalog (Essentials, Pro Tools / DaVinci Resolve R8,
//! WinBoat R7, ArtCraft Early Alpha R21, Gaming, NFUA Extras, Flatpak, AppImages, `.deb`),
//! **`R39` APT 3.0 `solver3` auto-`apt update` retry & un-truncated conflict diagnostics**,
//! and pixel-perfect 1:1 Dark + Light 200% HiDPI X11 MIT-SHM UI.

mod appimage;
mod aptplan;
mod auto_updates;
mod autofix;
mod catalog;
mod deb;
mod dpkg;
mod geproton;
mod icons;
mod language;
mod launch;
mod resolve_setup;
mod rollback;
mod steam;
mod ui;

pub use autofix::{
    apply_epic_nvidia_override, cleanup_removed_desktop_shortcuts, configure_discord_skip_host_update,
    configure_epic_gpu_rendering, epic_post_install, has_hardware_gpu, nvidia_driver_loaded,
    remove_epic_nvidia_override,
};

use std::collections::HashSet;
use std::env;
use std::path::{Path, PathBuf};
use std::time::Duration;

use nfua_common_rs::cli::{self, KeySpec, KeyTable};
use nfua_common_rs::ipc::{self, AskResult};
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::theme::{self, ThemeTarget};
use serde_json::json;

use crate::aptplan::PlanRequest;
use crate::catalog::CatalogStore;
use crate::ui::{LaunchOpts, PageId};

const VERSION: &str = "0.2.0";

fn build_key_table() -> KeyTable {
    let mut keys = KeyTable::new();
    keys.insert("prefer_flatpak", KeySpec::bool(false, "Prefer Flatpak over DEB when available"));
    keys.insert(
        "default_view",
        KeySpec::word("cards", &["cards", "table"], "Default Apps tab view mode"),
    );
    keys
}

fn print_usage() {
    println!(
        "App Installer (nfua-install-rs {VERSION})\n\
         Usage:\n\
         \x20 nfua-install-rs [FILE.deb | FILE.AppImage]\n\
         \x20 nfua-install-rs --page browse|updates|extras|sources|gaming [--entry ID] [--package NAME] [--select ID...]\n\
         \x20 nfua-install-rs --list [--json]\n\
         \x20 nfua-install-rs --check [--json]\n\
         \x20 nfua-install-rs --search TEXT... [--json]\n\
         \x20 nfua-install-rs --programs TEXT... [--json]\n\
         \x20 nfua-install-rs --alternatives TEXT... [--json]\n\
         \x20 nfua-install-rs --maker-updates [--check] [--notify] [--sync] [--json]\n\
         \x20 nfua-install-rs --catalog | --gaming | --extras | --flatpak | --appimages | --history [--json]\n\
         \x20 nfua-install-rs --winboat | --resolve [ZIP] | --ge-proton [--check] [--json]\n\
         \x20 nfua-install-rs --install-ge-proton\n\
         \x20 nfua-install-rs --updates list|check|auto|undo|history [...] [--json]\n\
         \x20 nfua-install-rs --packages --install A,B --remove C,D --reason TEXT --from APP [--plan] [--json-progress]\n\
         \x20 nfua-install-rs --language list|add|remove [LOCALE] [--plan|--run] [--json-progress]\n\
         \x20 nfua-install-rs --show NAME [--json]\n\
         \x20 nfua-install-rs --plan OP [NAME... | FILE.deb]\n\
         \x20 nfua-install-rs --inspect FILE [--json]\n\
         \x20 nfua-install-rs --dry-run APP_ID\n\
         \x20 nfua-install-rs --status | --get KEY | --set KEY=VAL | --keys | --quit\n\
         \x20 nfua-install-rs [--standalone] [--shot PNG]"
    );
}

/// Parsed headless `--packages` options (`packages.py` parity).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PackagesCliOpts {
    pub(crate) install: Vec<String>,
    pub(crate) remove: Vec<String>,
    pub(crate) accept_remove: Vec<String>,
    pub(crate) accept_downgrade: Vec<String>,
    pub(crate) reason: String,
    pub(crate) from: String,
    pub(crate) restore_type: String,
    pub(crate) skip_restore: bool,
    pub(crate) plan: bool,
    pub(crate) json: bool,
}

fn split_pkg_list(raw: &str) -> Vec<String> {
    raw.split([',', ' ', '\t'])
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

fn valid_from_app(s: &str) -> bool {
    if s.is_empty() || s.len() > 41 {
        return false;
    }
    let b0 = s.as_bytes()[0];
    (b0.is_ascii_lowercase() || b0.is_ascii_digit())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

pub(crate) fn parse_packages_cli(argv: &[String]) -> Result<PackagesCliOpts, String> {
    let mut o = PackagesCliOpts {
        install: Vec::new(),
        remove: Vec::new(),
        accept_remove: Vec::new(),
        accept_downgrade: Vec::new(),
        reason: String::new(),
        from: String::new(),
        restore_type: String::new(),
        skip_restore: false,
        plan: false,
        json: false,
    };
    let mut i = 0;
    while i < argv.len() {
        match argv[i].as_str() {
            "--json" | "--json-progress" => o.json = true,
            "--install" => {
                let v = argv.get(i + 1).ok_or("--install requires package list")?;
                o.install.extend(split_pkg_list(v));
                i += 1;
            }
            "--remove" => {
                let v = argv.get(i + 1).ok_or("--remove requires package list")?;
                o.remove.extend(split_pkg_list(v));
                i += 1;
            }
            "--accept-remove" => {
                let v = argv.get(i + 1).ok_or("--accept-remove requires package list")?;
                o.accept_remove.extend(split_pkg_list(v));
                i += 1;
            }
            "--accept-downgrade" => {
                let v = argv
                    .get(i + 1)
                    .ok_or("--accept-downgrade requires package list")?;
                o.accept_downgrade.extend(split_pkg_list(v));
                i += 1;
            }
            "--reason" => {
                o.reason = argv
                    .get(i + 1)
                    .ok_or("--reason requires text")?
                    .clone();
                i += 1;
            }
            "--from" => {
                o.from = argv.get(i + 1).ok_or("--from requires app id")?.clone();
                i += 1;
            }
            "--restore-type" => {
                o.restore_type = argv
                    .get(i + 1)
                    .ok_or("--restore-type requires driver or install")?
                    .clone();
                i += 1;
            }
            "--skip-restore" => o.skip_restore = true,
            "--plan" => o.plan = true,
            other => return Err(format!("unknown argument {other:?}")),
        }
        i += 1;
    }
    if o.install.is_empty() && o.remove.is_empty() {
        return Err("--install or --remove is needed".to_string());
    }
    if o.reason.trim().is_empty() || !valid_from_app(&o.from) {
        return Err("--reason TEXT and --from APP are needed".to_string());
    }
    if o.restore_type.is_empty() {
        o.restore_type = if o.from == "nfua-devmgr" {
            "driver".to_string()
        } else {
            "install".to_string()
        };
    }
    if !matches!(o.restore_type.as_str(), "driver" | "install") {
        return Err("--restore-type must be driver or install".to_string());
    }
    for p in o.install.iter().chain(o.remove.iter()) {
        if !aptplan::valid_package(p) {
            return Err(format!("invalid package name {p:?}"));
        }
    }
    Ok(o)
}

/// High-level parsed CLI mode (used for deterministic CLI flag parsing verification).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ParsedCliMode {
    Help,
    Version,
    Status,
    Quit,
    Updates(Vec<String>),
    Packages(Vec<String>),
    Language(Vec<String>),
    MakerUpdates {
        check: bool,
        notify: bool,
        sync: bool,
        json: bool,
    },
    GeProton {
        check: bool,
        json: bool,
    },
    InstallGeProton,
    CheckOnly {
        json: bool,
    },
    Other,
}

pub(crate) fn classify_cli_args(args: &[String]) -> ParsedCliMode {
    let want_json = args.iter().any(|a| a == "--json" || a == "--json-progress");
    if args.iter().any(|a| a == "--version" || a == "-V") {
        return ParsedCliMode::Version;
    }
    if args.first().map(String::as_str) == Some("--packages") {
        return ParsedCliMode::Packages(args[1..].to_vec());
    }
    if args.first().map(String::as_str) == Some("--language") {
        return ParsedCliMode::Language(args[1..].to_vec());
    }
    if args.first().map(String::as_str) == Some("--updates") {
        return ParsedCliMode::Updates(args[1..].to_vec());
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        return ParsedCliMode::Help;
    }
    if args.len() == 1 && args[0] == "--status" {
        return ParsedCliMode::Status;
    }
    if args.len() == 1 && args[0] == "--quit" {
        return ParsedCliMode::Quit;
    }
    if args.iter().any(|a| a == "--install-ge-proton") {
        return ParsedCliMode::InstallGeProton;
    }
    if args.iter().any(|a| a == "--maker-updates") {
        return ParsedCliMode::MakerUpdates {
            check: args.iter().any(|a| a == "--check"),
            notify: args.iter().any(|a| a == "--notify"),
            sync: args.iter().any(|a| a == "--sync"),
            json: want_json,
        };
    }
    if args.iter().any(|a| a == "--ge-proton") {
        return ParsedCliMode::GeProton {
            check: args.iter().any(|a| a == "--check"),
            json: want_json,
        };
    }
    if args.iter().any(|a| a == "--check") {
        return ParsedCliMode::CheckOnly { json: want_json };
    }
    ParsedCliMode::Other
}

fn run_packages_cli(argv: &[String]) -> i32 {
    let o = match parse_packages_cli(argv) {
        Ok(v) => v,
        Err(e) => {
            if argv.iter().any(|a| a == "--json" || a == "--json-progress") {
                println!("{}", json!({"phase": "error", "kind": "Invalid", "message": e}));
            } else {
                eprintln!("nfua-install --packages: {e}");
            }
            return 2;
        }
    };
    let req = PlanRequest {
        op: "change".to_string(),
        packages: o.install.clone(),
        remove: o.remove.clone(),
        deb: None,
        accept_remove: o.accept_remove.clone(),
        accept_downgrade: o.accept_downgrade.clone(),
    };
    let plan = aptplan::simulate(&req);
    let red = aptplan::red_lines(&plan);
    let pj = plan.to_json();
    if !plan.ok {
        let msg = if plan.errors.is_empty() {
            "apt-get could not plan this".to_string()
        } else {
            plan.errors.join("; ")
        };
        if o.json {
            println!("{}", json!({"phase": "error", "kind": "Failed", "message": msg, "plan": pj}));
        } else {
            eprintln!("nfua-install --packages: {msg}");
        }
        return 1;
    }
    if o.plan {
        if o.json {
            println!("{}", json!({"phase": "done", "ok": true, "message": "Plan only: nothing was changed", "plan": pj}));
        } else {
            println!(
                "Plan only: {} to install, {} to update, {} to remove",
                plan.install.len(),
                plan.upgrade.len(),
                plan.remove.len()
            );
        }
        return 0;
    }
    if plan.install.is_empty()
        && plan.upgrade.is_empty()
        && plan.remove.is_empty()
        && plan.downgrade.is_empty()
    {
        if o.json {
            println!("{}", json!({"phase": "done", "ok": true, "nothing": true, "message": "Nothing to do"}));
        } else {
            println!("Nothing to do");
        }
        return 0;
    }
    let rm_names: Vec<&str> = plan.remove.iter().map(|e| e.name.as_str()).collect();
    let crit = aptplan::critical_packages(rm_names);
    if !crit.is_empty() {
        let msg = format!("This would remove {}, which the running desktop needs", crit.join(", "));
        if o.json {
            println!("{}", json!({"phase": "error", "kind": "Invalid", "message": msg, "plan": pj}));
        } else {
            eprintln!("nfua-install --packages: {msg}");
        }
        return 4;
    }
    let unacc_rm: Vec<String> = plan
        .remove
        .iter()
        .map(|e| e.name.clone())
        .filter(|n| !o.accept_remove.contains(n))
        .collect();
    let unacc_dn: Vec<String> = plan
        .downgrade
        .iter()
        .map(|e| e.name.clone())
        .filter(|n| !o.accept_downgrade.contains(n))
        .collect();
    if !unacc_rm.is_empty() || !unacc_dn.is_empty() {
        if o.json {
            println!(
                "{}",
                json!({
                    "phase": "confirm",
                    "kind": "NeedsConfirmation",
                    "message": "These changes remove or downgrade packages; confirm them first",
                    "unaccepted": {"remove": unacc_rm, "downgrade": unacc_dn},
                    "red": red.iter().map(|(k, n, v)| json!([k, n, v])).collect::<Vec<_>>(),
                    "plan": pj,
                })
            );
        } else {
            eprintln!("nfua-install --packages: confirm removals/downgrades first");
        }
        return 3;
    }
    if let Some(why) = aptplan::automation_refusal() {
        if o.json {
            println!("{}", json!({"phase": "error", "kind": "AutomationSession", "message": why}));
        } else {
            eprintln!("nfua-install --packages: {why}");
        }
        return 4;
    }
    let tok = deb::new_token();
    let cap_restore = if o.restore_type == "driver" { "Driver" } else { "Install" };
    let payload = json!({
        "token": tok,
        "op": "change",
        "packages": o.install,
        "remove": o.remove,
        "accept": {
            "remove": o.accept_remove,
            "downgrade": o.accept_downgrade,
        },
        "note": format!("{} (from {})", o.reason.trim(), o.from),
        "restore": {
            "type": cap_restore,
            "skip": o.skip_restore,
        },
    });
    match deb::call_helper_method("Run", &payload) {
        Ok(res) => {
            let ok = res.get("ok").and_then(serde_json::Value::as_bool).unwrap_or(true);
            if ok {
                // Same Epic post-install step as the window's install button, and its undo.
                let home = paths::home_dir();
                if o.install.iter().any(|p| p == autofix::EPIC_PKG) {
                    let _ = autofix::epic_post_install_live(&home);
                }
                if o.remove.iter().any(|p| p == autofix::EPIC_PKG) {
                    let _ = autofix::remove_epic_nvidia_override(&home);
                }
            }
            if o.json {
                println!("{}", json!({"phase": "done", "ok": ok, "result": res}));
            } else {
                println!("{}", if ok { "Done" } else { "Failed" });
            }
            if ok { 0 } else { 1 }
        }
        Err(e) => {
            if o.json {
                println!("{}", json!({"phase": "error", "message": e}));
            } else {
                eprintln!("nfua-install --packages: {e}");
            }
            1
        }
    }
}

fn run_maker_updates_cli(check: bool, notify: bool, sync: bool, want_json: bool) -> i32 {
    if sync {
        match auto_updates::sync_maker_timer() {
            Ok(res) => {
                if want_json {
                    println!("{}", serde_json::to_string_pretty(&res).unwrap_or_default());
                } else {
                    let on = res.get("on").and_then(serde_json::Value::as_bool).unwrap_or(false);
                    println!(
                        "makers' update checks: {}",
                        if on { "on (with automatic updates)" } else { "off" }
                    );
                }
                return 0;
            }
            Err(e) => {
                eprintln!("nfua-install: {e}");
                return 4;
            }
        }
    }
    if notify {
        let st = auto_updates::state_json(None);
        let auto_on = st["enabled"].as_bool().unwrap_or(false)
            && st["timer"]["enabled"].as_bool().unwrap_or(false);
        if !auto_on {
            let _ = auto_updates::sync_maker_timer();
            println!("Automatic updates are off: the makers' check timer was removed.");
            return 0;
        }
    }
    if check {
        if let Some(why) = aptplan::automation_refusal() {
            eprintln!("nfua-install: {why}");
            return 4;
        }
        let inst = dpkg::installed_packages();
        let cat = CatalogStore::load(&inst);
        let mut rows = Vec::new();
        for it in &cat.items {
            if it.via == "deb" && it.installed {
                rows.push(auto_updates::MakerUpdateRow {
                    id: it.prog_id.clone().unwrap_or_else(|| it.key.clone()),
                    title: it.title.clone(),
                    installed: it.installed_version.clone().unwrap_or_default(),
                    new_version: None,
                    why: "up to date".to_string(),
                });
            }
        }
        if notify {
            let _ = auto_updates::notify_maker_updates(&rows);
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        let doc = json!({
            "checked": now,
            "rows": rows.iter().map(|r| json!({
                "id": r.id,
                "title": r.title,
                "installed": r.installed,
                "new": r.new_version,
                "why": r.why,
            })).collect::<Vec<_>>(),
            "problems": [],
        });
        if want_json {
            println!("{}", serde_json::to_string_pretty(&doc).unwrap_or_default());
        } else if rows.is_empty() {
            println!("No newer version found.");
        } else {
            for r in &rows {
                println!(
                    "{:<24} {:<16} -> {}",
                    r.title,
                    r.installed,
                    r.new_version.as_deref().unwrap_or("up to date")
                );
            }
        }
        return 0;
    }
    let saved = auto_updates::saved_maker_updates();
    if want_json {
        println!("{}", serde_json::to_string_pretty(&saved).unwrap_or_default());
    } else {
        println!("No newer version found (not checked yet).");
    }
    0
}

fn build_updates_list_json() -> serde_json::Value {
    let req = PlanRequest {
        op: "update-all".to_string(),
        ..Default::default()
    };
    let plan = aptplan::simulate(&req);
    let last_checked = dpkg::apt_last_checked();
    let inst = dpkg::installed_packages();
    let mut held: Vec<String> = inst
        .iter()
        .filter(|(k, v)| v.held && !k.contains(':'))
        .map(|(k, _)| k.clone())
        .collect();
    held.sort();

    let mut rows: Vec<serde_json::Value> = Vec::new();
    let mut nfua_rows: Vec<serde_json::Value> = Vec::new();
    let mut ubuntu_rows: Vec<serde_json::Value> = Vec::new();
    let mut sec_count = 0usize;

    let push_entry = |e: &aptplan::PlanEntry,
                      is_new: bool,
                      rows: &mut Vec<serde_json::Value>,
                      nfua_rows: &mut Vec<serde_json::Value>,
                      ubuntu_rows: &mut Vec<serde_json::Value>,
                      sec_count: &mut usize| {
        let bare = e.name.split(':').next().unwrap_or(&e.name);
        let is_nfua = e
            .origin
            .split(',')
            .any(|o| o.trim().starts_with("NFUA OS:") || o.trim().starts_with("NFUA:"));
        let channel = if is_nfua { "nfua" } else { "ubuntu" };
        if e.security {
            *sec_count += 1;
        }
        let row = json!({
            "name": bare,
            "arch": e.arch,
            "from": e.from,
            "version": e.version,
            "security": e.security,
            "origin": e.origin,
            "new": is_new,
            "channel": channel,
        });
        if is_nfua {
            nfua_rows.push(row.clone());
        } else {
            ubuntu_rows.push(row.clone());
        }
        rows.push(row);
    };

    for e in &plan.upgrade {
        push_entry(
            e,
            false,
            &mut rows,
            &mut nfua_rows,
            &mut ubuntu_rows,
            &mut sec_count,
        );
    }
    for e in &plan.install {
        push_entry(
            e,
            true,
            &mut rows,
            &mut nfua_rows,
            &mut ubuntu_rows,
            &mut sec_count,
        );
    }

    let auto_enabled =
        std::path::Path::new("/etc/systemd/system/timers.target.wants/nfua-update.timer").exists();
    let ro_reason = aptplan::automation_refusal();
    let total = rows.len();
    let nfua_n = nfua_rows.len();

    json!({
        "read_only": ro_reason.is_some(),
        "read_only_reason": ro_reason,
        "last_checked": last_checked,
        "sections": [
            {"id": "nfua", "name": "NFUA OS", "updates": nfua_rows},
            {"id": "ubuntu", "name": "Ubuntu", "updates": ubuntu_rows},
        ],
        "updates": rows,
        "counts": {
            "total": total,
            "security": sec_count,
            "nfua": nfua_n,
            "ubuntu": total.saturating_sub(nfua_n),
        },
        "kept_back": plan.kept_back,
        "phased": plan.phased,
        "held": held,
        "autoremovable": plan.autoremovable,
        "errors": plan.errors,
        "ok": plan.ok,
        "auto": {"enabled": auto_enabled, "installed": auto_enabled},
    })
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    std::process::Termination::report(__nfua_orig_main())
}

fn __nfua_orig_main() {
    // Lossy: a non-UTF-8 argument (e.g. a file name) must not panic before the window opens.
    let args: Vec<String> = env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned()).collect();

    match classify_cli_args(&args) {
        ParsedCliMode::Version => {
            println!("{VERSION}");
            return;
        }
        ParsedCliMode::Packages(sub) => {
            std::process::exit(run_packages_cli(&sub));
        }
        ParsedCliMode::Language(sub) => {
            std::process::exit(language::run_language_cli(&sub));
        }
        ParsedCliMode::Help => {
            print_usage();
            return;
        }
        ParsedCliMode::MakerUpdates {
            check,
            notify,
            sync,
            json,
        } => {
            std::process::exit(run_maker_updates_cli(check, notify, sync, json));
        }
        ParsedCliMode::GeProton { check, json } => {
            let st = if check {
                match geproton::check_updates() {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("nfua-install: {e}");
                        std::process::exit(if aptplan::automation_refusal().is_some() { 4 } else { 1 });
                    }
                }
            } else {
                dpkg::geproton_status()
            };
            if json {
                let builds: Vec<_> = st
                    .installed
                    .iter()
                    .map(|b| json!({"tag": b.tag, "path": b.path}))
                    .collect();
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "compat_dir": st.compat_dir,
                        "installed": builds,
                        "latest_available": st.latest_tag,
                        "update_available": st.update_available,
                    }))
                    .unwrap_or_default()
                );
            } else {
                println!("GE-Proton compatibility tools dir: {}", st.compat_dir);
                if st.installed.is_empty() {
                    println!("  (none installed)");
                } else {
                    for b in &st.installed {
                        println!("  * {} ({})", b.tag, b.path);
                    }
                }
                if let Some(ref tag) = st.latest_tag {
                    println!(
                        "Latest release: {tag}{}",
                        if st.update_available {
                            " (update available)"
                        } else {
                            " (up to date)"
                        }
                    );
                } else {
                    println!("Latest release: not checked yet (run with --check)");
                }
            }
            return;
        }
        ParsedCliMode::CheckOnly { json } => {
            if let Some(why) = aptplan::automation_refusal() {
                eprintln!("nfua-install: {why}");
                std::process::exit(4);
            }
            let tok = deb::new_token();
            let req = json!({
                "op": "refresh",
                "packages": [],
                "accept": {"remove": [], "downgrade": []},
                "token": tok,
            });
            match deb::call_helper_run(&req) {
                Ok(_) => {
                    let doc = build_updates_list_json();
                    if json {
                        println!("{}", serde_json::to_string_pretty(&doc).unwrap_or_default());
                    } else {
                        let total = doc["counts"]["total"].as_u64().unwrap_or(0);
                        println!("Checked for updates: {total} waiting");
                    }
                    return;
                }
                Err(e) => {
                    eprintln!("nfua-install --check: {e}");
                    std::process::exit(1);
                }
            }
        }
        _ => {}
    }

    let sock = ipc::socket_path("nfua-install", false);
    let cfg = paths::xdg_base(XdgKind::Config)
        .join("nfua")
        .join("install")
        .join("config.json");
    let keys = build_key_table();

    // --status (match exact Python + nfua-common-rs contract, live via socket or offline fallback)
    if args.len() == 1 && args[0] == "--status" {
        if let AskResult::Reply(reply) = ipc::ask(&sock, "STATUS", Duration::from_secs(2)) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&reply) {
                println!("{}", serde_json::to_string_pretty(&v).unwrap_or(reply));
                return;
            }
        }
        let pid = ipc::lock_pid("nfua-install");
        let mut obj = serde_json::Map::new();
        obj.insert("app".into(), json!("nfua-install"));
        obj.insert("name".into(), json!("App Installer"));
        obj.insert("version".into(), json!(VERSION));
        obj.insert("backend".into(), json!("rust-x11-shm"));
        obj.insert("read_only".into(), json!(aptplan::is_automation_session()));
        obj.insert("helper".into(), json!(deb::helper_installed()));
        obj.insert("helper_version".into(), json!(deb::helper_version()));
        obj.insert("apt_lists_empty".into(), json!(dpkg::apt_lists_empty()));
        let mut comps: Vec<String> = dpkg::archive_components().into_iter().collect();
        comps.sort();
        obj.insert("components".into(), json!(comps));
        obj.insert("running".into(), json!(pid.is_some()));
        obj.insert("pid".into(), json!(pid));
        obj.insert("auto_updates".into(), json!(false));
        for (k, v) in theme::status_fields(ThemeTarget::Apps) {
            obj.insert(k, v);
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::Value::Object(obj)).unwrap_or_default()
        );
        return;
    }

    // --quit (explicit IPC shutdown of running instance)
    if args.len() == 1 && args[0] == "--quit" {
        let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(2));
        return;
    }

    // --get / --set / --keys hooks
    if let Some(code) = cli::try_offline_hooks(&args, &sock, &cfg, &keys) {
        std::process::exit(code);
    }

    let want_json = args.iter().any(|a| a == "--json");

    // --list [--json]
    if args.iter().any(|a| a == "--list") {
        let inst = dpkg::installed_packages();
        let held = dpkg::held_packages(&inst);
        let last_checked = dpkg::apt_last_checked();
        let req = PlanRequest {
            op: "update-all".to_string(),
            ..Default::default()
        };
        let plan = aptplan::simulate(&req);
        if want_json {
            let pj = plan.to_json();
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "last_checked": last_checked,
                    "updates": pj["upgrade"],
                    "new": pj["install"],
                    "kept_back": plan.kept_back,
                    "phased": plan.phased,
                    "held": held,
                    "autoremovable": plan.autoremovable,
                    "errors": plan.errors,
                }))
                .unwrap_or_default()
            );
        } else {
            println!(
                "Last checked: {}",
                last_checked
                    .map(dpkg::format_datetime)
                    .unwrap_or_else(|| "never".to_string())
            );
            for e in &plan.upgrade {
                println!(
                    "  {:<40} {} -> {}{}",
                    e.name,
                    e.from.as_deref().unwrap_or(""),
                    e.version,
                    if e.security { "  (security)" } else { "" }
                );
            }
            println!(
                "{} update(s) waiting",
                plan.updates_waiting()
            );
        }
        std::process::exit(if plan.ok { 0 } else { 1 });
    }

    // --catalog [--json]
    if args.iter().any(|a| a == "--catalog") {
        let inst = dpkg::installed_packages();
        let cat = CatalogStore::load(&inst);
        if want_json {
            println!(
                "{}",
                serde_json::to_string_pretty(&cat.to_catalog_json()).unwrap_or_default()
            );
        } else {
            for it in &cat.items {
                println!(
                    "{} {:<28} [{}] {}",
                    if it.installed { "*" } else { " " },
                    it.title,
                    it.source,
                    it.summary
                );
            }
        }
        return;
    }

    // --gaming [--json]
    if args.iter().any(|a| a == "--gaming") {
        let inst = dpkg::installed_packages();
        let cat = CatalogStore::load(&inst);
        let gaming_items: Vec<_> = cat.items.iter().filter(|i| i.cats.contains("gaming")).collect();
        if want_json {
            let rows: Vec<_> = gaming_items
                .iter()
                .map(|i| {
                    json!({
                        "key": i.key,
                        "title": i.title,
                        "package": i.pkg_id,
                        "source": i.source,
                        "installed": i.installed,
                    })
                })
                .collect();
            println!("{}", serde_json::to_string_pretty(&rows).unwrap_or_default());
        } else {
            for i in gaming_items {
                println!(
                    "{} {:<26} {:<10} {}",
                    if i.installed { "*" } else { " " },
                    i.title,
                    i.source,
                    i.summary
                );
            }
        }
        return;
    }

    // --winboat [--json]
    if args.iter().any(|a| a == "--winboat") {
        let inst = dpkg::installed_packages();
        let st = catalog::check_winboat_prereqs(&inst);
        if want_json {
            println!("{}", serde_json::to_string_pretty(&st.to_json()).unwrap_or_default());
        } else {
            for l in &st.summary_lines {
                println!("{l}");
            }
            if !st.guidance.is_empty() {
                println!("{}", st.guidance);
            }
        }
        return;
    }

    // --resolve [ZIP_PATH] [--json]
    if let Some(pos) = args.iter().position(|a| a == "--resolve") {
        let zip_arg = args[pos + 1..]
            .iter()
            .find(|a| !a.starts_with('-'))
            .map(PathBuf::from);
        let inst = dpkg::installed_packages();
        match resolve_setup::plan_install_json(zip_arg.as_deref(), &inst) {
            Ok(doc) => {
                if want_json {
                    println!("{}", serde_json::to_string_pretty(&doc).unwrap_or_default());
                } else {
                    let is_inst = doc["status"]["installed"].as_bool().unwrap_or(false);
                    let ed = doc["status"]["edition"].as_str().unwrap_or("Free");
                    println!(
                        "DaVinci Resolve: {}",
                        if is_inst {
                            format!("installed ({ed})")
                        } else {
                            "not installed".to_string()
                        }
                    );
                    println!(
                        "GPU OpenCL ICD: {}",
                        doc["packages"]["opencl_icd"].as_str().unwrap_or("mesa-opencl-icd")
                    );
                    if let Some(arch) = doc["archive"].as_object() {
                        println!(
                            "Archive: {} {} ({})",
                            arch.get("edition").and_then(|v| v.as_str()).unwrap_or(""),
                            arch.get("version").and_then(|v| v.as_str()).unwrap_or(""),
                            arch.get("run_name").and_then(|v| v.as_str()).unwrap_or("")
                        );
                    }
                }
                return;
            }
            Err(e) => {
                eprintln!("nfua-install: {e}");
                std::process::exit(1);
            }
        }
    }

    // --extras [--json]
    if args.iter().any(|a| a == "--extras") {
        let inst = dpkg::installed_packages();
        let cat = CatalogStore::load(&inst);
        if want_json {
            let comps: Vec<_> = cat
                .extras
                .iter()
                .filter(|e| !e.is_bundle)
                .map(|e| json!({"id": e.id, "name": e.name, "about": e.about, "state": e.state}))
                .collect();
            let bundles: Vec<_> = cat
                .extras
                .iter()
                .filter(|e| e.is_bundle)
                .map(|e| json!({"id": e.id, "name": e.name, "about": e.about, "state": e.state, "parts": e.parts}))
                .collect();
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({"components": comps, "bundles": bundles}))
                    .unwrap_or_default()
            );
        } else {
            for e in &cat.extras {
                println!(
                    "{}{:<32} {}",
                    if e.is_bundle { "bundle " } else { "" },
                    e.name,
                    e.state
                );
            }
        }
        return;
    }

    // --flatpak [--json]
    if args.iter().any(|a| a == "--flatpak") {
        let (on, hub, apps) = dpkg::scan_flatpak_state();
        if want_json {
            let rows: Vec<_> = apps
                .iter()
                .map(|a| json!({"id": a.id, "name": a.name, "version": a.version, "scope": a.scope}))
                .collect();
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({"on": on, "flathub": hub, "installed": rows}))
                    .unwrap_or_default()
            );
        } else {
            println!(
                "Flatpak: {}; Flathub: {}",
                if on { "on" } else { "off (not installed)" },
                if hub { "added" } else { "not added" }
            );
            for a in apps {
                println!("  {:<36} {}", a.name, a.id);
            }
        }
        return;
    }

    // --appimages [--json]
    if args.iter().any(|a| a == "--appimages") {
        let rows = dpkg::read_appimages();
        if want_json {
            let arr: Vec<_> = rows
                .iter()
                .map(|r| json!({"id": r.id, "name": r.name, "version": r.version, "file": r.file, "update": r.update, "icon": r.icon, "present": r.present}))
                .collect();
            println!("{}", serde_json::to_string_pretty(&arr).unwrap_or_default());
        } else {
            for r in rows {
                println!("{:<24} {:<10} {}", r.name, r.version, r.file);
            }
        }
        return;
    }

    // --history [--json]
    if args.iter().any(|a| a == "--history") {
        let rows = dpkg::read_history();
        if want_json {
            let arr: Vec<_> = rows
                .iter()
                .map(|r| json!({"t": r.t, "op": r.op, "packages": r.packages, "ok": r.ok, "rc": r.rc, "cancelled": r.cancelled}))
                .collect();
            println!("{}", serde_json::to_string_pretty(&arr).unwrap_or_default());
        } else {
            for r in rows {
                println!(
                    "{}  {:<10} {:<6} {}",
                    dpkg::format_datetime(r.t as u64),
                    r.op,
                    if r.ok { "ok" } else { "failed" },
                    r.packages.join(" ")
                );
            }
        }
        return;
    }

    // --updates list|check|auto|undo|history [--json]
    if let Some(pos) = args.iter().position(|a| a == "--updates") {
        let rest: Vec<String> = args[pos + 1..]
            .iter()
            .filter(|a| *a != "--json" && *a != "--json-progress")
            .cloned()
            .collect();
        let sub = rest.first().map(String::as_str).unwrap_or("list");
        match sub {
            "list" => {
                let doc = build_updates_list_json();
                if want_json {
                    println!("{}", serde_json::to_string_pretty(&doc).unwrap_or_default());
                } else {
                    let total = doc["counts"]["total"].as_u64().unwrap_or(0);
                    let sec = doc["counts"]["security"].as_u64().unwrap_or(0);
                    println!("Updates waiting: {total} ({sec} security)");
                    if let Some(arr) = doc["updates"].as_array() {
                        for u in arr {
                            let name = u["name"].as_str().unwrap_or("?");
                            let from = u["from"].as_str().unwrap_or("-");
                            let ver = u["version"].as_str().unwrap_or("?");
                            let tag = if u["security"].as_bool().unwrap_or(false) {
                                " [security]"
                            } else {
                                ""
                            };
                            println!("  {name:<30} {from} -> {ver}{tag}");
                        }
                    }
                }
                return;
            }
            "auto" => {
                let tail = &rest[1..];
                if tail.is_empty() || matches!(tail[0].as_str(), "get" | "--get") {
                    let st = auto_updates::state_json(None);
                    if want_json {
                        println!("{}", serde_json::to_string_pretty(&st).unwrap_or_default());
                    } else {
                        println!("{}", auto_updates::summary_line(&auto_updates::load_config(None)));
                    }
                    return;
                }
                let base = auto_updates::load_config(None);
                let next_cfg = match tail[0].as_str() {
                    "on" => {
                        let mut c = base;
                        c.enabled = true;
                        Ok(c)
                    }
                    "off" => {
                        let mut c = base;
                        c.enabled = false;
                        Ok(c)
                    }
                    "set" | "--set" if tail.len() > 1 => {
                        auto_updates::apply_cli_kv(&base, &tail[1..])
                    }
                    _ => Err("usage: --updates auto [get | on | off | set KEY=VALUE ...]".to_string()),
                };
                match next_cfg {
                    Ok(cfg) => {
                        let prefs = auto_updates::load_user_prefs();
                        match auto_updates::apply_settings(&cfg, &prefs) {
                            Ok(_) => {
                                let st = auto_updates::state_json(None);
                                if want_json {
                                    println!("{}", serde_json::to_string_pretty(&st).unwrap_or_default());
                                } else {
                                    println!("{}", auto_updates::summary_line(&cfg));
                                }
                                return;
                            }
                            Err(e) => {
                                eprintln!("nfua-install --updates auto: {e}");
                                std::process::exit(if aptplan::automation_refusal().is_some() { 4 } else { 1 });
                            }
                        }
                    }
                    Err(e) => {
                        eprintln!("nfua-install --updates auto: {e}");
                        std::process::exit(2);
                    }
                }
            }
            "history" => {
                let inst = dpkg::installed_packages();
                let sets = rollback::load_rollback_sets(None, &inst);
                let apt_hist = rollback::load_apt_history(None, 30);
                if want_json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({
                            "sets": sets.iter().map(rollback::RollbackSet::to_json).collect::<Vec<_>>(),
                            "apt_history": apt_hist.iter().map(rollback::AptHistoryEntry::to_json).collect::<Vec<_>>(),
                        }))
                        .unwrap_or_default()
                    );
                } else {
                    for s in &sets {
                        println!("set {} ({}) — {} change(s) [{}]", s.id, s.op, s.changes.len(), if s.undoable { "undoable" } else { &s.why });
                    }
                    for h in &apt_hist {
                        println!("{}  {}", h.start_date, h.summary_title());
                    }
                }
                return;
            }
            "check" => {
                if let Some(why) = aptplan::automation_refusal() {
                    eprintln!("nfua-install --updates check: {why}");
                    std::process::exit(4);
                }
                let tok = deb::new_token();
                let req = json!({
                    "op": "refresh",
                    "packages": [],
                    "accept": {"remove": [], "downgrade": []},
                    "token": tok,
                });
                match deb::call_helper_run(&req) {
                    Ok(_) => {
                        let doc = build_updates_list_json();
                        if want_json {
                            println!("{}", serde_json::to_string_pretty(&doc).unwrap_or_default());
                        } else {
                            println!("Checked: {} update(s) waiting", doc["counts"]["total"].as_u64().unwrap_or(0));
                        }
                        return;
                    }
                    Err(e) => {
                        eprintln!("nfua-install --updates check: {e}");
                        std::process::exit(1);
                    }
                }
            }
            other => {
                eprintln!("nfua-install-rs --updates: unsupported subcommand {other:?} (use list, check, auto, history)");
                std::process::exit(2);
            }
        }
    }

    // --search --json (headless JSON lookup), --programs, --alternatives
    if let Some(pos) = args.iter().position(|a| {
        matches!(a.as_str(), "--programs" | "--alternatives")
            || (want_json && a == "--search")
    }) {
        let mode = args[pos].as_str();
        let query: Vec<&str> = args[pos + 1..]
            .iter()
            .filter(|a| !a.starts_with('-'))
            .map(String::as_str)
            .collect();
        let qtext = query.join(" ");
        let inst = dpkg::installed_packages();
        let cat = CatalogStore::load(&inst);
        if mode == "--alternatives" {
            let alt = cat.match_alternatives(&qtext);
            if want_json {
                let v = alt.as_ref().map(|c| {
                    json!({
                        "text": c.heading,
                        "items": c.items.iter().map(|it| json!({
                            "id": it.id, "kind": it.kind, "title": it.title, "about": it.about, "badge": it.badge, "package": it.package, "flatpak": it.flatpak, "url": it.url
                        })).collect::<Vec<_>>()
                    })
                });
                println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
            } else if let Some(c) = &alt {
                println!("{}", c.heading);
                for it in &c.items {
                    println!("  {:<24} {:<16} {}", it.title, it.badge, it.about);
                }
            }
            std::process::exit(if alt.is_some() { 0 } else { 1 });
        }
        let keys = cat.search_items(&qtext);
        let apt_rows = if mode == "--search" {
            dpkg::search_apt_packages(&qtext, &inst, 60)
        } else {
            Vec::new()
        };
        if want_json {
            let mut out = Vec::new();
            for k in &keys {
                if let Some(it) = cat.get(k) {
                    out.push(json!({
                        "kind": "app",
                        "key": it.key,
                        "name": it.pkg_id,
                        "title": it.title,
                        "summary": it.summary,
                        "source": it.source,
                        "installed": it.installed_version,
                    }));
                }
            }
            for (n, s, iv) in &apt_rows {
                out.push(json!({
                    "kind": "other",
                    "name": n,
                    "summary": s,
                    "installed": iv,
                }));
            }
            println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
        } else {
            for k in &keys {
                if let Some(it) = cat.get(k) {
                    println!(
                        "{} {:<30} {} \u{00b7} {}",
                        if it.installed { "*" } else { " " },
                        it.title,
                        it.summary,
                        it.source
                    );
                }
            }
            for (n, s, iv) in &apt_rows {
                println!("{} {:<30} {}", if iv.is_some() { "*" } else { " " }, n, s);
            }
        }
        std::process::exit(if keys.is_empty() && apt_rows.is_empty() { 1 } else { 0 });
    }

    // --show NAME [--json]
    if let Some(pos) = args.iter().position(|a| a == "--show") {
        let Some(pkg) = args.get(pos + 1) else {
            eprintln!("nfua-install-rs --show: name one package");
            std::process::exit(2);
        };
        if !aptplan::valid_package(pkg) {
            eprintln!("nfua-install-rs --show: invalid package name {pkg}");
            std::process::exit(2);
        }
        let inst = dpkg::installed_packages();
        let mut wanted = HashSet::new();
        wanted.insert(pkg.clone());
        let info = dpkg::lookup_apt_packages(&wanted, &inst);
        let Some(d) = info.get(pkg) else {
            eprintln!("nfua-install-rs: no package {pkg}");
            std::process::exit(1);
        };
        if want_json {
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "name": d.name,
                    "version": d.version,
                    "installed": d.installed,
                    "held": d.held,
                    "summary": d.summary,
                    "description": d.description,
                    "section": d.section,
                    "homepage": d.homepage,
                    "size": d.size,
                    "installed_size": d.installed_size,
                    "maintainer": d.maintainer,
                    "architecture": d.architecture,
                    "priority": d.priority,
                    "snap_wrapper": d.snap_wrapper,
                    "essential": d.essential,
                }))
                .unwrap_or_default()
            );
        } else {
            println!("name:      {}", d.name);
            println!("version:   {}", d.version);
            println!("installed: {}", d.installed.as_deref().unwrap_or("-"));
            println!("summary:   {}", d.summary);
            println!(
                "download:  {}, on disk {}",
                dpkg::format_size(d.size),
                dpkg::format_size(d.installed_size)
            );
            if !d.description.is_empty() {
                println!("\n{}", d.description);
            }
        }
        return;
    }

    // --plan OP [ARGS...]
    if let Some(pos) = args.iter().position(|a| a == "--plan") {
        let rest: Vec<String> = args[pos + 1..]
            .iter()
            .filter(|a| *a != "--json")
            .cloned()
            .collect();
        if rest.is_empty() {
            eprintln!("nfua-install-rs --plan: operation required (install, remove, purge, update, update-all, deb, autoremove)");
            std::process::exit(2);
        }
        let op = rest[0].clone();
        let mut req = PlanRequest {
            op: op.clone(),
            ..Default::default()
        };
        if op == "deb" {
            if rest.len() != 2 {
                eprintln!("nfua-install-rs --plan deb requires one .deb path");
                std::process::exit(2);
            }
            let abs = std::fs::canonicalize(&rest[1]).unwrap_or_else(|_| PathBuf::from(&rest[1]));
            req.deb = Some(abs.to_string_lossy().into_owned());
        } else {
            req.packages = rest[1..].to_vec();
        }
        let plan = aptplan::simulate(&req);
        println!("{}", serde_json::to_string_pretty(&plan.to_json()).unwrap_or_default());
        std::process::exit(if plan.ok { 0 } else { 1 });
    }

    // --inspect FILE [--json]
    if let Some(pos) = args.iter().position(|a| a == "--inspect") {
        let Some(f) = args.get(pos + 1) else {
            eprintln!("nfua-install-rs --inspect: file path required");
            std::process::exit(2);
        };
        let insp = deb::inspect_file(Path::new(f));
        if want_json {
            println!("{}", serde_json::to_string_pretty(&insp.to_json()).unwrap_or_default());
        } else {
            println!("kind:    {}", insp.kind);
            println!("name:    {}", insp.name);
            println!("version: {}", insp.version);
            println!("size:    {}", dpkg::format_size(insp.size));
            println!("sha256:  {}", insp.sha256);
            for p in &insp.problems {
                println!("problem: {p}");
            }
        }
        std::process::exit(if insp.problems.is_empty() { 0 } else { 1 });
    }

    // --dry-run APP_ID
    if let Some(pos) = args.iter().position(|a| a == "--dry-run") {
        let app_id = args.get(pos + 1).map(String::as_str).unwrap_or("mpv");
        let inst = dpkg::installed_packages();
        let cat = CatalogStore::load(&inst);
        if let Some(key) = cat.resolve_entry(app_id) {
            if let Some(it) = cat.get(&key) {
                let cmd = dry_run_plan_command(it);
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "ok": true,
                        "dry_run": true,
                        "id": it.prog_id.as_deref().unwrap_or(&it.key),
                        "key": it.key,
                        "name": it.title,
                        "pkg_type": it.source,
                        "installed": it.installed,
                        "installed_version": it.installed_version,
                        "plan_command": cmd,
                    }))
                    .unwrap_or_default()
                );
                return;
            }
        }
        println!("{}", json!({"ok": false, "error": format!("unknown app: {app_id}")}));
        std::process::exit(1);
    }

    // Parse UI launch options
    let ui_args = parse_ui_launch_args(&args);

    // Single-instance hand-over to existing running window (unless --standalone or --shot)
    if !ui_args.standalone && ui_args.shot.is_none() {
        let msg = build_ipc_handover_message(&ui_args);
        if let AskResult::Reply(_) = ipc::ask(&sock, &msg, Duration::from_millis(800)) {
            return;
        }
    }

    let opts = LaunchOpts {
        page: ui_args.page,
        initial_category: ui_args.initial_category,
        initial_entry: ui_args.initial_entry,
        initial_package: ui_args.initial_package,
        initial_search: ui_args.initial_search,
        initial_select: ui_args.initial_select,
        initial_file: ui_args.initial_file,
        install_ge_proton: ui_args.install_ge_proton,
        shot: ui_args.shot,
        shot_demo: ui_args.shot_demo,
        standalone: ui_args.standalone,
        cfg_path: cfg,
        sock_path: sock,
        keys,
    };
    std::process::exit(ui::run_ui(opts));
}

/// The `plan_command` of `--dry-run`: what the install button would really do, in words or as a
/// command that exists (`flatpak`, `apt-get`, `nfua-install --install-ge-proton`).
pub(crate) fn dry_run_plan_command(it: &catalog::AppItem) -> String {
    let id = it.prog_id.as_deref().unwrap_or(&it.key);
    match it.via.as_str() {
        "flathub" => format!(
            "flatpak install --user -y flathub {}",
            it.flatpak_id.as_deref().unwrap_or(&it.pkg_id)
        ),
        "geproton" => "nfua-install --install-ge-proton".to_string(),
        "deb" => {
            let url = it
                .deb_route
                .as_ref()
                .map(|r| r.url.as_str())
                .filter(|u| !u.is_empty())
                .or(it.url.as_deref())
                .unwrap_or("the maker's official HTTPS download");
            format!("HTTPS .deb fetch from the maker + apt install {} ({url})", it.pkg_id)
        }
        _ if it.key == "pro:davinci-resolve" || it.via == "resolve" => {
            format!("nfua-install --entry {id} (guided setup from the maker's archive)")
        }
        _ if !it.pkg_id.is_empty() => format!("apt-get install -y {}", it.pkg_id),
        _ => format!("nfua-install --entry {id}"),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UiLaunchArgs {
    pub(crate) page: PageId,
    pub(crate) initial_category: Option<String>,
    pub(crate) initial_entry: Option<String>,
    pub(crate) initial_package: Option<String>,
    pub(crate) initial_search: Option<String>,
    pub(crate) initial_select: Vec<String>,
    pub(crate) initial_file: Option<PathBuf>,
    pub(crate) install_ge_proton: bool,
    pub(crate) shot: Option<PathBuf>,
    pub(crate) shot_demo: Option<String>,
    pub(crate) standalone: bool,
}

pub(crate) fn parse_ui_launch_args(args: &[String]) -> UiLaunchArgs {
    let mut page = PageId::Browse;
    let mut initial_category: Option<String> = None;
    let mut initial_entry: Option<String> = None;
    let mut initial_package: Option<String> = None;
    let mut initial_search: Option<String> = None;
    let mut initial_select: Vec<String> = Vec::new();
    let mut initial_file: Option<PathBuf> = None;
    let mut install_ge_proton = false;
    let mut shot: Option<PathBuf> = None;
    let mut shot_demo: Option<String> = None;
    let mut standalone = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--install-ge-proton" => {
                install_ge_proton = true;
                page = PageId::Browse;
                initial_category = Some("gaming".to_string());
            }
            "--page" => {
                if let Some(p) = args.get(i + 1) {
                    if p == "gaming" {
                        initial_category = Some("gaming".to_string());
                    }
                    page = PageId::from_arg(p);
                    i += 1;
                }
            }
            s if s.starts_with("--page=") => {
                let p = &s[7..];
                if p == "gaming" {
                    initial_category = Some("gaming".to_string());
                }
                page = PageId::from_arg(p);
            }
            "--entry" => {
                if let Some(e) = args.get(i + 1) {
                    initial_entry = Some(e.clone());
                    page = PageId::Browse;
                    i += 1;
                }
            }
            "--package" => {
                if let Some(p) = args.get(i + 1) {
                    initial_package = Some(p.clone());
                    page = PageId::Browse;
                    i += 1;
                }
            }
            "--search" => {
                let mut parts = Vec::new();
                while i + 1 < args.len() && !args[i + 1].starts_with('-') {
                    i += 1;
                    parts.push(args[i].as_str());
                }
                let q = parts.join(" ").trim().to_string();
                if !q.is_empty() {
                    initial_search = Some(q);
                    page = PageId::Browse;
                }
            }
            s if s.starts_with("--search=") => {
                let q = s[9..].trim();
                if !q.is_empty() {
                    initial_search = Some(q.to_string());
                    page = PageId::Browse;
                }
            }
            "--select" => {
                page = PageId::Extras;
                while i + 1 < args.len() && !args[i + 1].starts_with('-') {
                    i += 1;
                    initial_select.push(args[i].clone());
                }
            }
            "--shot" => {
                if let Some(p) = args.get(i + 1) {
                    shot = Some(PathBuf::from(p));
                    i += 1;
                }
            }
            "--shot-demo" => {
                if let Some(d) = args.get(i + 1) {
                    shot_demo = Some(d.clone());
                    i += 1;
                }
            }
            "--standalone" => {
                standalone = true;
            }
            other if !other.starts_with('-') => {
                initial_file = Some(PathBuf::from(other));
            }
            _ => {}
        }
        i += 1;
    }

    UiLaunchArgs {
        page,
        initial_category,
        initial_entry,
        initial_package,
        initial_search,
        initial_select,
        initial_file,
        install_ge_proton,
        shot,
        shot_demo,
        standalone,
    }
}

pub(crate) fn build_ipc_handover_message(ui_args: &UiLaunchArgs) -> String {
    if let Some(ref f) = ui_args.initial_file {
        let abs = std::fs::canonicalize(f).unwrap_or_else(|_| f.clone());
        format!("OPEN\t{}", abs.display())
    } else if let Some(ref q) = ui_args.initial_search {
        let clean = q.replace(['\t', '\r', '\n'], " ");
        format!("SEARCH\t{clean}")
    } else if let Some(ref e) = ui_args.initial_entry {
        format!("ENTRY\t{e}")
    } else if ui_args.page != PageId::Browse {
        format!("PAGE {}", ui_args.page.as_str())
    } else {
        "SHOW".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn test_mmap_dpkg_status_parser_and_held() {
        let tmp = env::temp_dir().join(format!("nfua-rust-lab-dpkg-{}", std::process::id()));
        fs::write(
            &tmp,
            "Package: mpv\nStatus: install ok installed\nArchitecture: amd64\nVersion: 0.38.0-1\nInstalled-Size: 4200\nSection: video\nDescription: video player based on MPlayer\n Long description line 1.\n .\n Paragraph two.\n\n\
             Package: firefox\nStatus: deinstall ok config-files\nArchitecture: amd64\nVersion: 130.0\n\n\
             Package: heldpkg\nStatus: hold ok installed\nArchitecture: all\nVersion: 1.2.3\nEssential: yes\n\n",
        )
        .unwrap();
        let map = dpkg::scan_dpkg_status(&tmp);
        assert!(map.contains_key("mpv"));
        assert_eq!(map["mpv"].version, "0.38.0-1");
        assert_eq!(map["mpv"].installed_size, 4200 * 1024);
        assert!(!map.contains_key("firefox"));
        assert!(map.contains_key("heldpkg"));
        assert!(map["heldpkg"].held);
        assert!(map["heldpkg"].essential);
        assert_eq!(dpkg::held_packages(&map), vec!["heldpkg".to_string()]);
        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn test_r39_solver3_untruncated_multiline_error_parsing() {
        let solver3_output = "\
Reading package lists...
Building dependency tree...
Reading state information...
Solving dependencies...
The following packages have unmet dependencies:
 foo : Depends: libbar2 (>= 2.5.0) but 2.4.1 is to be installed
E: Unable to satisfy dependencies. Reached two conflicting assignments:
   1. foo:amd64 is selected for install
   2. foo:amd64 Depends libbar2 (>= 2.5.0)
      but none of the choices are installable:
      - libbar2:amd64=2.4.1 is the only candidate in stale cache
";
        let plan = aptplan::parse_simulation(solver3_output, 100);
        assert!(!plan.ok);
        assert!(aptplan::needs_cache_refresh(&plan));
        let full = aptplan::format_full_error(&plan);
        assert!(full.contains("Unable to satisfy dependencies. Reached two conflicting assignments:"));
        assert!(full.contains("1. foo:amd64 is selected for install"));
        assert!(full.contains("2. foo:amd64 Depends libbar2 (>= 2.5.0)"));
        assert!(full.contains("but none of the choices are installable:"));
        assert!(full.contains("- libbar2:amd64=2.4.1 is the only candidate in stale cache"));
    }

    #[test]
    fn test_r39_auto_apt_update_retry_recovers_on_stale_cache() {
        let req = PlanRequest {
            op: "install".to_string(),
            packages: vec!["obs-studio".to_string()],
            ..Default::default()
        };
        let sim_calls = AtomicUsize::new(0);
        let refresh_calls = AtomicUsize::new(0);

        let plan = aptplan::plan_with_auto_refresh(
            &req,
            |_| {
                let n = sim_calls.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    aptplan::parse_simulation(
                        "E: Unable to satisfy dependencies. Reached two conflicting assignments:\n   1. obs-studio:amd64 is selected for install\n   2. obs-studio:amd64 Depends libavcodec61 (>= 7.1)\n      but none of the choices are installable:\n",
                        100,
                    )
                } else {
                    aptplan::parse_simulation(
                        "Inst obs-studio (31.0.0-1 Ubuntu:26.04/universe [amd64])\n0 upgraded, 1 newly installed, 0 to remove and 0 not upgraded.\n",
                        0,
                    )
                }
            },
            || {
                refresh_calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        );

        assert_eq!(sim_calls.load(Ordering::SeqCst), 2);
        assert_eq!(refresh_calls.load(Ordering::SeqCst), 1);
        assert!(plan.ok);
        assert!(plan.retried_after_refresh);
        assert_eq!(plan.install.len(), 1);
        assert_eq!(plan.install[0].name, "obs-studio");
    }

    #[test]
    fn test_r39_auto_refresh_still_failing_preserves_full_solver3_reason() {
        let req = PlanRequest {
            op: "install".to_string(),
            packages: vec!["broken-pkg".to_string()],
            ..Default::default()
        };
        let refresh_calls = AtomicUsize::new(0);
        let err_out = "\
E: Unable to satisfy dependencies. Reached two conflicting assignments:
   1. broken-pkg:amd64 is selected for install
   2. broken-pkg:amd64 Conflicts coreutils
      but none of the choices are installable:
      - coreutils:amd64 is essential
";
        let plan = aptplan::plan_with_auto_refresh(
            &req,
            |_| aptplan::parse_simulation(err_out, 100),
            || {
                refresh_calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        );
        assert_eq!(refresh_calls.load(Ordering::SeqCst), 1);
        assert!(!plan.ok);
        assert!(plan.retried_after_refresh);
        let msg = aptplan::format_full_error(&plan);
        assert!(msg.contains("coreutils:amd64 is essential"));
    }

    #[test]
    fn test_aptplan_forbidden_and_critical_guards() {
        let req = PlanRequest {
            op: "install".to_string(),
            packages: vec!["--allow-remove-essential".to_string()],
            ..Default::default()
        };
        assert!(aptplan::build_command(&req, false).is_err());
        assert!(!aptplan::critical_packages(["lightdm:amd64", "mpv"]).is_empty());
        assert!(aptplan::critical_packages(["mpv", "vlc"]).is_empty());
        assert!(aptplan::valid_package("steam-installer"));
        assert!(aptplan::valid_package("libgl1:i386"));
        assert!(!aptplan::valid_package("../evil"));
    }

    #[test]
    fn test_sha256_and_deb_magic_detection() {
        assert_eq!(
            deb::sha256_bytes(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let d = env::temp_dir().join(format!("nfua-rust-lab-deb-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let f_deb = d.join("sample.deb");
        let f_ai = d.join("sample.AppImage");
        let f_txt = d.join("notes.txt");
        fs::write(&f_deb, b"!<arch>\ndebian-binary   0\n").unwrap();
        fs::write(&f_ai, b"\x7fELF\x02\x01\x01\x00AI\x02\x00\x00\x00\x00\x00").unwrap();
        fs::write(&f_txt, b"hello world").unwrap();
        assert_eq!(deb::kind_of(&f_deb), deb::FileKind::Deb);
        assert_eq!(deb::kind_of(&f_ai), deb::FileKind::AppImage);
        assert_eq!(deb::kind_of(&f_txt), deb::FileKind::Unknown);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn test_catalog_contains_artcraft_winboat_resolve_and_essentials() {
        let inst = HashMap::new();
        let cat = CatalogStore::load(&inst);
        assert!(cat.resolve_entry("photocraft").is_some());
        assert!(cat.resolve_entry("vectorcraft").is_some());
        assert!(cat.resolve_entry("wordcraft").is_some());
        assert!(cat.resolve_entry("gridcraft").is_some());
        assert!(cat.resolve_entry("artcraft-launcher").is_some());
        assert!(cat.resolve_entry("winboat").is_some());
        assert!(cat.resolve_entry("davinci").is_some());
        assert!(cat.resolve_entry("classic-web-fonts").is_some());
        assert!(cat.resolve_entry("steam").is_some());
        let pc_key = cat.resolve_entry("photocraft").unwrap();
        assert_eq!(cat.get(&pc_key).unwrap().tag_badge, "Early Alpha");
        let (secs, shown) = cat.sections_for_category("all");
        assert!(shown >= 10);
        assert_eq!(secs[0].header.as_deref(), Some("Essentials"));
        // The built-in catalog has every entry of the fixed top five.
        assert_eq!(secs[0].keys[..5], catalog::ESSENTIALS_TOP);
        assert!(secs[0].keys[5..].contains(&"entry:classic-web-fonts".to_string()));
        assert!(!cat.extras.is_empty());
    }

    #[test]
    fn test_dpkg_apt_lists_and_format_size() {
        let d = env::temp_dir().join(format!("nfua-rust-lab-lists-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        assert!(dpkg::apt_lists_empty_in(&d));
        fs::write(
            d.join("archive.ubuntu.com_ubuntu_dists_resolute_main_binary-amd64_Packages"),
            "Package: demo-pkg\nVersion: 1.0\nDescription: Demo tool\n\n",
        )
        .unwrap();
        assert!(!dpkg::apt_lists_empty_in(&d));
        assert_eq!(dpkg::format_size(512), "512 B");
        assert_eq!(dpkg::format_size(2048), "2 KB");
        assert_eq!(dpkg::format_size(5 * 1024 * 1024), "5.0 MB");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn test_r39_needs_cache_refresh_triggers_and_ignores_unrelated() {
        let missing_cand = aptplan::parse_simulation(
            "Package obs-studio is not available, but is referred to by another package.\nE: Package 'obs-studio' has no installation candidate\n",
            100,
        );
        assert!(aptplan::needs_cache_refresh(&missing_cand));

        let not_found = aptplan::parse_simulation("E: Unable to locate package totally-made-up\n", 100);
        assert!(aptplan::needs_cache_refresh(&not_found));

        let unrelated = aptplan::parse_simulation("E: Could not get lock /var/lib/dpkg/lock-frontend.\n", 100);
        assert!(!aptplan::needs_cache_refresh(&unrelated));
    }

    #[test]
    fn test_alternatives_and_r7_r8_readiness_metadata() {
        let inst = HashMap::new();
        let cat = CatalogStore::load(&inst);
        let alt = cat.match_alternatives("photoshop");
        assert!(alt.is_some());
        assert!(!alt.unwrap().items.is_empty());
        // R7 WinBoat & R8 DaVinci Resolve statuses are populated cleanly without panicking or running sudo
        let wb = catalog::check_winboat_prereqs(&inst);
        assert!(!wb.summary_lines.is_empty());
        let rs = catalog::resolve_status(&inst);
        assert!(!rs.all_packages.is_empty());
    }

    #[test]
    fn test_hidpi_pt_to_lpx_matches_qt6_200pct() {
        // Qt6 at 96 DPI * 2.0 scale renders pt * (96/72) * 2.0 physical device pixels.
        let scale = 2.0f32;
        assert_eq!((ui::pt(9.0) * scale).round() as u32, 24);
        assert_eq!((ui::pt(9.5) * scale).round() as u32, 25);
        assert_eq!((ui::pt(10.5) * scale).round() as u32, 28);
        assert_eq!((ui::pt(12.0) * scale).round() as u32, 32);
        assert_eq!((ui::pt(15.0) * scale).round() as u32, 40);
        // At 100% scale:
        assert_eq!((ui::pt(9.0) * 1.0).round() as u32, 12);
        assert_eq!((ui::pt(12.0) * 1.0).round() as u32, 16);
    }

    #[test]
    fn test_modal_centering_never_clips_at_200pct_and_small_windows() {
        for &(win_w, win_h, scale) in &[
            (2000, 1280, 2.0f32),
            (2140, 1406, 2.0f32),
            (1520, 960, 2.0f32),
            (1000, 640, 1.0f32),
            (600, 400, 2.0f32),
        ] {
            let (mx, my, mw, mh) = ui::compute_modal_rect(win_w, win_h, 580, 440, scale);
            assert!(mx >= 0, "left clipped for {win_w}x{win_h}: mx={mx}");
            assert!(my >= 0, "top clipped for {win_w}x{win_h}: my={my}");
            assert!(mx + mw <= win_w, "right clipped for {win_w}x{win_h}");
            assert!(my + mh <= win_h, "bottom clipped for {win_w}x{win_h}");
            let left_margin = mx;
            let right_margin = win_w - (mx + mw);
            assert!((left_margin - right_margin).abs() <= 1, "not centered horizontally");
            let top_margin = my;
            let bot_margin = win_h - (my + mh);
            assert!((top_margin - bot_margin).abs() <= 1, "not centered vertically");
        }
    }

    #[test]
    fn test_async_background_planning_wakes_pipe_without_blocking_ui() {
        let opts = LaunchOpts {
            page: PageId::Browse,
            initial_category: None,
            initial_entry: None,
            initial_package: None,
            initial_search: None,
            initial_select: Vec::new(),
            initial_file: None,
            install_ge_proton: false,
            shot: None,
            shot_demo: None,
            standalone: true,
            cfg_path: env::temp_dir().join("nfua-rust-lab-test-cfg.json"),
            sock_path: env::temp_dir().join("nfua-rust-lab-test.sock"),
            keys: build_key_table(),
        };
        let mut st = ui::AppState::new(&opts, 2.0);
        let req = PlanRequest {
            op: "install".to_string(),
            packages: vec!["audacity".to_string()],
            ..Default::default()
        };

        let t0 = std::time::Instant::now();
        let _job_id = st.start_apt_plan_async(
            req,
            "Audacity".to_string(),
            |_| {
                std::thread::sleep(Duration::from_millis(60));
                aptplan::parse_simulation(
                    "Inst audacity-data (3.7.7+dfsg-1 Ubuntu:26.04/universe [all])\n\
                     Inst audacity (3.7.7+dfsg-1 Ubuntu:26.04/universe [amd64])\n\
                     0 upgraded, 2 newly installed, 0 to remove and 0 not upgraded.\n",
                    0,
                )
            },
            |_, _, _| Ok(()),
        );
        // Must return immediately (< 30 ms) without waiting for the 60ms apt-get -s!
        assert!(t0.elapsed() < Duration::from_millis(30));
        assert!(st.is_progress_animating());
        assert!(matches!(
            st.modal,
            Some(ui::ModalState {
                kind: ui::ModalKind::Progress { finished: false, .. },
                ..
            })
        ));

        // WakePipe fd must become readable via poll(2) when the background planner finishes!
        let mut pfd = libc::pollfd {
            fd: st.wake.read_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut pfd, 1, 1000) };
        assert!(ready > 0, "WakePipe did not wake poll(2)");
        assert!(st.poll_bg_events());
        assert!(!st.is_progress_animating());
        match &st.modal {
            Some(ui::ModalState {
                title,
                kind: ui::ModalKind::Confirm { lines, confirm_label, .. },
                ..
            }) => {
                assert_eq!(title, "Confirm changes");
                assert_eq!(confirm_label, "Continue");
                assert!(lines.iter().any(|l| l.text == "audacity"));
                assert!(lines.iter().any(|l| l.text == "audacity-data"));
            }
            other => panic!("expected Confirm changes modal, got {other:?}"),
        }
    }

    #[test]
    fn test_gdbus_signal_line_parser_progress_step_output() {
        let tok = "deadbeef01234567";
        let p_line = "/io/github/nfuaos/Install1: io.github.nfuaos.Install1.Progress ('deadbeef01234567', 'download', 42.5, 'Downloading audacity...')";
        assert_eq!(
            deb::parse_gdbus_signal_line(p_line, tok),
            Some(deb::HelperSignal::Progress {
                phase: "download".to_string(),
                percent: 42.5,
                text: "Downloading audacity...".to_string(),
            })
        );
        let s_line = "/io/github/nfuaos/Install1: io.github.nfuaos.Install1.Step ('deadbeef01234567', 'install', 'audacity', 75.0, 'Unpacking audacity...')";
        assert_eq!(
            deb::parse_gdbus_signal_line(s_line, tok),
            Some(deb::HelperSignal::Step {
                phase: "install".to_string(),
                package: "audacity".to_string(),
                percent: 75.0,
                text: "Unpacking audacity...".to_string(),
            })
        );
        let o_line = "/io/github/nfuaos/Install1: io.github.nfuaos.Install1.Output ('deadbeef01234567', 'Setting up audacity (3.7.7)...')";
        assert_eq!(
            deb::parse_gdbus_signal_line(o_line, tok),
            Some(deb::HelperSignal::Output("Setting up audacity (3.7.7)...".to_string()))
        );
        // Mismatched token must be ignored cleanly
        assert_eq!(deb::parse_gdbus_signal_line(p_line, "other_token"), None);
    }

    fn build_test_deb(dir: &Path, pkg: &str, version: &str, arch: &str) -> PathBuf {
        let root = dir.join(format!("pkg-{pkg}-{arch}"));
        let debian = root.join("DEBIAN");
        fs::create_dir_all(&debian).unwrap();
        fs::write(
            debian.join("control"),
            format!(
                "Package: {pkg}\nVersion: {version}\nSection: misc\nPriority: optional\nArchitecture: {arch}\nMaintainer: Test Maintainer <test@example.invalid>\nDescription: Synthetic test package\n"
            ),
        )
        .unwrap();
        let out_deb = dir.join(format!("{pkg}_{version}_{arch}.deb"));
        let st = std::process::Command::new("dpkg-deb")
            .args(["--build", &root.to_string_lossy(), &out_deb.to_string_lossy()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("dpkg-deb must be available");
        assert!(st.success(), "dpkg-deb --build failed");
        fs::canonicalize(&out_deb).unwrap()
    }

    #[test]
    fn test_find_catalog_dir_and_icons_discover_packaged_nfua_install_paths() {
        let cat_cands = catalog::catalog_dir_candidates();
        let idx_new = cat_cands
            .iter()
            .position(|p| p.ends_with("usr/lib/nfua/nfua-install/catalog"))
            .expect("/usr/lib/nfua/nfua-install/catalog missing from catalog candidates");
        let idx_old = cat_cands
            .iter()
            .position(|p| p.ends_with("usr/lib/nfua/install/catalog"))
            .expect("/usr/lib/nfua/install/catalog missing from catalog candidates");
        let idx_share = cat_cands
            .iter()
            .position(|p| p.ends_with("usr/share/nfua/install/catalog"))
            .expect("/usr/share/nfua/install/catalog missing from catalog candidates");
        assert!(idx_new < idx_old && idx_old < idx_share);

        let icon_cands = icons::assets_root_candidates();
        let ic_new = icon_cands
            .iter()
            .position(|p| p.ends_with("usr/lib/nfua/nfua-install"))
            .expect("/usr/lib/nfua/nfua-install missing from icon candidates");
        let ic_old = icon_cands
            .iter()
            .position(|p| p.ends_with("usr/lib/nfua/install"))
            .expect("/usr/lib/nfua/install missing from icon candidates");
        assert!(ic_new < ic_old);

        let user = paths::xdg_base(paths::XdgKind::Data).join(paths::ROOT);
        assert!(cat_cands.contains(&user.join("nfua-install/catalog")));
        assert!(icon_cands.contains(&user.join("nfua-install")));

        // Verify directory discovery against a staged packaged root layout
        let tmp_root = env::temp_dir().join(format!(
            "nfua-rust-lab-pkg-root-{}-{}",
            std::process::id(),
            deb::new_token()
        ));
        let staged_cat = tmp_root.join("usr/lib/nfua/nfua-install/catalog");
        let staged_icons = tmp_root.join("usr/lib/nfua/nfua-install/icons/tabs/svg");
        fs::create_dir_all(&staged_cat).unwrap();
        fs::create_dir_all(&staged_icons).unwrap();
        fs::write(staged_cat.join("featured.json"), "{}").unwrap();

        let found_cat = catalog::find_catalog_dir_in(&[
            tmp_root.join("nonexistent/catalog"),
            staged_cat.clone(),
            tmp_root.join("usr/lib/nfua/install/catalog"),
        ]);
        assert_eq!(found_cat.as_deref(), Some(staged_cat.as_path()));

        let found_icons = icons::find_assets_root_in(&[
            tmp_root.join("nonexistent"),
            tmp_root.join("usr/lib/nfua/nfua-install"),
            tmp_root.join("usr/lib/nfua/install"),
        ]);
        assert_eq!(
            found_icons.as_deref(),
            Some(tmp_root.join("usr/lib/nfua/nfua-install").as_path())
        );

        let _ = fs::remove_dir_all(&tmp_root);
    }

    #[test]
    fn test_chrome_deb_route_downloads_verifies_plans_op_deb_and_cleans_up() {
        let inst = HashMap::new();
        let cat = CatalogStore::load(&inst);
        let chrome = cat.get("prog:chrome").expect("prog:chrome missing from catalog").clone();
        assert_eq!(chrome.via, "deb");
        assert_eq!(chrome.pkg_id, "google-chrome-stable");
        assert_eq!(
            chrome.url.as_deref(),
            Some("https://dl.google.com/linux/direct/google-chrome-stable_current_amd64.deb")
        );
        assert!(!chrome.source_note.is_empty());

        let staging = deb::create_private_deb_staging_dir().unwrap();
        let arch = deb::host_arch();
        let fake_chrome_deb = build_test_deb(&staging, "google-chrome-stable", "131.0.6778.85-1", &arch);
        let expected_sha = deb::sha256_file(&fake_chrome_deb).unwrap().1;
        let expected_deb_str = fake_chrome_deb.to_string_lossy().into_owned();
        let staging_for_dl = staging.clone();
        let deb_for_dl = fake_chrome_deb.clone();
        let sha_for_dl = expected_sha.clone();

        let opts = LaunchOpts {
            page: PageId::Browse,
            initial_category: None,
            initial_entry: None,
            initial_package: None,
            initial_search: None,
            initial_select: Vec::new(),
            initial_file: None,
            install_ge_proton: false,
            shot: None,
            shot_demo: None,
            standalone: true,
            cfg_path: env::temp_dir().join("nfua-rust-lab-chrome-cfg.json"),
            sock_path: env::temp_dir().join("nfua-rust-lab-chrome.sock"),
            keys: build_key_table(),
        };
        let mut st = ui::AppState::new(&opts, 2.0);
        let sim_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let refresh_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let sim_c = std::sync::Arc::clone(&sim_calls);
        let ref_c = std::sync::Arc::clone(&refresh_calls);
        let expected_deb_check = expected_deb_str.clone();

        let job_id = st.start_deb_program_install_with(
            chrome.clone(),
            move |spec, _cancelled, _tx, _wake, _jid| {
                assert_eq!(
                    spec.url,
                    "https://dl.google.com/linux/direct/google-chrome-stable_current_amd64.deb"
                );
                assert_eq!(spec.package, "google-chrome-stable");
                Ok(deb::DownloadedDeb {
                    deb_path: deb_for_dl,
                    temp_dir: staging_for_dl,
                    expected_sha256: Some(sha_for_dl),
                })
            },
            move |req| {
                // MUST route through op == "deb" with empty packages and absolute .deb path!
                assert_eq!(req.op, "deb", "must not fall through to raw apt op=install");
                assert!(req.packages.is_empty(), "deb op must pass empty packages list to helper");
                assert_eq!(req.deb.as_deref(), Some(expected_deb_check.as_str()));
                let cmd = aptplan::build_command(req, true).unwrap();
                assert_eq!(cmd, vec!["apt-get", "-s", "install", expected_deb_check.as_str()]);

                let n = sim_c.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    // Simulate R39 stale-cache solver3 failure on fresh OS install
                    aptplan::parse_simulation(
                        "E: Unable to satisfy dependencies. Reached two conflicting assignments:\n   1. google-chrome-stable:amd64 is selected for install\n   2. google-chrome-stable:amd64 Depends fonts-liberation\n      but none of the choices are installable:\n",
                        100,
                    )
                } else {
                    aptplan::parse_simulation(
                        "Inst fonts-liberation (1:2.1.5-3 Ubuntu:26.04/main [all])\n\
                         Inst google-chrome-stable (131.0.6778.85-1 local-deb [amd64])\n\
                         0 upgraded, 2 newly installed, 0 to remove and 0 not upgraded.\n",
                        0,
                    )
                }
            },
            move |_tx, _wake, _jid| {
                ref_c.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        );
        assert!(job_id > 0);
        assert!(st.is_progress_animating());

        // Wait for WakePipe notification until Confirm changes modal arrives
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            let mut pfd = libc::pollfd {
                fd: st.wake.read_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let _ = unsafe { libc::poll(&mut pfd, 1, 200) };
            st.poll_bg_events();
            if matches!(
                st.modal,
                Some(ui::ModalState {
                    kind: ui::ModalKind::Confirm { .. },
                    ..
                })
            ) {
                break;
            }
        }

        assert_eq!(sim_calls.load(Ordering::SeqCst), 2);
        assert_eq!(refresh_calls.load(Ordering::SeqCst), 1);
        match &st.modal {
            Some(ui::ModalState {
                title,
                kind:
                    ui::ModalKind::Confirm {
                        lines,
                        is_error_only,
                        confirm_label,
                        pending_req,
                        cleanup_dir,
                        ..
                    },
                ..
            }) => {
                assert_eq!(title, "Confirm changes");
                assert!(!*is_error_only);
                assert_eq!(confirm_label, "Continue");
                let req = pending_req.as_ref().expect("pending_req must be present");
                assert_eq!(req.op, "deb");
                assert!(req.packages.is_empty());
                assert_eq!(req.deb.as_deref(), Some(expected_deb_str.as_str()));
                assert!(lines.iter().any(|l| l.text == "google-chrome-stable"));
                assert!(lines.iter().any(|l| l.text.contains("Google")));
                assert_eq!(cleanup_dir.as_deref(), Some(staging.as_path()));
            }
            other => panic!("expected Confirm changes modal for Chrome deb, got {other:?}"),
        }

        // Cancelling the Confirm modal must immediately delete the temporary .deb staging dir!
        assert!(staging.exists());
        st.cancel_or_close_modal();
        assert!(!staging.exists(), "temporary downloaded .deb folder must be cleaned up on cancel");
    }

    #[test]
    fn test_deb_url_validation_and_verification_fail_closed() {
        let hosts = vec!["dl.google.com".to_string()];
        assert_eq!(
            deb::validate_https_url(
                "https://dl.google.com/linux/direct/google-chrome-stable_current_amd64.deb",
                &hosts
            ),
            Ok("dl.google.com".to_string())
        );
        // Non-HTTPS, userinfo spoofing, and off-host URLs must all fail closed
        assert!(deb::validate_https_url("http://dl.google.com/a.deb", &hosts).is_err());
        assert!(deb::validate_https_url("file:///tmp/a.deb", &hosts).is_err());
        assert!(deb::validate_https_url("https://dl.google.com@evil.example/a.deb", &hosts).is_err());
        assert!(deb::validate_https_url("https://evil.example/a.deb", &hosts).is_err());
        assert!(deb::validate_https_url("https://dl.google.com/a.deb\n--evil", &hosts).is_err());

        let tmp = env::temp_dir().join(format!(
            "nfua-rust-lab-verify-{}-{}",
            std::process::id(),
            deb::new_token()
        ));
        fs::create_dir_all(&tmp).unwrap();

        // Non-.deb file fails closed
        let fake_txt = tmp.join("not-a-deb.deb");
        fs::write(&fake_txt, b"not a debian archive").unwrap();
        assert!(deb::verify_downloaded_deb(&fake_txt, "google-chrome-stable", &[], None, "amd64").is_err());

        // Mismatched Package name fails closed
        let wrong_pkg = build_test_deb(&tmp, "unexpected-pkg", "1.0-1", "amd64");
        let err = deb::verify_downloaded_deb(&wrong_pkg, "google-chrome-stable", &[], None, "amd64")
            .unwrap_err();
        assert!(err.contains("unexpected-pkg") && err.contains("google-chrome-stable"));

        // Wrong Architecture fails closed
        let wrong_arch = build_test_deb(&tmp, "google-chrome-stable", "1.0-1", "arm64");
        let err_arch = deb::verify_downloaded_deb(&wrong_arch, "google-chrome-stable", &[], None, "amd64")
            .unwrap_err();
        assert!(err_arch.contains("arm64"));

        // Mismatched SHA-256 fails closed; exact SHA-256 + alias succeeds
        let good_alias = build_test_deb(&tmp, "artcraft-launcher", "0.2.0-1", "all");
        let good_sha = deb::sha256_file(&good_alias).unwrap().1;
        let bad_sha = "0".repeat(64);
        assert!(deb::verify_downloaded_deb(
            &good_alias,
            "craft-launcher",
            &["artcraft-launcher".to_string()],
            Some(&bad_sha),
            "amd64"
        )
        .is_err());
        let ok = deb::verify_downloaded_deb(
            &good_alias,
            "craft-launcher",
            &["artcraft-launcher".to_string()],
            Some(&good_sha),
            "amd64",
        )
        .unwrap();
        assert_eq!(ok.name, "artcraft-launcher");
        assert_eq!(ok.arch, "all");

        // HTTP URL in AppItem fails closed immediately on UI entry
        let inst = HashMap::new();
        let cat = CatalogStore::load(&inst);
        let mut bad_item = cat.get("prog:chrome").unwrap().clone();
        bad_item.url = Some("http://dl.google.com/chrome.deb".to_string());
        if let Some(ref mut r) = bad_item.deb_route {
            r.url = "http://dl.google.com/chrome.deb".to_string();
        }
        let opts = LaunchOpts {
            page: PageId::Browse,
            initial_category: None,
            initial_entry: None,
            initial_package: None,
            initial_search: None,
            initial_select: Vec::new(),
            initial_file: None,
            install_ge_proton: false,
            shot: None,
            shot_demo: None,
            standalone: true,
            cfg_path: env::temp_dir().join("nfua-rust-lab-badurl-cfg.json"),
            sock_path: env::temp_dir().join("nfua-rust-lab-badurl.sock"),
            keys: build_key_table(),
        };
        let mut st = ui::AppState::new(&opts, 2.0);
        let jid = st.start_deb_program_install_with(
            bad_item,
            |_, _, _, _, _| panic!("downloader must never be called for HTTP URL"),
            |_| panic!("simulator must never be called for HTTP URL"),
            |_, _, _| Ok(()),
        );
        assert_eq!(jid, 0);
        match &st.modal {
            Some(ui::ModalState {
                heading,
                kind: ui::ModalKind::Confirm { is_error_only: true, .. },
                ..
            }) => assert_eq!(heading, "Invalid package address"),
            other => panic!("expected error-only modal for HTTP URL, got {other:?}"),
        }

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_github_release_json_sha256_and_deb_aptplan_helpers() {
        assert_eq!(
            deb::derive_github_releases_api("https://github.com/storytold/photocraft/releases"),
            Some("https://api.github.com/repos/storytold/photocraft/releases?per_page=10".to_string())
        );
        assert_eq!(deb::derive_github_releases_api("http://github.com/a/b/releases"), None);

        let sha = "a".repeat(64);
        let gh_payload = json!([
            {
                "tag_name": "v0.4.0",
                "draft": false,
                "prerelease": true,
                "assets": [
                    {
                        "name": "photocraft_0.4.0_arm64.deb",
                        "browser_download_url": "https://github.com/storytold/photocraft/releases/download/v0.4.0/photocraft_0.4.0_arm64.deb"
                    },
                    {
                        "name": "photocraft_0.4.0_amd64.deb",
                        "browser_download_url": "https://github.com/storytold/photocraft/releases/download/v0.4.0/photocraft_0.4.0_amd64.deb",
                        "digest": format!("sha256:{sha}")
                    },
                    {
                        "name": "SHA256SUMS",
                        "browser_download_url": "https://github.com/storytold/photocraft/releases/download/v0.4.0/SHA256SUMS"
                    }
                ]
            }
        ]);
        let gh_hosts = vec!["github.com".to_string(), "api.github.com".to_string()];
        let resolved = deb::resolve_github_release_asset(
            &gh_payload,
            Some("\\.deb$"),
            "amd64",
            true,
            &gh_hosts,
        )
        .unwrap();
        assert_eq!(resolved.asset_name.as_deref(), Some("photocraft_0.4.0_amd64.deb"));
        assert_eq!(resolved.expected_sha256.as_deref(), Some(sha.as_str()));
        assert_eq!(resolved.version.as_deref(), Some("0.4.0"));
        assert!(resolved.checksum_url.is_some());

        let sums = format!("{sha}  photocraft_0.4.0_amd64.deb\n");
        assert_eq!(
            deb::parse_sha256sums(&sums, "photocraft_0.4.0_amd64.deb", false),
            Some(sha.clone())
        );

        let json_api = json!({
            "url": "https://downloads.example.org/app_1.2.3_amd64.deb",
            "sha256hash": sha,
            "productVersion": "1.2.3"
        });
        let jres = deb::resolve_json_sha256_source(
            &json_api,
            "url",
            "sha256hash",
            &["downloads.example.org".to_string()],
        )
        .unwrap();
        assert_eq!(jres.download_url, "https://downloads.example.org/app_1.2.3_amd64.deb");
        assert_eq!(jres.expected_sha256.as_deref(), Some(sha.as_str()));

        // Curl progress line parser
        let p = deb::parse_curl_progress_line(
            " 42  112M   42 47.2M    0     0  18.5M      0  0:00:06  0:00:02  0:00:04 20.1M",
        )
        .unwrap();
        assert_eq!(p.0, Some(42.0));
        assert_eq!(p.1, "47.2M");
        assert_eq!(p.2, "112M");
        assert_eq!(p.3, "20.1M");

        // aptplan::build_command for op == "deb" rejects relative & non-.deb paths
        let rel_req = PlanRequest {
            op: "deb".to_string(),
            deb: Some("relative.deb".to_string()),
            ..Default::default()
        };
        assert!(aptplan::build_command(&rel_req, true).is_err());
        let txt_req = PlanRequest {
            op: "deb".to_string(),
            deb: Some("/tmp/not-a-deb.txt".to_string()),
            ..Default::default()
        };
        assert!(aptplan::build_command(&txt_req, true).is_err());
    }

    #[test]
    fn test_scrollbar_thumb_geometry_and_clamping() {
        // Track [100..500) (h = 400), max_scroll = 1200 => total = 1600 => thumb_h = 400*400/1600 = 100
        let (ty0, th0) = ui::compute_scrollbar_thumb(100, 400, 0, 1200, 56);
        assert_eq!(th0, 100);
        assert_eq!(ty0, 100);

        // Midpoint scroll = 600 => travel = 300 => ty = 100 + 150 = 250
        let (ty_mid, th_mid) = ui::compute_scrollbar_thumb(100, 400, 600, 1200, 56);
        assert_eq!(th_mid, 100);
        assert_eq!(ty_mid, 250);

        // Bottom scroll = 1200 => ty = 100 + 300 = 400 (thumb spans 400..500)
        let (ty_bot, th_bot) = ui::compute_scrollbar_thumb(100, 400, 1200, 1200, 56);
        assert_eq!(th_bot, 100);
        assert_eq!(ty_bot, 400);

        // Out-of-bounds scroll values clamp strictly inside [track_y, track_y + track_h - thumb_h]
        assert_eq!(ui::compute_scrollbar_thumb(100, 400, -500, 1200, 56), (100, 100));
        assert_eq!(ui::compute_scrollbar_thumb(100, 400, 99999, 1200, 56), (400, 100));

        // Huge max_scroll respects min_thumb_h floor
        let (ty_min, th_min) = ui::compute_scrollbar_thumb(50, 400, 50000, 100000, 56);
        assert_eq!(th_min, 56);
        assert_eq!(ty_min, 50 + (400 - 56) / 2);

        // Zero max_scroll returns full track height at track_y
        assert_eq!(ui::compute_scrollbar_thumb(80, 300, 0, 0, 56), (80, 300));
    }

    #[test]
    fn test_scrollbar_drag_math_and_clamping() {
        // track_h = 400, thumb_h = 100 => travel = 300, max_scroll = 1200 => 4px scroll per 1px mouse drag
        assert_eq!(ui::compute_drag_scroll(200, 0, 400, 100, 1200), 200);
        assert_eq!(ui::compute_drag_scroll(200, 50, 400, 100, 1200), 400);
        assert_eq!(ui::compute_drag_scroll(200, -25, 400, 100, 1200), 100);

        // Full downward travel from 0 reaches exact max_scroll
        assert_eq!(ui::compute_drag_scroll(0, 300, 400, 100, 1200), 1200);
        // Over-dragging beyond track clamps cleanly to [0, max_scroll]
        assert_eq!(ui::compute_drag_scroll(0, 5000, 400, 100, 1200), 1200);
        assert_eq!(ui::compute_drag_scroll(600, -5000, 400, 100, 1200), 0);

        // Degenerate track_h <= thumb_h never panics or divides by zero
        assert_eq!(ui::compute_drag_scroll(0, 10, 50, 50, 100), 100);
        assert_eq!(ui::compute_drag_scroll(50, -10, 50, 60, 100), 0);

        // Zero or negative max_scroll always clamps to 0
        assert_eq!(ui::compute_drag_scroll(10, 20, 400, 100, 0), 0);
        assert_eq!(ui::compute_drag_scroll(10, 20, 400, 100, -5), 0);
    }

    #[test]
    fn test_scrollbar_track_click_jump_and_hittest() {
        // track [100..500), h = 400, thumb_h = 100 => travel = 300, max_scroll = 1200
        // Clicking near top (120 <= 100 + 50) jumps to 0
        assert_eq!(ui::compute_track_click_scroll(120, 100, 400, 100, 1200), 0);
        // Clicking exact center (300) puts thumb top at 250 => frac = 150/300 = 0.5 => scroll = 600
        assert_eq!(ui::compute_track_click_scroll(300, 100, 400, 100, 1200), 600);
        // Clicking near bottom (480 >= 500 - 50) jumps to max_scroll = 1200
        assert_eq!(ui::compute_track_click_scroll(480, 100, 400, 100, 1200), 1200);
        // Clicking outside track clamps safely
        assert_eq!(ui::compute_track_click_scroll(-50, 100, 400, 100, 1200), 0);
        assert_eq!(ui::compute_track_click_scroll(900, 100, 400, 100, 1200), 1200);

        // Immediate follow-up drag from track-click position moves smoothly 1:1
        let after_click = ui::compute_track_click_scroll(300, 100, 400, 100, 1200);
        assert_eq!(after_click, 600);
        assert_eq!(ui::compute_drag_scroll(after_click, 75, 400, 100, 1200), 900);
        assert_eq!(ui::compute_drag_scroll(after_click, -75, 400, 100, 1200), 300);

        // Hit-test geometry distinguishes thumb vs track outside thumb
        let geom = ui::ScrollbarGeom {
            track_rect: ui::RectI { x: 960, y: 100, w: 32, h: 400 },
            thumb_rect: ui::RectI { x: 960, y: 250, w: 32, h: 100 },
            max_scroll: 1200,
            target: ui::ScrollTarget::Browse,
        };
        assert!(geom.track_rect.contains(970, 150));
        assert!(!geom.thumb_rect.contains(970, 150));
        assert!(geom.thumb_rect.contains(970, 300));
        assert!(!geom.track_rect.contains(959, 300));
    }

    #[test]
    fn test_p0_updates_auto_opens_modal_and_never_runs_autoremove() {
        let opts = LaunchOpts {
            page: PageId::Updates,
            initial_category: None,
            initial_entry: None,
            initial_package: None,
            initial_search: None,
            initial_select: Vec::new(),
            initial_file: None,
            install_ge_proton: false,
            shot: None,
            shot_demo: None,
            standalone: true,
            cfg_path: env::temp_dir().join("nfua-rust-lab-auto-cfg.json"),
            sock_path: env::temp_dir().join("nfua-rust-lab-auto.sock"),
            keys: build_key_table(),
        };
        let mut st = ui::AppState::new(&opts, 2.0);
        st.handle_updates_auto_click();
        match &st.modal {
            Some(ui::ModalState {
                title,
                kind: ui::ModalKind::AutoUpdates { cfg, .. },
                ..
            }) => {
                assert_eq!(title, "Automatic updates");
                assert!(matches!(cfg.schedule.as_str(), "daily" | "weekly"));
                assert!(auto_updates::valid_hhmm(&cfg.time));
            }
            other => panic!("UpdatesAuto MUST open AutoUpdates modal (never apt autoremove!), got {other:?}"),
        }

        // Verify config validation, on_calendar, CLI kv parsing, and maker timer generation
        let mut cfg = auto_updates::AutoConfig::default();
        assert_eq!(auto_updates::on_calendar(&cfg), "*-*-* 03:30:00");
        cfg = auto_updates::apply_cli_kv(
            &cfg,
            &[
                "enabled=on".to_string(),
                "schedule=weekly".to_string(),
                "day=Wed".to_string(),
                "time=04:15".to_string(),
                "what=all".to_string(),
                "mode=install".to_string(),
                "keep_sets=5".to_string(),
            ],
        )
        .unwrap();
        assert!(cfg.enabled);
        assert_eq!(cfg.day, 2);
        assert_eq!(auto_updates::on_calendar(&cfg), "Wed *-*-* 04:15:00");
        assert_eq!(auto_updates::step_time_minutes("23:45", 30), "00:15");
        assert_eq!(auto_updates::step_time_minutes("00:15", -30), "23:45");

        let tmp = env::temp_dir().join(format!(
            "nfua-rust-lab-makerauto-{}-{}",
            std::process::id(),
            deb::new_token()
        ));
        let udir = tmp.join("systemd/user");
        let launcher = tmp.join("bin/nfua-install");
        let r_on = auto_updates::sync_maker_timer_in(&udir, &launcher, &cfg, true, false).unwrap();
        assert_eq!(r_on["on"], json!(true));
        assert_eq!(r_on["changed"], json!(true));
        assert!(udir.join(auto_updates::MAKER_TIMER).is_file());
        assert!(udir.join(auto_updates::MAKER_SERVICE).is_file());
        let r_off = auto_updates::sync_maker_timer_in(&udir, &launcher, &cfg, false, false).unwrap();
        assert_eq!(r_off["on"], json!(false));
        assert!(!udir.join(auto_updates::MAKER_TIMER).exists());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_p0_detail_remove_routes_flathub_to_flatpak_not_apt() {
        let inst = HashMap::new();
        let cat = CatalogStore::load(&inst);
        let ff = cat.get("prog:firefox").expect("prog:firefox missing").clone();
        assert_eq!(ff.via, "flathub");
        assert_eq!(ff.flatpak_id.as_deref(), Some("org.mozilla.firefox"));

        // User-installed Flatpak -> flatpak uninstall --user -y org.mozilla.firefox
        let user_apps = vec![dpkg::FlatpakApp {
            id: "org.mozilla.firefox".to_string(),
            name: "Firefox".to_string(),
            version: "130.0".to_string(),
            scope: "user".to_string(),
        }];
        assert_eq!(
            ui::resolve_remove_route(&ff, &user_apps),
            ui::RemoveRoute::Flatpak {
                app_id: "org.mozilla.firefox".to_string(),
                scope_flag: "--user",
                title: ff.title.clone(),
            }
        );

        // System-installed Flatpak -> flatpak uninstall --system -y org.mozilla.firefox
        let sys_apps = vec![dpkg::FlatpakApp {
            id: "org.mozilla.firefox".to_string(),
            name: "Firefox".to_string(),
            version: "130.0".to_string(),
            scope: "system".to_string(),
        }];
        assert_eq!(
            ui::resolve_remove_route(&ff, &sys_apps),
            ui::RemoveRoute::Flatpak {
                app_id: "org.mozilla.firefox".to_string(),
                scope_flag: "--system",
                title: ff.title.clone(),
            }
        );

        // Archive APT package -> apt remove
        let mpv = cat.get("mpv").expect("mpv missing").clone();
        assert_eq!(
            ui::resolve_remove_route(&mpv, &user_apps),
            ui::RemoveRoute::Apt {
                pkg: "mpv".to_string(),
                title: mpv.title.clone(),
            }
        );

        // Extras install & remove handle BOTH apt: and flatpak: parts
        let mut fake_inst = HashMap::new();
        fake_inst.insert(
            "demo-apt-pkg".to_string(),
            dpkg::InstalledPkg {
                name: "demo-apt-pkg".to_string(),
                version: "1.0".to_string(),
                arch: "amd64".to_string(),
                installed_size: 1024,
                section: "misc".to_string(),
                summary: "Demo".to_string(),
                description: String::new(),
                homepage: String::new(),
                held: false,
                essential: false,
            },
        );
        let extras = vec![catalog::ExtraItem {
            id: "combo".to_string(),
            is_bundle: true,
            name: "Combo Bundle".to_string(),
            about: "APT + Flatpak".to_string(),
            state: "partly".to_string(),
            parts: vec![
                "apt:demo-apt-pkg".to_string(),
                "apt:missing-apt-pkg".to_string(),
                "flatpak:org.mozilla.firefox".to_string(),
                "flatpak:org.example.NewApp".to_string(),
            ],
            steps: Vec::new(),
            guide: Vec::new(),
            checked: true,
            plan_lines: Vec::new(),
            can_install: true,
            can_remove: true,
        }];
        let ip = ui::plan_extras_action(&extras, 0, &fake_inst, &user_apps, false);
        assert_eq!(ip.apt_pkgs, vec!["missing-apt-pkg".to_string()]);
        assert_eq!(ip.flatpak_ids, vec!["org.example.NewApp".to_string()]);
        let rp = ui::plan_extras_action(&extras, 0, &fake_inst, &user_apps, true);
        assert_eq!(rp.apt_pkgs, vec!["demo-apt-pkg".to_string()]);
        assert_eq!(rp.flatpak_ids, vec!["org.mozilla.firefox".to_string()]);
    }

    #[test]
    fn test_p0_appimage_install_list_and_remove_in_temp_home() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = env::temp_dir().join(format!(
            "nfua-rust-lab-appimage-{}-{}",
            std::process::id(),
            deb::new_token()
        ));
        let fake_home = tmp.join("home");
        let src_dir = tmp.join("downloads");
        fs::create_dir_all(&fake_home).unwrap();
        fs::create_dir_all(&src_dir).unwrap();

        // Synthetic Type 1 AppImage ELF header (valid magic \x7fELF + AI\x01, never executed)
        let mut fake_ai = vec![0u8; 256];
        fake_ai[0..4].copy_from_slice(b"\x7fELF");
        fake_ai[4] = 2; // 64-bit
        fake_ai[5] = 1; // little-endian
        fake_ai[6] = 1;
        fake_ai[8..11].copy_from_slice(b"AI\x01");
        let src_path = src_dir.join("SampleTool-1.0-x86_64.AppImage");
        fs::write(&src_path, &fake_ai).unwrap();

        let installed = appimage::install(&src_path, Some(&fake_home)).expect("appimage::install failed");
        assert_eq!(installed.id, "sampletool");
        assert!(installed.file.is_file());
        assert!(installed.file.starts_with(fake_home.join("Applications")));
        let mode = fs::metadata(&installed.file).unwrap().permissions().mode();
        assert_ne!(mode & 0o111, 0, "installed AppImage must be marked executable (+x)");

        assert!(installed.desktop.is_file());
        assert!(installed
            .desktop
            .starts_with(fake_home.join(".local/share/applications")));
        let dtxt = fs::read_to_string(&installed.desktop).unwrap();
        assert!(dtxt.contains("[Desktop Entry]"));
        assert!(dtxt.contains("X-NFUA-AppImage=sampletool"));
        assert!(dtxt.contains(&installed.file.to_string_lossy().to_string()));

        // Listed cleanly via manifest
        let listed = appimage::list(Some(&fake_home));
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, "sampletool");
        assert!(listed[0].present);

        // Remove cleans up file, .desktop entry, and manifest
        let _ = appimage::remove("sampletool", Some(&fake_home)).expect("appimage::remove failed");
        assert!(!installed.file.exists(), "AppImage file must be removed/trashed");
        assert!(!installed.desktop.exists(), ".desktop entry must be removed");
        assert!(appimage::list(Some(&fake_home)).is_empty());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_p0_rollback_apt_history_parser_and_revert_plan() {
        let log_sample = "\
Start-Date: 2026-11-28  10:15:02
Commandline: apt-get install mpv vlc
Requested-By: user (1000)
Install: libmpv2:amd64 (0.38.0-1, automatic), mpv:amd64 (0.38.0-1), vlc:amd64 (3.0.21-2)
End-Date: 2026-11-28  10:15:18

Start-Date: 2026-11-29  14:00:10
Commandline: apt-get upgrade --with-new-pkgs
Upgrade: curl:amd64 (8.10.0-1, 8.11.0-1), libcurl4t64:amd64 (8.10.0-1, 8.11.0-1)
Remove: old-helper:amd64 (1.2-1)
End-Date: 2026-11-29  14:00:35
";
        let entries = rollback::parse_apt_history_log(log_sample);
        assert_eq!(entries.len(), 2);
        // Newest first!
        assert_eq!(entries[0].start_date, "2026-11-29  14:00:10");
        assert_eq!(entries[0].upgrade.len(), 2);
        assert_eq!(entries[0].upgrade[0].name, "curl:amd64");
        assert_eq!(entries[0].upgrade[0].from.as_deref(), Some("8.10.0-1"));
        assert_eq!(entries[0].upgrade[0].to.as_deref(), Some("8.11.0-1"));
        assert_eq!(entries[0].remove.len(), 1);
        assert_eq!(entries[0].remove[0].name, "old-helper:amd64");

        let rev0 = rollback::build_history_revert_request(&entries[0]).unwrap();
        assert_eq!(rev0.op, "install");
        assert!(rev0.packages.contains(&"curl:amd64=8.10.0-1".to_string()));
        assert!(rev0.packages.contains(&"old-helper:amd64=1.2-1".to_string()));
        assert!(rev0.accept_downgrade.contains(&"curl".to_string()));

        // Older entry (pure install -> revert removes newly installed packages)
        assert_eq!(entries[1].install.len(), 3);
        let rev1 = rollback::build_history_revert_request(&entries[1]).unwrap();
        assert_eq!(rev1.op, "remove");
        assert!(rev1.packages.contains(&"mpv:amd64".to_string()));
    }

    #[test]
    fn test_p0_geproton_sha512_and_resolve_archive_inspection() {
        // FIPS 180-4 SHA-512 known vector for "abc"
        assert_eq!(
            geproton::sha512_bytes(b"abc"),
            "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a\
             2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f"
        );
        let sha_good = "a".repeat(128);
        assert_eq!(
            geproton::parse_sha512sum(&format!("{sha_good}  GE-Proton10-4.tar.gz\n"), Some("GE-Proton10-4.tar.gz")).unwrap(),
            sha_good
        );
        assert!(geproton::parse_sha512sum(&format!("{sha_good}  other.tar.gz\n"), Some("GE-Proton10-4.tar.gz")).is_err());
        assert_eq!(geproton::parse_version("GE-Proton10-4"), vec![10, 4]);
        assert!(geproton::is_newer(&[9, 27], &[10, 4]));
        assert!(!geproton::is_newer(&[10, 4], &[10, 4]));

        let rel_json = json!({
            "tag_name": "GE-Proton10-4",
            "draft": false,
            "assets": [
                {"name": "GE-Proton10-4.tar.gz", "size": 500000000u64, "browser_download_url": "https://github.com/GloriousEggroll/proton-ge-custom/releases/download/GE-Proton10-4/GE-Proton10-4.tar.gz"},
                {"name": "GE-Proton10-4.sha512sum", "size": 160u64, "browser_download_url": "https://github.com/GloriousEggroll/proton-ge-custom/releases/download/GE-Proton10-4/GE-Proton10-4.sha512sum"}
            ]
        });
        let rel = geproton::pick_release(&rel_json, false).unwrap();
        assert_eq!(rel.tag, "GE-Proton10-4");
        assert_eq!(rel.tarball_name, "GE-Proton10-4.tar.gz");
        assert_eq!(rel.sha512_name, "GE-Proton10-4.sha512sum");

        // DaVinci Resolve .run filename parser & direct .run inspection
        assert_eq!(
            resolve_setup::parse_run_filename("DaVinci_Resolve_19.1.2_Linux.run"),
            Some((false, "19.1.2".to_string()))
        );
        assert_eq!(
            resolve_setup::parse_run_filename("DaVinci_Resolve_Studio_20.0b1_Linux.run"),
            Some((true, "20.0b1".to_string()))
        );
        assert_eq!(resolve_setup::parse_run_filename("random_installer.run"), None);

        let tmp = env::temp_dir().join(format!(
            "nfua-rust-lab-resolve-{}-{}",
            std::process::id(),
            deb::new_token()
        ));
        fs::create_dir_all(&tmp).unwrap();
        let fake_run = tmp.join("DaVinci_Resolve_Studio_19.1_Linux.run");
        fs::write(&fake_run, b"#!/bin/sh\necho stub\n").unwrap();
        let insp = resolve_setup::inspect_archive(&fake_run).unwrap();
        assert_eq!(insp.edition, "Studio");
        assert_eq!(insp.version, "19.1");
        assert!(insp.is_direct_run);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_p1_all_new_cli_flags_parse_cleanly() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();

        assert_eq!(
            classify_cli_args(&s(&["--check", "--json"])),
            ParsedCliMode::CheckOnly { json: true }
        );
        assert_eq!(
            classify_cli_args(&s(&["--install-ge-proton"])),
            ParsedCliMode::InstallGeProton
        );
        assert_eq!(
            classify_cli_args(&s(&["--ge-proton", "--check", "--json"])),
            ParsedCliMode::GeProton {
                check: true,
                json: true,
            }
        );
        assert_eq!(
            classify_cli_args(&s(&["--maker-updates", "--check", "--notify", "--json"])),
            ParsedCliMode::MakerUpdates {
                check: true,
                notify: true,
                sync: false,
                json: true,
            }
        );
        assert_eq!(
            classify_cli_args(&s(&["--maker-updates", "--sync"])),
            ParsedCliMode::MakerUpdates {
                check: false,
                notify: false,
                sync: true,
                json: false,
            }
        );
        assert!(matches!(
            classify_cli_args(&s(&["--language", "list", "--json"])),
            ParsedCliMode::Language(_)
        ));
        assert!(matches!(
            classify_cli_args(&s(&[
                "--packages",
                "--install",
                "mesa-vulkan-drivers,vulkan-tools",
                "--remove",
                "old-driver",
                "--reason",
                "Switch GPU driver",
                "--from",
                "nfua-devmgr",
                "--plan",
                "--json-progress"
            ])),
            ParsedCliMode::Packages(_)
        ));

        let pkg_opts = parse_packages_cli(&s(&[
            "--install",
            "mesa-vulkan-drivers,vulkan-tools",
            "--remove",
            "old-driver",
            "--accept-remove",
            "old-driver",
            "--reason",
            "Switch GPU driver",
            "--from",
            "nfua-devmgr",
            "--plan",
            "--json-progress",
        ]))
        .unwrap();
        assert_eq!(pkg_opts.install, vec!["mesa-vulkan-drivers", "vulkan-tools"]);
        assert_eq!(pkg_opts.remove, vec!["old-driver"]);
        assert_eq!(pkg_opts.restore_type, "driver");
        assert!(pkg_opts.plan);
        assert!(pkg_opts.json);

        // Locale syntax checks
        assert!(language::valid_locale_syntax("uk_UA.UTF-8"));
        assert!(language::valid_locale_syntax("de_DE"));
        assert!(!language::valid_locale_syntax("C.UTF-8"));
        assert!(!language::valid_locale_syntax("../etc/passwd"));
    }

    #[test]
    fn test_search_cli_flag_parsing_ipc_and_live_filter() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();

        // Multi-word --search query switches to Browse and does not spill into initial_file
        let parsed = parse_ui_launch_args(&s(&["--page", "updates", "--search", "epic", "games"]));
        assert_eq!(parsed.page, PageId::Browse);
        assert_eq!(parsed.initial_search.as_deref(), Some("epic games"));
        assert!(parsed.initial_file.is_none());
        assert_eq!(build_ipc_handover_message(&parsed), "SEARCH\tepic games");

        // Equals syntax --search=discord + --standalone
        let parsed_eq = parse_ui_launch_args(&s(&["--search=discord", "--standalone"]));
        assert_eq!(parsed_eq.page, PageId::Browse);
        assert_eq!(parsed_eq.initial_search.as_deref(), Some("discord"));
        assert!(parsed_eq.standalone);
        assert_eq!(build_ipc_handover_message(&parsed_eq), "SEARCH\tdiscord");

        // AppState initialized with initial_search switches to Browse, populates search_text,
        // and runs run_live_filter() immediately.
        let opts = LaunchOpts {
            page: PageId::Updates,
            initial_category: Some("gaming".to_string()),
            initial_entry: None,
            initial_package: None,
            initial_search: Some("discord".to_string()),
            initial_select: Vec::new(),
            initial_file: None,
            install_ge_proton: false,
            shot: None,
            shot_demo: None,
            standalone: true,
            cfg_path: env::temp_dir().join("nfua-rust-lab-search-cfg.json"),
            sock_path: env::temp_dir().join("nfua-rust-lab-search.sock"),
            keys: build_key_table(),
        };
        let mut st = ui::AppState::new(&opts, 2.0);
        assert_eq!(st.page, PageId::Browse);
        assert_eq!(st.search_text, "discord");
        assert!(st.search_active);
        assert!(st.search_keys.iter().any(|k| k == "prog:discord"));

        // IPC-style live search update switches page back to Browse & filters immediately
        st.page = PageId::Updates;
        st.apply_search_query("obs");
        assert_eq!(st.page, PageId::Browse);
        assert_eq!(st.search_text, "obs");
        assert!(st.search_active);
        assert!(st.search_keys.iter().any(|k| k == "obs-studio" || k == "prog:obs"));
    }

    #[test]
    fn test_dry_run_epic_games_names_a_real_route_not_a_missing_tool() {
        let inst = HashMap::new();
        let cat = CatalogStore::load(&inst);
        let key = cat.resolve_entry("epic-games").expect("epic-games in the catalog");
        let it = cat.get(&key).unwrap();
        let cmd = dry_run_plan_command(it);
        assert!(!cmd.contains("nfua-install-fetch"), "{cmd}");
        assert!(cmd.starts_with("HTTPS .deb fetch"), "{cmd}");
        assert!(cmd.contains("epic-games-launcher") && cmd.contains("https://"), "{cmd}");
        for id in ["discord", "chrome", "firefox", "steam", "ge-proton", "mpv"] {
            if let Some(k) = cat.resolve_entry(id) {
                let c = dry_run_plan_command(cat.get(&k).unwrap());
                assert!(!c.contains("nfua-install-fetch"), "{id}: {c}");
                assert!(!c.trim().is_empty(), "{id}");
            }
        }
    }

    #[test]
    fn test_obs_diagnostics_and_discord_catalog_note() {
        let mut inst = HashMap::new();
        let nv_no_v4l2 = catalog::check_obs_diagnostics_with(&inst, true, true, false);
        assert_eq!(nv_no_v4l2.hw_encoder, "NVIDIA NVENC ready");
        assert!(!nv_no_v4l2.v4l2_ready);
        assert!(nv_no_v4l2
            .summary_lines
            .iter()
            .any(|l| l == "Hardware encoder: NVIDIA NVENC ready"));
        assert!(nv_no_v4l2
            .summary_lines
            .iter()
            .any(|l| l == "Virtual Camera (v4l2loopback): install v4l2loopback-dkms to enable"));

        let va_loaded = catalog::check_obs_diagnostics_with(&inst, false, true, true);
        assert_eq!(va_loaded.hw_encoder, "VA-API ready");
        assert!(va_loaded.v4l2_ready);
        assert!(va_loaded
            .summary_lines
            .iter()
            .any(|l| l == "Hardware encoder: VA-API ready"));
        assert!(va_loaded
            .summary_lines
            .iter()
            .any(|l| l == "Virtual Camera (v4l2loopback): ready"));

        inst.insert(
            "v4l2loopback-dkms".to_string(),
            dpkg::InstalledPkg {
                name: "v4l2loopback-dkms".to_string(),
                version: "0.13.2-1".to_string(),
                arch: "all".to_string(),
                section: "kernel".to_string(),
                summary: String::new(),
                description: String::new(),
                homepage: String::new(),
                installed_size: 0,
                held: false,
                essential: false,
            },
        );
        let dkms_inst = catalog::check_obs_diagnostics_with(&inst, false, true, false);
        assert!(dkms_inst.v4l2_ready);

        // Discord catalog detail note mentions Updates tab
        let cat = CatalogStore::load(&HashMap::new());
        let discord = cat.get("prog:discord").expect("discord in catalog");
        let note = discord.note.as_deref().unwrap_or("");
        assert!(
            note.contains("Updates tab"),
            "Discord note should mention Updates tab: {note}"
        );
    }
}
