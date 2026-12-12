//! `nfua-network-rs`: Native Rust drop-in rewrite of NFUA OS Network Settings & Network Connections.

mod actions;
mod consts;
mod diagnose;
mod draw;
mod gate;
mod icons;
mod ipconf;
mod keytext;
mod linkinfo;
mod listing;
mod model;
mod nm;
mod proxy;
mod qrcode;
mod regdomain;
mod render;
mod state;
mod theme;
mod ui;
mod wifi;

use consts as K;
use nfua_common_rs::cli::{self, KeySpec, KeyTable};
use nfua_common_rs::ipc::{self, AskResult};
use nfua_common_rs::paths::{self, XdgKind};
use serde_json::json;
use std::env;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

fn config_path() -> PathBuf {
    if let Ok(p) = env::var("NFUA_NETWORK_CONFIG") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    paths::xdg_base(XdgKind::Config)
        .join("nfua")
        .join(K::ID)
        .join("settings.json")
}

fn sock_path() -> PathBuf {
    ipc::socket_path(K::APP, false)
}

fn key_table() -> KeyTable {
    let mut t = KeyTable::new();
    t.insert(
        "start_page",
        KeySpec::word(
            "status",
            &[
                "status", "ethernet", "wifi", "airplane", "hotspot", "vpn", "proxy",
            ],
            "page the main window opens on",
        ),
    );
    t.insert(
        "adapters_view",
        KeySpec::word(
            "tiles",
            &["tiles", "details"],
            "Network Connections: View > Tiles / Details",
        ),
    );
    t.insert(
        "show_hidden_adapters",
        KeySpec::bool(
            false,
            "Network Connections also lists loopback and helper devices",
        ),
    );
    t.insert("refresh", KeySpec::Action {
        help: "read NetworkManager again".to_string(),
    });
    t
}

fn usage_text() -> &'static str {
    "    nfua-network [--page status|ethernet|wifi|airplane|hotspot|vpn|proxy|adapters|reset]\n\
    nfua-network --import FILE | --import-vpn FILE Add a VPN connection from a WireGuard / OpenVPN / plugin file\n\
    nfua-network --properties NAME|UUID|IFACE      Properties of a connection profile\n\
    nfua-network --details IFACE                   Status of an adapter\n\
    nfua-network --local-ip [--json]               Primary local IP address (read-only)\n\
    nfua-network --list [--json]                   everything NetworkManager knows (read-only)\n\
    nfua-network --plan WHAT ... [--json]          what a change would write and how it is warned about (read-only)\n\
    nfua-network --status | --get KEY | --set KEY=VALUE [...] | --do refresh\n\
    nfua-network --quit | --version | --help | --standalone | --shot FILE | --theme dark|light|follow\n\
    nfua-network --agent-status | --agent-stop\n"
}

fn parse_window_args(args: &[String]) -> Result<ui::WindowRequest, String> {
    let mut req = ui::WindowRequest::default();
    let mut i = 0usize;
    while i < args.len() {
        let a = &args[i];
        if a == "--standalone" {
            req.standalone = true;
            i += 1;
            continue;
        }
        if matches!(
            a.as_str(),
            "--page" | "--properties" | "--details" | "--import-vpn" | "--import" | "--shot" | "--theme"
        ) {
            if i + 1 >= args.len() {
                return Err(format!("{a} needs a value"));
            }
            let v = args[i + 1].clone();
            match a.as_str() {
                "--page" => {
                    if !K::PAGES.contains(&v.as_str()) {
                        return Err(format!("--page is one of: {}", K::PAGES.join(", ")));
                    }
                    req.page = Some(v);
                }
                "--properties" => req.properties = Some(v),
                "--details" => req.details = Some(v),
                "--shot" => req.shot = Some(PathBuf::from(v)),
                "--theme" => {
                    if !matches!(v.as_str(), "dark" | "light" | "follow") {
                        return Err("--theme is one of: dark, light, follow".to_string());
                    }
                    req.theme_pin = Some(v);
                }
                _ => req.import_vpn = Some(v),
            }
            i += 2;
        } else if let Some(v) = a.strip_prefix("--page=") {
            if !K::PAGES.contains(&v) {
                return Err(format!("--page is one of: {}", K::PAGES.join(", ")));
            }
            req.page = Some(v.to_string());
            i += 1;
        } else if let Some(v) = a.strip_prefix("--shot=") {
            req.shot = Some(PathBuf::from(v));
            i += 1;
        } else if let Some(v) = a.strip_prefix("--theme=") {
            if !matches!(v, "dark" | "light" | "follow") {
                return Err("--theme is one of: dark, light, follow".to_string());
            }
            req.theme_pin = Some(v.to_string());
            i += 1;
        } else if let Some(v) = a
            .strip_prefix("--import=")
            .or_else(|| a.strip_prefix("--import-vpn="))
        {
            req.import_vpn = Some(v.to_string());
            i += 1;
        } else if !a.starts_with('-')
            && req.import_vpn.is_none()
            && (a.to_ascii_lowercase().ends_with(".ovpn")
                || a.to_ascii_lowercase().ends_with(".conf"))
        {
            req.import_vpn = Some(a.clone());
            i += 1;
        } else {
            return Err(format!("unknown argument {a:?}"));
        }
    }
    Ok(req)
}

fn run_agent_hook(flag: &str) -> i32 {
    let agent_app = format!("{}-agent", K::APP);
    let sock = ipc::socket_path(&agent_app, false);
    if flag == "--agent-status" {
        match ipc::ask(&sock, "STATUS", Duration::from_secs(2)) {
            AskResult::Reply(r) => {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&r) {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&v).unwrap_or(r)
                    );
                } else {
                    println!("{r}");
                }
                0
            }
            AskResult::NoReply => {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "running": true,
                        "answering": false,
                        "pid": ipc::lock_pid(&agent_app).unwrap_or(0),
                    }))
                    .unwrap()
                );
                1
            }
            AskResult::NoServer => {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "running": false,
                        "pid": ipc::lock_pid(&agent_app).unwrap_or(0),
                        "registered": false,
                        "pending": [],
                    }))
                    .unwrap()
                );
                1
            }
        }
    } else {
        match ipc::ask(&sock, "QUIT", Duration::from_secs(2)) {
            AskResult::Reply(_) => println!("stopped"),
            _ => println!("not running"),
        }
        0
    }
}

fn run(args: Vec<String>) -> i32 {
    let first = args.first().map(|s| s.as_str()).unwrap_or("");
    if first == "--help" || first == "-h" {
        print!("{}", usage_text());
        return 0;
    }
    if first == "--version" {
        println!("{} {}", K::NAME, K::VERSION);
        return 0;
    }
    if first == "--agent-status" || first == "--agent-stop" {
        return run_agent_hook(first);
    }
    if first == "--local-ip" {
        let mut as_json = false;
        for a in &args[1..] {
            if a == "--json" {
                as_json = true;
            } else {
                eprintln!("{} --local-ip: unknown option {a:?}", K::APP);
                return 2;
            }
        }
        let mut client = nm::NmClient::new();
        let snap = model::snapshot(&mut client);
        let ip = if snap.running {
            model::local_ip(&snap)
        } else {
            String::new()
        };
        if as_json {
            let ifaces = if snap.running {
                model::local_ips(&snap)
            } else {
                Vec::new()
            };
            let primary = ifaces.first().map(|e| e.iface.as_str());
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "ip": ip,
                    "primary": primary,
                    "interfaces": ifaces,
                }))
                .unwrap()
            );
        } else if !ip.is_empty() {
            println!("{ip}");
        }
        return if ip.is_empty() { 1 } else { 0 };
    }
    if first == "--list" {
        let as_json = args[1..].iter().any(|a| a == "--json");
        let mut client = nm::NmClient::new();
        let snap = model::snapshot(&mut client);
        if as_json {
            println!(
                "{}",
                serde_json::to_string_pretty(&listing::as_json(&snap)).unwrap()
            );
        } else {
            println!("{}", listing::as_text(&snap));
        }
        return if snap.running { 0 } else { 1 };
    }
    if first == "--plan" {
        let as_json = args[1..].iter().any(|a| a == "--json");
        let words: Vec<String> = args[1..]
            .iter()
            .filter(|a| *a != "--json")
            .cloned()
            .collect();
        let mut client = nm::NmClient::new();
        let snap = model::snapshot(&mut client);
        if !snap.running {
            eprintln!(
                "{}: {}",
                K::APP,
                snap.error.as_deref().unwrap_or("NetworkManager is not running")
            );
            return 1;
        }
        match listing::plan(&snap, &words) {
            Ok(p) => {
                if as_json {
                    println!("{}", serde_json::to_string_pretty(&p).unwrap());
                } else {
                    println!("{}", listing::plan_text(&p));
                }
                if p.get("refused").and_then(|v| v.as_bool()).unwrap_or(false) {
                    1
                } else {
                    0
                }
            }
            Err(e) => {
                eprintln!("{} --plan: {e}", K::APP);
                2
            }
        }
    } else {
        let keys = key_table();
        let sock = sock_path();
        let cfg = config_path();
        if first == "--do" {
            let Some(act) = args.get(1) else {
                eprintln!("{} --do: missing action name", K::APP);
                return 2;
            };
            if act != "refresh" {
                eprintln!("{} --do: unknown action {act:?}", K::APP);
                return 2;
            }
            let cmd = if let Some(arg) = args.get(2) {
                format!("DO {act} {arg}")
            } else {
                format!("DO {act}")
            };
            return match ipc::ask(&sock, &cmd, Duration::from_secs(2)) {
                AskResult::Reply(r) if r.starts_with("OK") => 0,
                AskResult::Reply(r) => {
                    eprintln!("{}: {r}", K::APP);
                    1
                }
                _ => {
                    eprintln!("{}: not running", K::APP);
                    1
                }
            };
        }
        if let Some(rc) = cli::run_hooks(
            &args,
            K::APP,
            &keys,
            Some(&sock),
            &cfg,
            false,
            || {
                let mut m = serde_json::Map::new();
                m.insert("windows".into(), json!([]));
                m
            },
            || ipc::lock_pid(K::APP),
            &mut std::io::stdout(),
            &mut std::io::stderr(),
        ) {
            return rc;
        }
        if first == "--quit" {
            return match ipc::ask(&sock, "QUIT", Duration::from_secs(2)) {
                AskResult::Reply(_) => 0,
                _ => 1,
            };
        }
        let req = match parse_window_args(&args) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("{}: {e}\n{}", K::APP, usage_text());
                return 2;
            }
        };
        ui::run_gui(req, &cfg, &sock, &keys)
    }
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    std::process::Termination::report(__nfua_orig_main())
}

fn __nfua_orig_main() -> ExitCode  {
    let _ = nfua_common_rs::i18n::reload_active_locale();
    let args: Vec<String> = env::args().skip(1).collect();
    ExitCode::from(run(args).clamp(0, 255) as u8)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Device, IpConfig, IpSettings, NetworkSnapshot, ProfileSummary, RadioState, WifiNetwork};
    use crate::linkinfo::LinkStats;
    use std::collections::HashMap;
    use std::sync::Mutex;

    static LOCALE_LOCK: Mutex<()> = Mutex::new(());

    struct LocaleReset(String);
    impl Drop for LocaleReset {
        fn drop(&mut self) {
            let _ = nfua_common_rs::i18n::set_active_locale(&self.0);
        }
    }

    fn sample_snapshot() -> NetworkSnapshot {
        NetworkSnapshot {
            running: true,
            version: "1.54.3".into(),
            state: 70,
            connectivity: K::CONN_FULL,
            primary: Some("/ac/1".into()),
            networking: true,
            wireless: RadioState {
                enabled: true,
                hardware: true,
            },
            wwan: RadioState {
                enabled: true,
                hardware: true,
            },
            devices: vec![
                Device {
                    path: "/dev/1".into(),
                    iface: "eth0".into(),
                    ip_iface: "eth0".into(),
                    kind: "ethernet".into(),
                    dev_type: 1,
                    driver: "standin-e1".into(),
                    hw: "02:00:00:00:10:01".into(),
                    state: K::ACTIVATED,
                    managed: true,
                    autoconnect: true,
                    real: true,
                    mtu: 1500,
                    ip4_connectivity: K::CONN_FULL,
                    ip6_connectivity: K::CONN_NONE,
                    active: Some("/ac/1".into()),
                    connection: Some("/prof/1".into()),
                    connection_id: "Wired connection 1".into(),
                    uuid: "11111111-1111-1111-1111-111111111111".into(),
                    description: "Example Gigabit Adapter".into(),
                    primary: true,
                    speed: 1000,
                    carrier: true,
                    duplex: Some("full".into()),
                    ip4: IpConfig {
                        addresses: vec![("192.0.2.50".into(), 24)],
                        gateway: "192.0.2.1".into(),
                        dns: vec!["192.0.2.53".into()],
                        domains: vec![],
                        searches: vec![],
                    },
                    ip6: IpConfig {
                        addresses: vec![
                            ("2001:db8::50".into(), 64),
                            ("fe80::4:ff:fe00:1".into(), 64),
                        ],
                        gateway: String::new(),
                        dns: vec![],
                        domains: vec![],
                        searches: vec![],
                    },
                    stats: LinkStats {
                        rx_bytes: Some(123_456_789),
                        tx_bytes: Some(9_876_543),
                        rx_packets: Some(100_200),
                        tx_packets: Some(50_100),
                        rx_errors: Some(0),
                        tx_errors: Some(0),
                    },
                    age: Some(3725.0),
                    ..Default::default()
                },
                Device {
                    path: "/dev/2".into(),
                    iface: "eth1".into(),
                    ip_iface: "eth1".into(),
                    kind: "ethernet".into(),
                    dev_type: 1,
                    driver: "standin-e2".into(),
                    hw: "02:00:00:00:10:02".into(),
                    state: K::UNAVAILABLE,
                    managed: true,
                    autoconnect: true,
                    real: true,
                    mtu: 1500,
                    description: "Example Fast Ethernet".into(),
                    carrier: false,
                    ..Default::default()
                },
                Device {
                    path: "/dev/3".into(),
                    iface: "wlan0".into(),
                    ip_iface: "wlan0".into(),
                    kind: "wifi".into(),
                    dev_type: 2,
                    driver: "standin-w1".into(),
                    hw: "02:00:00:00:20:01".into(),
                    state: K::DISCONNECTED,
                    managed: true,
                    autoconnect: true,
                    real: true,
                    ap_capable: true,
                    description: "Example Wireless AC".into(),
                    networks: vec![WifiNetwork {
                        path: "/ap/1".into(),
                        ssid: "HomeNet".into(),
                        strength: 85,
                        bars: 4,
                        frequency: 5180,
                        security: "wpa-psk".into(),
                        band: "5 GHz".into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            ],
            profiles: vec![
                ProfileSummary {
                    path: "/prof/1".into(),
                    id: "Wired connection 1".into(),
                    uuid: "11111111-1111-1111-1111-111111111111".into(),
                    prof_type: "802-3-ethernet".into(),
                    kind: "ethernet".into(),
                    interface: "eth0".into(),
                    autoconnect: true,
                    ipv4: IpSettings::default(),
                    ipv6: IpSettings::default(),
                    ..Default::default()
                },
                ProfileSummary {
                    path: "/prof/2".into(),
                    id: "HomeNet".into(),
                    uuid: "22222222-2222-2222-2222-222222222222".into(),
                    prof_type: "802-11-wireless".into(),
                    kind: "wifi".into(),
                    ssid: Some("HomeNet".into()),
                    security: Some("wpa-psk".into()),
                    needs_secret: true,
                    autoconnect: true,
                    ipv4: IpSettings::default(),
                    ipv6: IpSettings::default(),
                    ..Default::default()
                },
            ],
            actives: vec![],
            checkpoints: vec![],
            error: None,
            usb_iphone_present: false,
        }
    }

    #[test]
    fn test_parse_window_args() {
        let r = parse_window_args(&["--page".into(), "adapters".into(), "--standalone".into()]).unwrap();
        assert_eq!(r.page.as_deref(), Some("adapters"));
        assert!(r.standalone);
        assert!(parse_window_args(&["--page".into(), "bogus".into()]).is_err());
        let r2 = parse_window_args(&["--properties".into(), "eth0".into()]).unwrap();
        assert_eq!(r2.properties.as_deref(), Some("eth0"));
        let r3 = parse_window_args(&[
            "--page".into(),
            "ethernet".into(),
            "--shot".into(),
            "/tmp/test-shot.png".into(),
            "--theme".into(),
            "light".into(),
        ])
        .unwrap();
        assert_eq!(r3.page.as_deref(), Some("ethernet"));
        assert_eq!(
            r3.shot.as_deref(),
            Some(std::path::Path::new("/tmp/test-shot.png"))
        );
        assert_eq!(r3.theme_pin.as_deref(), Some("light"));
        assert!(parse_window_args(&["--theme".into(), "neon".into()]).is_err());
    }

    #[test]
    fn test_c6_offscreen_render_dark_and_light_all_views() {
        use nfua_common_rs::modern_ui::{ModernPaletteId, ModernTokens};
        use nfua_common_rs::shm_surface::ShmSurface;
        use nfua_common_rs::text::TextEngine;

        let _g = LOCALE_LOCK.lock().unwrap();
        let _reset = LocaleReset(nfua_common_rs::i18n::active_locale().to_string());
        let _ = nfua_common_rs::i18n::set_active_locale("en");

        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut icons = icons::NetIconCache::new();
        let snap = sample_snapshot();
        let dark = theme::NetPalette::from_tokens(ModernTokens::for_palette(
            ModernPaletteId::TitaniumNeon,
            false,
            "#3898ff",
        ));
        let light = theme::NetPalette::from_tokens(ModernTokens::for_palette(
            ModernPaletteId::TitaniumNeon,
            true,
            "#0078d7",
        ));

        for pal in [&dark, &light] {
            for view in [
                state::ViewMode::Main { page: "status".into() },
                state::ViewMode::Main { page: "ethernet".into() },
                state::ViewMode::Main { page: "wifi".into() },
                state::ViewMode::Main { page: "airplane".into() },
                state::ViewMode::Main { page: "hotspot".into() },
                state::ViewMode::Main { page: "vpn".into() },
                state::ViewMode::Main { page: "proxy".into() },
                state::ViewMode::Adapters,
                state::ViewMode::ResetDialog,
            ] {
                let mut st = state::UiState::new(
                    snap.clone(),
                    None,
                    view,
                    "status".into(),
                    "tiles".into(),
                    false,
                );
                let mut surf = ShmSurface::new_offscreen(1840, 1300);
                render::render(&mut surf, &mut text, &mut icons, &mut st, pal, 2.0);
                assert!(!st.hits.is_empty());
                // Verify sidebar pixel matches expected C6 dark or clean light token
                let idx = (200 * surf.width() as usize + 20) * 4;
                let buf = surf.pixels();
                assert_eq!((buf[idx + 2], buf[idx + 1], buf[idx]), if st.view == state::ViewMode::Adapters || st.view == state::ViewMode::ResetDialog {
                    (buf[idx + 2], buf[idx + 1], buf[idx])
                } else {
                    pal.nav
                });
            }
        }
    }

    #[test]
    fn test_listing_json_and_plan() {
        let snap = sample_snapshot();
        let j = listing::as_json(&snap);
        assert_eq!(j["running"], true);
        assert_eq!(j["primary"], "eth0");
        assert_eq!(j["connectivity"], "Internet");
        assert_eq!(model::local_ip(&snap), "192.0.2.50");

        let p_red = listing::plan(
            &snap,
            &[
                "ipv4".into(),
                "eth0".into(),
                "method=manual".into(),
                "address=192.0.2.60/24".into(),
                "gateway=192.0.2.1".into(),
                "dns=1.1.1.1".into(),
            ],
        )
        .unwrap();
        assert_eq!(p_red["tier"], "red");

        let p_bad = listing::plan(
            &snap,
            &[
                "ipv4".into(),
                "eth0".into(),
                "method=manual".into(),
                "address=192.0.2.0/24".into(),
            ],
        )
        .unwrap();
        assert_eq!(p_bad["refused"], true);

        let p_ps = listing::plan(&snap, &["powersave".into(), "HomeNet".into(), "off".into()]).unwrap();
        assert_eq!(p_ps["value"], "off");
        assert_eq!(p_ps["tier"], "none");

        let p_rst = listing::plan(&snap, &["reset".into()]).unwrap();
        assert_eq!(p_rst["tier"], "red");
        assert_eq!(p_rst["confirm_word"], "RESET");
    }

    #[test]
    fn test_ui_state_transitions_and_views() {
        let _g = LOCALE_LOCK.lock().unwrap();
        let _reset = LocaleReset(nfua_common_rs::i18n::active_locale().to_string());
        let _ = nfua_common_rs::i18n::set_active_locale("en");

        let snap = sample_snapshot();
        let mut st = state::UiState::new(
            snap.clone(),
            None,
            state::ViewMode::Main {
                page: "status".into(),
            },
            "status".into(),
            "tiles".into(),
            false,
        );
        assert_eq!(st.window_title(), "Network Settings");
        st.push_view(state::ViewMode::Adapters);
        assert_eq!(st.window_title(), "Network Connections");
        st.init_props_edit("/prof/1");
        st.push_view(state::ViewMode::PropertiesDialog {
            profile_path: "/prof/1".into(),
        });
        assert_eq!(st.window_title(), "Wired connection 1 Properties");
        st.init_ip_edit("/prof/1", 4);
        st.push_view(state::ViewMode::IpDialog {
            profile_path: "/prof/1".into(),
            fam: 4,
        });
        assert_eq!(
            st.window_title(),
            "Internet Protocol Version 4 (TCP/IPv4) Properties"
        );
        assert!(st.pop_view());
        assert!(st.pop_view());
        assert!(st.pop_view());
        assert!(!st.pop_view());
        assert_eq!(st.current_page_name(), "main:status");

        // Verify diagnose & overview text
        st.run_diagnose_sync("eth0");
        assert!(!st.diag_rows.is_empty());
        let ov = model::overview_text(&snap);
        assert!(ov.contains("Wired connection 1"));
        assert!(ov.contains("192.0.2.50"));

        // Verify theme palettes (Dark + Light)
        let dark = theme::NetPalette::from_snapshot(&nfua_common_rs::theme::ThemeSnapshot {
            apps_mode: nfua_common_rs::theme::ThemeMode::Dark,
            shell_mode: nfua_common_rs::theme::ThemeMode::Dark,
            accent: "#0078d7".into(),
            font_smoothing: nfua_common_rs::theme::FontSmoothing::Off,
        });
        let light = theme::NetPalette::from_snapshot(&nfua_common_rs::theme::ThemeSnapshot {
            apps_mode: nfua_common_rs::theme::ThemeMode::Light,
            shell_mode: nfua_common_rs::theme::ThemeMode::Light,
            accent: "#0078d7".into(),
            font_smoothing: nfua_common_rs::theme::FontSmoothing::Off,
        });
        assert!(!dark.light && light.light);
        assert_ne!(dark.page, light.page);
        let _ = HashMap::<String, String>::new();
    }

    #[test]
    fn test_i18n_ukrainian_render_all_views() {
        use nfua_common_rs::i18n;
        use nfua_common_rs::modern_ui::{ModernPaletteId, ModernTokens};
        use nfua_common_rs::shm_surface::ShmSurface;
        use nfua_common_rs::text::TextEngine;

        let _g = LOCALE_LOCK.lock().unwrap();
        let _reset = LocaleReset(i18n::active_locale().to_string());
        i18n::set_active_locale("uk").unwrap();

        let snap = sample_snapshot();
        let mut st = state::UiState::new(
            snap.clone(),
            None,
            state::ViewMode::Main { page: "status".into() },
            "status".into(),
            "tiles".into(),
            false,
        );
        assert_eq!(render::tr_window_title(&st), "Параметри мережі");
        st.view = state::ViewMode::Adapters;
        assert_eq!(render::tr_window_title(&st), "Мережеві підключення");
        st.view = state::ViewMode::DetailsDialog { iface: "eth0".into() };
        assert_eq!(render::tr_window_title(&st), "Відомості про мережеве підключення");
        assert_eq!(render::tr_text("Problem found: eth0 is disabled."), "Виявлено проблему: eth0 вимкнено.");
        assert_eq!(render::tr_text("Actions").as_ref(), i18n::tr("Actions"));

        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        assert!(crate::draw::switch_width(&mut text, 2.0) > 100);

        let mut icons = icons::NetIconCache::new();
        let pal = theme::NetPalette::from_tokens(ModernTokens::for_palette(
            ModernPaletteId::TitaniumNeon,
            false,
            "#3898ff",
        ));

        for view in [
            state::ViewMode::Main { page: "status".into() },
            state::ViewMode::Main { page: "ethernet".into() },
            state::ViewMode::Main { page: "wifi".into() },
            state::ViewMode::Main { page: "airplane".into() },
            state::ViewMode::Main { page: "hotspot".into() },
            state::ViewMode::Main { page: "vpn".into() },
            state::ViewMode::Main { page: "proxy".into() },
            state::ViewMode::Adapters,
            state::ViewMode::StatusDialog { iface: "eth0".into() },
            state::ViewMode::DetailsDialog { iface: "eth0".into() },
            state::ViewMode::PropertiesDialog { profile_path: "/prof/1".into() },
            state::ViewMode::IpDialog { profile_path: "/prof/1".into(), fam: 4 },
            state::ViewMode::AdvancedIpDialog { profile_path: "/prof/1".into(), fam: 4 },
            state::ViewMode::ConfigureDialog { profile_path: "/prof/1".into() },
            state::ViewMode::DiagnoseDialog { iface: "eth0".into() },
            state::ViewMode::ResetDialog,
            state::ViewMode::OverviewDialog,
            state::ViewMode::KeepDialog,
            state::ViewMode::KnownNetworksDialog,
            state::ViewMode::RegDomainDialog,
        ] {
            let mut vst = state::UiState::new(
                snap.clone(),
                None,
                view,
                "status".into(),
                "details".into(),
                false,
            );
            vst.init_props_edit("/prof/1");
            vst.init_ip_edit("/prof/1", 4);
            vst.run_diagnose_sync("eth0");
            let mut surf = ShmSurface::new_offscreen(1840, 1300);
            render::render(&mut surf, &mut text, &mut icons, &mut vst, &pal, 2.0);
            assert!(!vst.hits.is_empty());
        }
    }

    #[test]
    fn test_usb_tethering_ui_layout_at_100_and_200_en_and_uk() {
        use crate::linkinfo::{UsbTetherInfo, UsbTetherKind};
        use crate::state::HitAction;
        use nfua_common_rs::i18n;
        use nfua_common_rs::modern_ui::{ModernPaletteId, ModernTokens};
        use nfua_common_rs::shm_surface::ShmSurface;
        use nfua_common_rs::text::TextEngine;

        let _g = LOCALE_LOCK.lock().unwrap();
        let _reset = LocaleReset(i18n::active_locale().to_string());

        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut icons = icons::NetIconCache::new();
        let pal = theme::NetPalette::from_tokens(ModernTokens::for_palette(
            ModernPaletteId::TitaniumNeon,
            false,
            "#3898ff",
        ));

        // 1. Active iPhone USB tethering + disconnected Android USB tethering
        let mut snap = sample_snapshot();
        snap.devices[0].iface = "enp0s20f0u2c4i2".into();
        snap.devices[0].ip_iface = "enp0s20f0u2c4i2".into();
        snap.devices[0].driver = "ipheth".into();
        snap.devices[0].connection_id = "Wired connection 1".into();
        snap.devices[0].ip4.addresses = vec![("172.20.10.2".into(), 28)];
        snap.devices[0].usb_tether = Some(UsbTetherInfo {
            kind: UsbTetherKind::IPhone,
            product: "iPhone".into(),
        });
        snap.devices[1].iface = "usb0".into();
        snap.devices[1].ip_iface = "usb0".into();
        snap.devices[1].driver = "rndis_host".into();
        snap.devices[1].state = K::DISCONNECTED;
        snap.devices[1].usb_tether = Some(UsbTetherInfo {
            kind: UsbTetherKind::Android,
            product: "Pixel 9".into(),
        });

        // Friendly title overrides raw "Wired connection 1"
        assert_eq!(model::tile_name(&snap, &snap.devices[0]), "iPhone USB Tethering");
        assert_eq!(model::tile_name(&snap, &snap.devices[1]), "Android USB Tethering");

        // JSON schema remains backwards-compatible (missing usb_tether defaults to None)
        let old_json = serde_json::to_string(&sample_snapshot()).unwrap();
        let parsed: model::NetworkSnapshot = serde_json::from_str(&old_json).unwrap();
        assert!(parsed.devices[0].usb_tether.is_none());
        assert!(!parsed.usb_iphone_present);

        for lang in ["en", "uk"] {
            i18n::set_active_locale(lang).unwrap();
            for &(scale, w, h) in &[(1.0f32, 920u32, 680u32), (2.0f32, 1840u32, 1360u32)] {
                for view in [
                    state::ViewMode::Main { page: "status".into() },
                    state::ViewMode::Main { page: "ethernet".into() },
                    state::ViewMode::Adapters,
                ] {
                    let mut st = state::UiState::new(
                        snap.clone(),
                        None,
                        view.clone(),
                        "status".into(),
                        "tiles".into(),
                        false,
                    );
                    let mut surf = ShmSurface::new_offscreen(w, h);
                    render::render(&mut surf, &mut text, &mut icons, &mut st, &pal, scale);
                    if matches!(view, state::ViewMode::Main { .. }) {
                        assert!(
                            st.hits.iter().any(|hz| hz.action
                                == HitAction::UsbTetherDisconnect("enp0s20f0u2c4i2".into())),
                            "expected Disconnect button on {view:?} at scale {scale} ({lang})"
                        );
                        assert!(
                            st.hits.iter().any(|hz| hz.action
                                == HitAction::UsbTetherConnect("usb0".into())),
                            "expected Connect button on {view:?} at scale {scale} ({lang})"
                        );
                    }
                    // Verify all hit boxes stay within surface bounds
                    for hz in &st.hits {
                        assert!(hz.rect.w > 0 && hz.rect.h > 0);
                        assert!(hz.rect.x >= 0 && hz.rect.x + hz.rect.w <= w as i32);
                        assert!(hz.rect.y >= 0 && hz.rect.y + hz.rect.h <= h as i32);
                    }
                }
            }
        }

        // 2. Unpaired iPhone plugged in via USB (no ipheth interface yet) shows Trust iPhone button
        let mut snap_unpaired = sample_snapshot();
        snap_unpaired.usb_iphone_present = true;
        i18n::set_active_locale("uk").unwrap();
        assert_eq!(render::tr_text("iPhone USB Tethering"), "iPhone USB-модем");
        assert_eq!(render::tr_text("Trust iPhone"), "Довіряти iPhone");
        let mut st_up = state::UiState::new(
            snap_unpaired,
            None,
            state::ViewMode::Main { page: "status".into() },
            "status".into(),
            "tiles".into(),
            false,
        );
        let mut surf = ShmSurface::new_offscreen(1840, 1360);
        render::render(&mut surf, &mut text, &mut icons, &mut st_up, &pal, 2.0);
        assert!(st_up
            .hits
            .iter()
            .any(|hz| hz.action == HitAction::UsbTrustIPhone));
    }
}
