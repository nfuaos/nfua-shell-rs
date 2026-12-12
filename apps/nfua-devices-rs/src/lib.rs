//! `nfua-devices-rs`: Native 1:1 Rust rewrite of NFUA OS Devices and Printers.
//!
//! Full 1:1 parity with `nfua-devices`:
//! - Four device groups: Devices, Printers, Found on the network, Unspecified
//! - Native hardware/sysfs/EDID/udev scanner, BlueZ, UDisks2, CUPS, Avahi, GVfs
//! - All CLI flags (`--printers`, `--list [--json]`, `--plan`, `--watch [--once]`,
//!   `--status`, `--get`, `--set`, `--do refresh`, `--keys`, `--quit`, `--standalone`)
//! - Dark & Light shell themes, 100–200% HiDPI zero-flicker MIT-SHM rendering
//! - Fail-closed agent-session / harness / `$NFUA_DEVICES_READONLY` safety gates

mod actions;
mod cups;
mod dbus_ops;
mod dialogs_ui;
mod eject;
mod gate;
pub mod hotplug;
mod hw;
mod hwwatch;
mod icons;
mod phones;
mod removable;
mod troubleshoot;
mod ui;

use dbus_ops::APP;
use hw::Page;
use nfua_common_rs::cli;
use nfua_common_rs::i18n;
use nfua_common_rs::ipc::{self, AskResult, InstanceLock};
use nfua_common_rs::paths;
use nfua_common_rs::theme::{self, ThemeTarget};
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::env;
use std::fs::OpenOptions;
use std::io;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::process;
use std::time::Duration;

const HELP: &str = "\
Devices and Printers (NFUA OS): one picture per device, grouped into Devices, Printers and
Unspecified, with Add a device (Bluetooth), Add a printer, See what's printing, Eject, Remove
device, Set as default printer, Properties and Troubleshoot.

    nfua-devices                     open the page (a second start brings the open window up)
    nfua-devices --printers          open it at the Printers group
    nfua-devices --standalone        run a standalone window without single-instance handover
    nfua-devices --list [--json]     every tile without a window (read-only)
    nfua-devices --plan ACTION TILE [ARG]   (printing-on / printing-off: any TILE, e.g. -)
                                     what an action would do (dry run; also says whether this
                                     process may change anything)
    nfua-devices --watch             stay running: \"Printer ready: NAME\" the first time a printer
                                     is announced on the network or by ipp-usb (autostarted)
    nfua-devices --watch --once      look once, notify new printers, exit
    nfua-devices --removable [--json]     removable USB drives that can be ejected (read-only)
    nfua-devices --eject DEV [--dry-run]  flush, unmount and power off a removable USB drive
    nfua-devices --watch-hardware    stay running: restore the saved display mode and the default
                                     sound output after a monitor was switched off and on
    nfua-devices --hw-status         JSON: saved and live display mode, what would be done (read-only)
    nfua-devices --status            JSON: running, pid, visible, counts, theme
    nfua-devices --do refresh        read everything again in the open window
    nfua-devices --quit              close the open window";

fn stopped_state() -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("visible".into(), Value::Bool(false));
    for (k, v) in theme::status_fields(ThemeTarget::Apps) {
        m.insert(k, v);
    }
    m
}

fn run_plan(args: &[String]) -> i32 {
    if args.len() < 2 {
        eprintln!(
            "{APP}: --plan ACTION TILE [ARG]  (actions: {})",
            actions::ACTIONS.join(", ")
        );
        return 2;
    }
    let action = args[0].as_str();
    let target = args[1].as_str();
    let extra = args.get(2).map(String::as_str).unwrap_or("");
    let page = Page::read_live();
    let tile = if actions::NO_TILE_ACTIONS.contains(&action) {
        None
    } else {
        page.find(target)
    };
    let res = actions::plan(action, tile, extra, Some(&page));
    println!(
        "{}",
        serde_json::to_string_pretty(&res.as_json()).unwrap_or_else(|_| "{}".into())
    );
    if res.possible { 0 } else { 1 }
}

fn printer_has_queue(p: &dbus_ops::FoundPrinter) -> bool {
    if cups::service_state().0 != "on" {
        return false;
    }
    let Ok((0, text)) = cups::run_cmd("lpstat", &["-e"]) else {
        return false;
    };
    let want = cups::queue_name(&p.name).to_ascii_lowercase();
    text.lines()
        .map(|l| l.trim().to_ascii_lowercase())
        .any(|l| l == want)
}

fn watch_tell(found: &[dbus_ops::FoundPrinter]) -> Vec<dbus_ops::FoundPrinter> {
    let on = cups::service_state().0 == "on";
    let browsed = if on {
        dbus_ops::systemd_cups_units()
            .get("cups-browsed.service")
            .map(|u| u.active == "active")
            .unwrap_or(false)
    } else {
        false
    };
    let queued: Vec<dbus_ops::FoundPrinter> = found
        .iter()
        .filter(|p| printer_has_queue(p))
        .cloned()
        .collect();
    let queued_ids: HashSet<String> = queued.iter().map(dbus_ops::printer_seen_key).collect();
    let list: Vec<dbus_ops::FoundPrinter> = if !browsed {
        dbus_ops::mark_first_time(&queued);
        found
            .iter()
            .filter(|p| !queued_ids.contains(&dbus_ops::printer_seen_key(p)))
            .cloned()
            .collect()
    } else {
        found.to_vec()
    };
    dbus_ops::notify_printers_found(&list, on, &queued_ids)
}

fn run_watch(args: &[String]) -> i32 {
    if args.iter().any(|a| a == "--once") {
        let st = dbus_ops::avahi_state(Duration::from_secs(3));
        if !st.ok {
            eprintln!("{APP} --watch: {}", st.why);
            return 1;
        }
        let told = watch_tell(&st.printers);
        for p in told {
            println!("told: {}", p.name);
        }
        return 0;
    }

    let lock_path = paths::runtime_dir().join(format!("{APP}-watch.lock"));
    let Ok(lk) = OpenOptions::new().create(true).append(true).open(&lock_path) else {
        eprintln!("{APP} --watch: cannot open lock file");
        return 1;
    };
    // SAFETY: valid open file descriptor.
    if unsafe { libc::flock(lk.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        eprintln!("{APP} --watch runs already");
        return 0;
    }

    hwwatch::spawn();
    hotplug::spawn();

    // Continuous polling / Avahi watch loop
    loop {
        let st = dbus_ops::avahi_state(Duration::from_secs(3));
        if st.ok && !st.printers.is_empty() {
            let _ = watch_tell(&st.printers);
        }
        std::thread::sleep(Duration::from_secs(5));
    }
}

/// Hardware commands shared by `nfua-devices` and `nfua-devicesd`; `None` = not one of them.
fn run_hardware_command(args: &[String]) -> Option<i32> {
    match args.first()?.as_str() {
        "--eject" => Some(eject::run_cli(&args[1..])),
        "--removable" => {
            let drives = removable::scan();
            if args.iter().any(|a| a == "--json") {
                let rows: Vec<Value> = drives.iter().map(|d| d.to_json()).collect();
                println!("{}", Value::Array(rows));
            } else {
                for d in &drives {
                    println!("{}\t{}\t{}", d.dev_path, d.title(), d.places());
                }
            }
            Some(0)
        }
        "--watch-hardware" => Some(hwwatch::run()),
        "--hw-status" => Some(hwwatch::print_status()),
        _ => None,
    }
}

/// Entry point for the resident `nfua-devicesd`: answers the hardware commands, starts the
/// display / sound recovery thread for a resident start, then runs `printer_watcher`.
pub fn devicesd_main(printer_watcher: fn() -> process::ExitCode) -> process::ExitCode {
    i18n::reload_active_locale();
    let args: Vec<String> = env::args().skip(1).collect();
    if let Some(code) = run_hardware_command(&args) {
        process::exit(code);
    }
    let resident = args.first().is_none_or(|a| a == "--watch") && !args.iter().any(|a| a == "--once");
    if resident {
        hwwatch::spawn();
        hotplug::spawn();
    }
    printer_watcher()
}

pub fn __nfua_applet_main() -> process::ExitCode {
    __nfua_orig_main();
    process::ExitCode::SUCCESS
}

fn __nfua_orig_main() {
    i18n::reload_active_locale();
    let args: Vec<String> = env::args().skip(1).collect();
    if matches!(args.first().map(String::as_str), Some("--help" | "-h")) {
        println!("{HELP}");
        return;
    }

    if let Some(code) = run_hardware_command(&args) {
        process::exit(code);
    }

    let sock = ipc::socket_path(APP, false);
    if args.first().map(String::as_str) == Some("--do") {
        let Some(action) = args.get(1).map(String::as_str) else {
            eprintln!("{APP}: --do ACTION [ARG]");
            process::exit(2);
        };
        if action != "refresh" {
            eprintln!("{APP}: unknown action {action}");
            process::exit(2);
        }
        let line = if let Some(arg) = args.get(2) {
            format!("DO\t{action}\t{arg}")
        } else {
            format!("DO\t{action}")
        };
        match ipc::ask(&sock, &line, Duration::from_secs(5)) {
            AskResult::Reply(r) if r == "OK" || r.starts_with("OK ") => process::exit(0),
            AskResult::Reply(r) => {
                eprintln!("{APP}: {r}");
                process::exit(1);
            }
            AskResult::NoServer => {
                eprintln!("{APP}: not running");
                process::exit(1);
            }
            AskResult::NoReply => {
                eprintln!("{APP}: the open window does not answer");
                process::exit(1);
            }
        }
    }
    if let Some(first) = args.first().map(String::as_str) {
        if cli::HOOKS.contains(&first) {
            let schema = ui::keys_schema();
            let cfg = ui::state_file();
            let mut out = io::stdout();
            let mut err = io::stderr();
            if let Some(code) = cli::run_hooks(
                &args,
                APP,
                &schema,
                Some(&sock),
                &cfg,
                true,
                stopped_state,
                || ipc::lock_pid(APP),
                &mut out,
                &mut err,
            ) {
                process::exit(code);
            }
        }
    }

    if args.first().map(String::as_str) == Some("--list") {
        let page = Page::read_live();
        if args.iter().any(|a| a == "--json") {
            println!(
                "{}",
                serde_json::to_string_pretty(&page.as_json()).unwrap_or_else(|_| "{}".into())
            );
        } else {
            println!("{}", page.text());
        }
        return;
    }

    if args.first().map(String::as_str) == Some("--plan") {
        process::exit(run_plan(&args[1..]));
    }

    if args.first().map(String::as_str) == Some("--watch") {
        process::exit(run_watch(&args[1..]));
    }

    if args.first().map(String::as_str) == Some("--quit") {
        let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(3));
        return;
    }

    let mut initial_where = String::new();
    let mut standalone = false;
    let mut shot_path: Option<PathBuf> = None;
    let mut select_id: Option<String> = None;
    let mut light_override: Option<bool> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--printers" => initial_where = "printers".to_string(),
            "--standalone" => standalone = true,
            "--shot" if i + 1 < args.len() => {
                i += 1;
                shot_path = Some(PathBuf::from(&args[i]));
                standalone = true;
            }
            "--select" if i + 1 < args.len() => {
                i += 1;
                select_id = Some(args[i].clone());
            }
            "--theme" if i + 1 < args.len() => {
                i += 1;
                light_override = Some(args[i].eq_ignore_ascii_case("light"));
            }
            unknown => {
                eprintln!("{APP}: unknown argument {unknown} (see --help)");
                process::exit(2);
            }
        }
        i += 1;
    }

    let _lock: Option<InstanceLock> = if !standalone {
        let cmd = format!("SHOW\t{initial_where}");
        match ipc::ask(&sock, &cmd, Duration::from_secs(5)) {
            AskResult::Reply(_) => return,
            AskResult::NoReply => {
                eprintln!("{APP}: the open window does not answer");
                process::exit(1);
            }
            AskResult::NoServer => {}
        }
        match InstanceLock::acquire_app(APP).ok().flatten() {
            Some(l) => Some(l),
            None => {
                if ipc::hand_over(&sock, &cmd, Duration::from_secs(8), Duration::from_secs(3))
                    .is_some()
                {
                    return;
                }
                process::exit(1);
            }
        }
    } else {
        None
    };

    let code = ui::run_window(ui::RunOptions {
        initial_where,
        standalone,
        shot_path,
        select_id,
        light_override,
    });
    process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cups::{PrintJob, PrinterQueue, PrintingState};
    use crate::dbus_ops::{AvahiState, BtAdapter, BtDevice, BtState, DisksState, DriveInfo, FoundPrinter, FsEntry};
    use crate::phones::{MediaDevice, MediaState};
    use std::collections::HashMap;

    fn mock_page() -> Page {
        let bt = BtState {
            state: "on".into(),
            text: "Bluetooth is on".into(),
            why: String::new(),
            adapters: vec![BtAdapter {
                path: "/org/bluez/hci0".into(),
                address: "11:22:33:44:55:66".into(),
                name: "hci0".into(),
                powered: true,
                discovering: false,
                pairable: true,
            }],
            devices: vec![
                BtDevice {
                    path: "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_01".into(),
                    address: "AA:BB:CC:DD:EE:01".into(),
                    name: "BT Keyboard".into(),
                    icon: "input-keyboard".into(),
                    kind: "keyboard".into(),
                    paired: true,
                    bonded: true,
                    trusted: true,
                    connected: true,
                    blocked: false,
                    adapter: "/org/bluez/hci0".into(),
                    rssi: Some(-42),
                    battery: Some(85),
                },
                BtDevice {
                    path: "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_02".into(),
                    address: "AA:BB:CC:DD:EE:02".into(),
                    name: "BT Headphones".into(),
                    icon: "audio-headphones".into(),
                    kind: "headset".into(),
                    paired: true,
                    bonded: true,
                    trusted: true,
                    connected: false,
                    blocked: false,
                    adapter: "/org/bluez/hci0".into(),
                    rssi: None,
                    battery: Some(12),
                },
            ],
            fake: true,
        };

        let mut by_node = HashMap::new();
        let drv = DriveInfo {
            path: "/org/freedesktop/UDisks2/drives/usb_flash".into(),
            vendor: "Stick Co".into(),
            model: "USB Flash".into(),
            bus: "usb".into(),
            removable: true,
            ejectable: true,
            can_power_off: true,
            size: 8_000_000_000,
            nodes: vec!["/dev/sdb".into()],
            mounts: vec!["/media/test/USB".into()],
            filesystems: vec![FsEntry {
                block: "/org/freedesktop/UDisks2/block_devices/sdb1".into(),
                node: "/dev/sdb1".into(),
                label: "USB".into(),
                fstype: "vfat".into(),
                mounts: vec!["/media/test/USB".into()],
            }],
        };
        by_node.insert("/dev/sdb".into(), drv);

        let disks = DisksState {
            ok: true,
            why: String::new(),
            drives: HashMap::new(),
            by_node,
            fake: true,
        };

        let printing = PrintingState {
            service: "on".into(),
            text: "Printing is on".into(),
            why: String::new(),
            default: Some("Office_Laser".into()),
            printers: vec![
                PrinterQueue {
                    name: "Office_Laser".into(),
                    info: "Office Laser".into(),
                    location: "Room 2".into(),
                    model: "Generic IPP Everywhere".into(),
                    uri: "ipp://192.0.2.5/ipp/print".into(),
                    state: 4,
                    status: "Printing".into(),
                    reasons: vec![],
                    accepting: true,
                    shared: false,
                    default: true,
                    jobs: vec![
                        PrintJob {
                            id: "Office_Laser-12".into(),
                            queue: "Office_Laser".into(),
                            number: 12,
                            user: "tester".into(),
                            size: 1024,
                            date: "Tue Nov 19 10:00:00 2026".into(),
                            held: false,
                            alerts: String::new(),
                            title: "letter.txt".into(),
                            printing: true,
                        },
                        PrintJob {
                            id: "Office_Laser-13".into(),
                            queue: "Office_Laser".into(),
                            number: 13,
                            user: "tester".into(),
                            size: 2048,
                            date: "Tue Nov 19 10:01:00 2026".into(),
                            held: true,
                            alerts: "job-hold-until-specified".into(),
                            title: "report.pdf".into(),
                            printing: false,
                        },
                    ],
                    pdf: false,
                },
                PrinterQueue {
                    name: "PDF".into(),
                    info: "PDF".into(),
                    location: String::new(),
                    model: "Generic CUPS-PDF Printer".into(),
                    uri: "cups-pdf:/".into(),
                    state: 3,
                    status: "Ready".into(),
                    reasons: vec![],
                    accepting: true,
                    shared: false,
                    default: false,
                    jobs: vec![],
                    pdf: true,
                },
            ],
            units: HashMap::new(),
            enabled: Some(true),
            fake: true,
        };

        let found = AvahiState {
            ok: true,
            why: String::new(),
            printers: vec![FoundPrinter {
                id: "0000-hall".into(),
                name: "Hall Printer".into(),
                model: "Hall Co Printer 5".into(),
                location: "Hallway".into(),
                host: "hall.local".into(),
                address: "192.0.2.20".into(),
                port: 631,
                rp: "ipp/print".into(),
                uuid: "0000-hall".into(),
                secure: true,
                usb: false,
                uri: "dnssd://Hall%20Printer._ipps._tcp.local/?uuid=0000-hall".into(),
                stype: "_ipps._tcp".into(),
                adminurl: String::new(),
                color: true,
            }],
        };

        let media = MediaState {
            ok: true,
            why: String::new(),
            devices: vec![MediaDevice {
                name: "Phone Co Phone".into(),
                kind: "mtp".into(),
                uri: "mtp://Phone_Co_Phone_PC0001/".into(),
                unix_device: "/dev/bus/usb/001/009".into(),
                serial: "PC0001".into(),
                mounted: true,
                mount_uri: "mtp://Phone_Co_Phone_PC0001/".into(),
            }],
        };

        Page::build(PathBuf::from("/nonexistent-fixture"), bt, disks, printing, found, media)
    }

    #[test]
    fn test_page_sections_and_json_contract() {
        let p = mock_page();
        assert_eq!(p.section("printers").len(), 2);
        assert_eq!(p.section("found").len(), 1);
        assert!(p.section("devices").len() >= 4); // computer + 2 BT + 1 media
        assert!(p.by_id("printer:Office_Laser").unwrap().default);
        let j = p.as_json();
        assert_eq!(j["print_service"]["state"], "on");
        assert_eq!(j["bluetooth"]["state"], "on");
        assert_eq!(j["zeroconf"]["printers"], 1);
    }

    #[test]
    fn test_troubleshoot_checks_printer_and_bt() {
        let p = mock_page();
        let pr = p.by_id("printer:Office_Laser").unwrap();
        let rows = troubleshoot::checks(pr, Some(&p));
        assert!(rows.iter().any(|r| r.check == "Paused documents" && !r.ok));
        assert!(rows.iter().any(|r| r.check == "Print service" && r.ok));

        let bt = p.by_id("bt:AA:BB:CC:DD:EE:02").unwrap();
        let brows = troubleshoot::checks(bt, Some(&p));
        assert!(brows.iter().any(|r| r.check == "Connected" && !r.ok));
        assert!(brows.iter().any(|r| r.check == "Battery" && !r.ok));
    }

    #[test]
    fn test_plan_dry_run_steps_and_confirm() {
        let p = mock_page();
        let pr = p.by_id("printer:Office_Laser").unwrap();
        let rm = actions::plan("remove", Some(pr), "", Some(&p));
        assert!(rm.steps.iter().any(|s| s.contains("lpadmin -x Office_Laser")));
        assert!(rm.confirm.as_deref().unwrap_or("").contains("2 waiting documents"));

        let sd = actions::plan("set-default", Some(pr), "", Some(&p));
        assert!(!sd.possible);

        let pdf = p.by_id("printer:PDF").unwrap();
        let sd_pdf = actions::plan("set-default", Some(pdf), "", Some(&p));
        assert!(sd_pdf.steps.iter().any(|s| s.contains("lpoptions -d PDF")));
    }

    #[test]
    fn test_stopped_state_fields() {
        let st = stopped_state();
        assert_eq!(st.get("visible"), Some(&Value::Bool(false)));
        assert!(st.contains_key("theme"));
    }

    #[test]
    fn test_app_state_filtering_selection_icons_and_palettes() {
        let p = mock_page();
        let mut pics = icons::Pictures::new();
        for light in [false, true] {
            let mut st = ui::AppState::new(2.0, light, (0x00, 0x78, 0xd7), String::new());
            st.page = Some(p.clone());
            st.selected_id = Some("printer:Office_Laser".into());
            let pal = st.palette();
            assert_eq!(st.current_tile().unwrap().name, "Office Laser");
            let pm = pics.get("devices.printer", 128, true, false, pal.text);
            assert_eq!(pm.w, 128);
            assert!(pm.rgba.as_chunks::<4>().0.iter().any(|px| px[3] > 200));

            st.filter = "laser".into();
            let vis = st.visible_tiles();
            assert_eq!(vis.len(), 1);
            assert_eq!(vis[0].id, "printer:Office_Laser");

            let sj = st.status_json();
            assert_eq!(sj.get("selected"), Some(&Value::String("printer:Office_Laser".into())));
            assert_eq!(sj.get("print_service"), Some(&Value::String("on".into())));
        }
    }

    #[test]
    fn test_search_matches_ukrainian_names_case_insensitively() {
        let mut p = mock_page();
        let t = p.tiles.iter_mut().find(|t| t.id == "bt:AA:BB:CC:DD:EE:02").unwrap();
        t.name = "Навушники Ґрати".into();
        let mut st = ui::AppState::new(2.0, false, (0x00, 0x78, 0xd7), String::new());
        st.page = Some(p);
        st.filter = "НАВУШ".into();
        let vis = st.visible_tiles();
        assert_eq!(vis.len(), 1);
        assert_eq!(vis[0].id, "bt:AA:BB:CC:DD:EE:02");
        st.filter = "ґрати".into();
        assert_eq!(st.visible_tiles().len(), 1);
    }

    #[test]
    fn test_arrow_keys_walk_drawn_order_and_skip_folded_groups() {
        let p = mock_page();
        let mut st = ui::AppState::new(2.0, false, (0x00, 0x78, 0xd7), String::new());
        st.folded.clear();
        st.page = Some(p.clone());
        let all = st.nav_ids();
        // Drawn order: every Devices tile before every Printers tile, and so on.
        let rank = |id: &String| {
            let sec = &p.by_id(id).unwrap().section;
            hw::SECTIONS.iter().position(|(k, _)| k == sec).unwrap()
        };
        assert!(all.windows(2).all(|w| rank(&w[0]) <= rank(&w[1])));
        assert_eq!(all.len(), st.visible_tiles().len());

        st.folded.insert("devices".into());
        let nav = st.nav_ids();
        assert!(!nav.is_empty());
        assert!(nav.iter().all(|id| p.by_id(id).unwrap().section != "devices"));
        assert!(nav.contains(&"printer:Office_Laser".to_string()));
    }

    #[test]
    fn test_modern_c6_titanium_neon_palette_tokens() {
        use nfua_common_rs::modern_ui::{ModernPaletteId, ModernTokens};

        let dark_tok = ModernTokens::for_palette(ModernPaletteId::TitaniumNeon, false, "#3898ff");
        let dark_pal = dialogs_ui::Palette::from_tokens(dark_tok);
        assert!(!dark_pal.light);
        assert_eq!(dark_pal.window, (0x06, 0x07, 0x09));
        assert_eq!(dark_pal.bar_bg, (0x0c, 0x0e, 0x13));
        assert_eq!(dark_pal.tok.card, (0x12, 0x15, 0x1c));
        assert_eq!(dark_pal.tok.r_card, 12);
        assert_eq!(dark_pal.tok.r_input, 10);
        assert_eq!(dark_pal.tok.r_pill, 999);

        let light_tok = ModernTokens::for_palette(ModernPaletteId::TitaniumNeon, true, "#0078d7");
        let light_pal = dialogs_ui::Palette::from_tokens(light_tok);
        assert!(light_pal.light);
        assert_eq!(light_pal.window, (0xf5, 0xf6, 0xf9));
        assert_eq!(light_pal.tok.card, (0xff, 0xff, 0xff));
    }
}
