//! `nfua-tray-rs` — Native X11 MIT-SHM "Notification Area Icons" window
//! ("Select which icons appear on the taskbar") with 1:1 parity to `nfua-tray`.

mod icons;
mod theme;
mod traycore;
mod ui;

use crate::theme::THEME_TARGET;
use crate::traycore::{load_config, tray_state, BackendKind};
use crate::ui::{run_window, RunOpts};
use nfua_common_rs::theme::{self as common_theme, ThemeMode};
use serde_json::json;
use std::env;
use std::process::ExitCode;

fn print_help() {
    println!(
        "nfua-tray — Select which icons appear on the taskbar\n\n\
         Usage:\n  \
           nfua-tray                   Open the Notification Area Icons window\n  \
           nfua-tray --status [--json] Print the current tray layout\n  \
           nfua-tray --shot FILE       Render window to FILE (PNG) and exit\n  \
           nfua-tray --demo            Use stand-in tray data (offline preview)\n  \
           nfua-tray --theme MODE      Force dark or light look\n  \
           nfua-tray --version         Print version\n  \
           nfua-tray --help            Show this help"
    );
}

fn run_status(as_json: bool) -> ExitCode {
    let Some(st) = tray_state() else {
        if as_json {
            println!(
                "{}",
                json!({
                    "ok": false,
                    "error": "no system tray found (neither nfua-taskbar nor xfce4-panel answers)"
                })
            );
        } else {
            println!("no system tray found (neither nfua-taskbar nor xfce4-panel answers)");
        }
        return ExitCode::from(1);
    };

    let snap = common_theme::current_theme();
    let mode_str = snap.mode(THEME_TARGET).as_str();
    let which_str = THEME_TARGET.as_str();
    let source = match st.backend {
        BackendKind::Taskbar => "nfua-taskbar (live)",
        BackendKind::Xfce => "xfce4-panel / xfconf (live)",
    };
    let cfg = load_config();

    if as_json {
        let apps: serde_json::Map<String, serde_json::Value> = cfg
            .apps
            .iter()
            .map(|(sid, a)| {
                let where_str = if st.shown.contains(sid) {
                    "taskbar"
                } else if st.hidden.contains(sid) {
                    "overflow"
                } else {
                    "auto"
                };
                (
                    sid.clone(),
                    json!({
                        "where": where_str,
                        "title": a.title.as_deref().unwrap_or(""),
                        "desktop": a.desktop.as_deref().unwrap_or("-"),
                    }),
                )
            })
            .collect();
        println!(
            "{}",
            json!({
                "ok": true,
                "theme": mode_str,
                "theme_which": which_str,
                "source": source,
                "hideNew": st.hide_new,
                "shown": st.shown,
                "hidden": st.hidden,
                "plugins": st.extra,
                "apps": apps,
            })
        );
        return ExitCode::SUCCESS;
    }

    println!("look     : {mode_str} (key \"{which_str}\" of the shell-wide theme file)");
    println!("source: {source}");
    println!(
        "new icons hidden: {}",
        if st.hide_new { "True" } else { "False" }
    );
    let shown_str = if st.shown.is_empty() {
        "-".to_string()
    } else {
        st.shown.join(", ")
    };
    let hidden_str = if st.hidden.is_empty() {
        "-".to_string()
    } else {
        st.hidden.join(", ")
    };
    println!("taskbar  : {shown_str}");
    println!("overflow : {hidden_str}");
    println!("plugins  : {}", st.extra.join(", "));
    for (sid, a) in &cfg.apps {
        let where_str = if st.shown.contains(sid) {
            "taskbar"
        } else if st.hidden.contains(sid) {
            "overflow"
        } else {
            "auto"
        };
        let title = a.title.as_deref().unwrap_or("");
        let desktop = a.desktop.as_deref().unwrap_or("-");
        println!("  {sid:32} {where_str:9} {title}  [{desktop}]");
    }
    ExitCode::SUCCESS
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    std::process::Termination::report(__nfua_orig_main())
}

fn __nfua_orig_main() -> ExitCode  {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut want_status = false;
    let mut as_json = false;
    let mut opts = RunOpts::default();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_help();
                return ExitCode::SUCCESS;
            }
            "-V" | "--version" => {
                println!("nfua-tray {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            "--status" => want_status = true,
            "--json" => as_json = true,
            "--demo" => opts.demo = true,
            "--shot" => {
                if let Some(p) = args.get(i + 1) {
                    opts.shot_path = Some(p.clone());
                    i += 1;
                } else {
                    eprintln!("nfua-tray: --shot requires a file path");
                    return ExitCode::from(2);
                }
            }
            "--theme" => {
                if let Some(m) = args.get(i + 1) {
                    opts.force_mode = ThemeMode::from_str_opt(m);
                    i += 1;
                } else {
                    eprintln!("nfua-tray: --theme requires dark or light");
                    return ExitCode::from(2);
                }
            }
            _ => {}
        }
        i += 1;
    }

    if want_status {
        return run_status(as_json);
    }

    match run_window(opts) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("nfua-tray: {e}");
            ExitCode::from(1)
        }
    }
}

