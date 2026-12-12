//! Dry-run action planner (`--plan` & confirmation prompts) and action executor (`perform`).
//!
//! Matches `nfua_devices/actions.py` 1:1.

use crate::cups;
use crate::dbus_ops;
use crate::gate;
use crate::hw::{find_peer_command, Page, Tile};
use serde_json::{json, Value};

pub const ACTIONS: &[&str] = &[
    "eject",
    "remove",
    "set-default",
    "delete-printer",
    "add-printer",
    "add-found",
    "test-page",
    "cancel-job",
    "printing-on",
    "printing-off",
    "start-print-service",
    "import",
    "open-device",
    "pair",
    "connect",
    "disconnect",
];

pub const NO_TILE_ACTIONS: &[&str] = &[
    "start-print-service",
    "printing-on",
    "printing-off",
    "add-printer",
    "pair",
];

pub fn action_label(action: &str) -> &str {
    match action {
        "eject" => "Eject",
        "remove" | "delete-printer" => "Remove device",
        "set-default" => "Set as default printer",
        "add-printer" => "Add a printer",
        "cancel-job" => "Cancel",
        "start-print-service" | "printing-on" => "Turn on printing",
        "printing-off" => "Turn off printing",
        "add-found" => "Add",
        "test-page" => "Print a test page",
        "import" => "Import photos and videos",
        "open-device" => "Open",
        "pair" => "Add a device",
        "connect" => "Connect",
        "disconnect" => "Disconnect",
        other => other,
    }
}

pub fn devmgr_command(devpath: Option<&str>) -> Option<Vec<String>> {
    if let Some(dp) = devpath {
        find_peer_command("NFUA_DEVICES_DEVMGR_CMD", "nfua-devmgr", &["--device", dp])
    } else {
        find_peer_command("NFUA_DEVICES_DEVMGR_CMD", "nfua-devmgr", &[])
    }
}

pub fn media_command(action: &str, uri: &str) -> Option<Vec<String>> {
    if action == "import" {
        find_peer_command("NFUA_DEVICES_IMPORT_CMD", "nfua-import", &["--device", uri])
    } else {
        find_peer_command("NFUA_DEVICES_EXPLORER_CMD", "nfua-explorer", &[uri])
    }
}

#[derive(Debug, Clone)]
pub struct PlanResult {
    pub action: String,
    pub tile: Option<String>,
    pub possible: bool,
    pub why: String,
    pub steps: Vec<String>,
    pub gate: Option<String>,
    pub confirm: Option<String>,
}

impl PlanResult {
    pub fn as_json(&self) -> Value {
        json!({
            "action": self.action,
            "tile": self.tile,
            "possible": self.possible,
            "why": self.why,
            "steps": self.steps,
            "gate": self.gate,
            "confirm": self.confirm,
        })
    }
}

pub fn plan(action: &str, tile: Option<&Tile>, extra: &str, page: Option<&Page>) -> PlanResult {
    let mut res = PlanResult {
        action: action.to_string(),
        tile: tile.map(|t| t.id.clone()),
        possible: false,
        why: String::new(),
        steps: Vec::new(),
        gate: None,
        confirm: None,
    };

    match action {
        "eject" => {
            if tile.map(|t| t.kind.as_str()) != Some("storage") {
                res.why = "Eject works on USB storage only".to_string();
            } else if let Some(drv) = tile.and_then(|t| t.tile_ref.drive.as_ref()) {
                for s in dbus_ops::udisks_plan(drv) {
                    res.steps.push(format!("udisks2 {s}"));
                }
                res.possible = true;
            } else {
                res.why = tile
                    .and_then(|t| t.tile_ref.eject_why.clone())
                    .unwrap_or_else(|| "the disk service does not know this drive".to_string());
            }
            res.gate = gate::check(dbus_ops::is_fake_bus());
        }
        "remove" | "delete-printer" => {
            if let Some(t) = tile {
                if t.bus == "bluetooth" {
                    if let Some(ref d) = t.tile_ref.bt {
                        res.steps.push(format!(
                            "org.bluez {} Adapter1.RemoveDevice({})",
                            d.adapter, d.path
                        ));
                    }
                    res.confirm = Some(format!(
                        "Are you sure you want to remove {} ({})? To use it again, add it again with Add a device.",
                        t.name,
                        if let Some(ref d) = t.tile_ref.bt { d.address.as_str() } else { "" }
                    ));
                    res.possible = true;
                    res.gate = gate::check(dbus_ops::is_fake_bus());
                } else if t.bus == "cups" {
                    if let Some(ref q) = t.tile_ref.queue {
                        if let Some(cmd) = cups::plan_cmd("delete-printer", &q.name, "", "", "", &[]) {
                            res.steps.push(cmd.join(" "));
                        }
                        let n = q.jobs.len();
                        let extra_msg = if n > 0 {
                            format!(
                                " Its {n} waiting document{} will not be printed.",
                                if n == 1 { "" } else { "s" }
                            )
                        } else {
                            String::new()
                        };
                        res.confirm = Some(format!(
                            "Are you sure you want to remove the printer {}?{extra_msg}",
                            t.name
                        ));
                        res.possible = true;
                    }
                    res.gate = gate::check(cups::is_fake());
                } else {
                    res.why = "Only Bluetooth devices and printers can be removed here; a plugged-in device goes away when it is unplugged".to_string();
                    res.gate = gate::check(false);
                }
            } else {
                res.why = "no such device".to_string();
            }
        }
        "set-default" => {
            if let Some(t) = tile.filter(|t| t.bus == "cups") {
                if let Some(ref q) = t.tile_ref.queue {
                    if let Some(cmd) = cups::plan_cmd("set-default", &q.name, "", "", "", &[]) {
                        res.steps.push(cmd.join(" "));
                    }
                }
                res.possible = !t.default;
                if t.default {
                    res.why = "it is the default printer already".to_string();
                }
            } else {
                res.why = "only a printer can be the default printer".to_string();
            }
            res.gate = gate::check(cups::is_fake());
        }
        "connect" | "disconnect" => {
            if let Some(t) = tile.filter(|t| t.bus == "bluetooth") {
                if let Some(ref d) = t.tile_ref.bt {
                    let cap = if action == "connect" {
                        "Connect"
                    } else {
                        "Disconnect"
                    };
                    res.steps
                        .push(format!("org.bluez {} Device1.{cap}()", d.path));
                }
                res.possible = true;
            } else {
                res.why = "only a Bluetooth device can be connected here".to_string();
            }
            res.gate = gate::check(dbus_ops::is_fake_bus());
        }
        "start-print-service" | "printing-on" | "printing-off" => {
            let on = action != "printing-off";
            let st = page
                .map(|p| p.printing.service.clone())
                .unwrap_or_else(|| cups::service_state().0);
            res.steps.extend(cups::plan_printing(on));
            if on {
                res.possible = st == "off";
                if !res.possible {
                    res.why = if st == "on" {
                        "printing is on already".to_string()
                    } else {
                        cups::service_text(&st).to_string()
                    };
                }
            } else {
                res.possible = st == "on";
                if !res.possible {
                    res.why = if st == "off" {
                        "printing is off already".to_string()
                    } else {
                        cups::service_text(&st).to_string()
                    };
                }
                let n: usize = page
                    .map(|p| p.printing.printers.iter().map(|q| q.jobs.len()).sum())
                    .unwrap_or(0);
                let tail = if n > 0 {
                    format!(
                        "; {n} waiting document{} will print then",
                        if n == 1 { "" } else { "s" }
                    )
                } else {
                    String::new()
                };
                res.confirm = Some(format!(
                    "Turn off printing? Your printers stay set up{tail}; nothing can print until printing is turned on again."
                ));
            }
            res.gate = gate::check(dbus_ops::is_fake_bus());
        }
        "add-found" => {
            if let Some(p) = tile.and_then(|t| t.tile_ref.found.as_ref()) {
                let st = page
                    .map(|pg| pg.printing.service.clone())
                    .unwrap_or_else(|| cups::service_state().0);
                if st != "on" {
                    res.steps.extend(cups::plan_printing(true));
                }
                let qn = cups::queue_name(&p.name);
                if page
                    .map(|pg| {
                        pg.printing
                            .printers
                            .iter()
                            .any(|q| q.name.eq_ignore_ascii_case(&qn))
                    })
                    .unwrap_or(false)
                {
                    res.why = format!("A printer queue named {qn} already exists.");
                } else {
                    if let Some(cmd) = cups::plan_cmd("add-printer", &qn, &p.uri, "", "", &[]) {
                        res.steps.push(cmd.join(" "));
                    }
                    if page.map(|pg| pg.printing.default.is_none()).unwrap_or(false) {
                        if let Some(cmd) = cups::plan_cmd("set-default", &qn, "", "", "", &[]) {
                            res.steps.push(cmd.join(" "));
                        }
                    }
                    res.confirm = Some(format!(
                        "Add discovered printer {} ({}) as queue {}?",
                        p.name, p.uri, qn
                    ));
                    res.possible = st == "on" || st == "off";
                    if !res.possible {
                        res.why = cups::service_text(&st).to_string();
                    }
                }
            } else {
                res.why =
                    "only a printer found on the network (or by ipp-usb) is added this way"
                        .to_string();
            }
            res.gate = gate::check(cups::is_fake()).or_else(|| {
                if page.map(|pg| pg.printing.service == "on").unwrap_or(false) {
                    None
                } else {
                    gate::check(dbus_ops::is_fake_bus())
                }
            });
        }
        "test-page" => {
            if let Some(t) = tile.filter(|t| t.bus == "cups") {
                if let Some(ref q) = t.tile_ref.queue {
                    if let Some(cmd) = cups::plan_cmd("test-page", &q.name, "", "", "", &[]) {
                        res.steps.push(cmd.join(" "));
                    }
                }
                res.possible = true;
            } else {
                res.why = "only a printer prints a test page".to_string();
            }
            res.gate = gate::check(cups::is_fake());
        }
        "import" | "open-device" => {
            let v = tile.and_then(|t| t.tile_ref.media.as_ref());
            let argv = v.and_then(|m| media_command(action, &m.uri));
            if v.is_none() {
                res.why = match tile {
                    Some(t) if t.kind == "phone" || t.kind == "camera" => t.status.clone(),
                    _ => "only a phone or camera can be opened or imported from".to_string(),
                };
            } else if let Some(cmd) = argv {
                res.steps.push(cmd.join(" "));
                res.possible = true;
            } else {
                res.why = format!(
                    "{} is not installed",
                    if action == "import" {
                        "the import app (nfua-import)"
                    } else {
                        "the Explorer"
                    }
                );
            }
            res.gate = None;
        }
        "add-printer" => {
            let uri = extra.trim();
            if uri.is_empty()
                || (!uri.contains("://") && !uri.starts_with("usb:") && !uri.starts_with("dnssd:"))
            {
                res.why =
                    "give the printer's address (ipp://..., dnssd://... or usb://...)".to_string();
            } else {
                let tail = uri
                    .rsplit('/')
                    .next()
                    .unwrap_or("")
                    .split('?')
                    .next()
                    .unwrap_or("");
                let name = cups::queue_name(if tail.is_empty() { "Printer" } else { tail });
                if page
                    .map(|pg| {
                        pg.printing
                            .printers
                            .iter()
                            .any(|q| q.name.eq_ignore_ascii_case(&name))
                    })
                    .unwrap_or(false)
                {
                    res.why = format!("A printer queue named {name} already exists.");
                } else {
                    if let Some(cmd) = cups::plan_cmd("add-printer", &name, uri, "", "", &[]) {
                        res.steps.push(cmd.join(" "));
                    }
                    res.possible = true;
                }
            }
            res.gate = gate::check(cups::is_fake());
        }
        "cancel-job" => {
            let j = if extra.is_empty() { "?" } else { extra };
            if let Some(cmd) = cups::plan_cmd("cancel-job", "", "", "", j, &[]) {
                res.steps.push(cmd.join(" "));
            }
            res.possible = !extra.is_empty();
            res.gate = gate::check(cups::is_fake());
        }
        "pair" => {
            let bt_st = page
                .map(|p| (p.bt.state.clone(), p.bt.text.clone()))
                .unwrap_or_else(|| {
                    let s = dbus_ops::bluez_state();
                    (s.state, s.text)
                });
            if bt_st.0 != "on" {
                res.why = if bt_st.1.is_empty() {
                    "Bluetooth is not available".to_string()
                } else {
                    bt_st.1
                };
            } else {
                res.steps.push(
                    "org.bluez Adapter1.StartDiscovery(), then Device1.Pair() + Trusted + Connect()"
                        .to_string(),
                );
                res.possible = true;
            }
            res.gate = gate::check(dbus_ops::is_fake_bus());
        }
        _ => {
            res.why = "unknown action".to_string();
        }
    }

    if let Some(ref g) = res.gate {
        res.possible = false;
        if res.why.is_empty() {
            res.why = g.clone();
        }
    }
    res
}

#[derive(Debug, Clone)]
pub enum PerformAction {
    Eject(Tile),
    Remove(Tile),
    SetDefault(Tile),
    Connect(Tile),
    Disconnect(Tile),
    PrintingOn,
    PrintingOff,
    AddFound(Tile),
    TestPage(Tile),
    AddPrinter { name: String, uri: String },
    Pair { device: String },
    PowerOn { adapter: String },
    CancelJob { job: String },
    HoldJob { job: String },
    ReleaseJob { job: String },
    RestartJob { job: String },
    CancelAll { name: String },
    PausePrinter { name: String },
    ResumePrinter { name: String },
    SetOptions { name: String, options: Vec<String> },
}

pub fn perform(act: PerformAction) -> Result<String, String> {
    match act {
        PerformAction::Eject(t) => {
            let drv = t
                .tile_ref
                .drive
                .as_ref()
                .ok_or_else(|| "drive not found".to_string())?;
            dbus_ops::udisks_eject(drv)?;
            Ok(format!("It is now safe to remove {}.", t.name))
        }
        PerformAction::Remove(t) => {
            if t.bus == "bluetooth" {
                let d = t
                    .tile_ref
                    .bt
                    .as_ref()
                    .ok_or_else(|| "Bluetooth device not found".to_string())?;
                dbus_ops::bluez_remove(&d.adapter, &d.path)?;
            } else {
                let q = t
                    .tile_ref
                    .queue
                    .as_ref()
                    .ok_or_else(|| "printer queue not found".to_string())?;
                cups::delete_printer(&q.name)?;
            }
            Ok(format!("{} was removed.", t.name))
        }
        PerformAction::SetDefault(t) => {
            let q = t
                .tile_ref
                .queue
                .as_ref()
                .ok_or_else(|| "printer queue not found".to_string())?;
            cups::set_default(&q.name)?;
            Ok(format!("{} is now the default printer.", t.name))
        }
        PerformAction::Connect(t) => {
            let d = t
                .tile_ref
                .bt
                .as_ref()
                .ok_or_else(|| "Bluetooth device not found".to_string())?;
            dbus_ops::bluez_connect(&d.path)?;
            Ok(format!("{} is connected.", t.name))
        }
        PerformAction::Disconnect(t) => {
            let d = t
                .tile_ref
                .bt
                .as_ref()
                .ok_or_else(|| "Bluetooth device not found".to_string())?;
            dbus_ops::bluez_disconnect(&d.path)?;
            Ok(format!("{} is disconnected.", t.name))
        }
        PerformAction::PrintingOn => {
            cups::printing_on(20)?;
            Ok("Printing is on.".to_string())
        }
        PerformAction::PrintingOff => {
            cups::printing_off()?;
            Ok("Printing is off.".to_string())
        }
        PerformAction::AddFound(t) => {
            let p = t
                .tile_ref
                .found
                .as_ref()
                .ok_or_else(|| "found printer info missing".to_string())?;
            let qn = cups::queue_name(&p.name);
            if cups::service_state().0 != "on" {
                cups::printing_on(20)?;
            }
            cups::add_printer(&qn, &p.uri, &p.name)?;
            if let Ok((_rc, def_out)) = cups::run_cmd("lpstat", &["-d"]) {
                if def_out.contains("no system default") {
                    let _ = cups::set_default(&qn);
                }
            }
            dbus_ops::mark_first_time(std::slice::from_ref(p));
            Ok(format!("{} was added and is ready to print.", p.name))
        }
        PerformAction::TestPage(t) => {
            let q = t
                .tile_ref
                .queue
                .as_ref()
                .ok_or_else(|| "printer queue not found".to_string())?;
            cups::test_page(&q.name)?;
            Ok(format!("A test page was sent to {}.", t.name))
        }
        PerformAction::AddPrinter { name, uri } => {
            if cups::service_state().0 != "on" {
                cups::printing_on(20)?;
            }
            cups::add_printer(&name, &uri, &name)?;
            Ok(format!("{name} was added."))
        }
        PerformAction::Pair { device } => {
            dbus_ops::bluez_pair(&device)?;
            Ok("The device is ready to go.".to_string())
        }
        PerformAction::PowerOn { adapter } => {
            dbus_ops::bluez_power_on(&adapter)?;
            Ok("Bluetooth is on.".to_string())
        }
        PerformAction::CancelJob { job } => {
            let argv = cups::plan_cmd("cancel-job", "", "", "", &job, &[]).unwrap();
            cups::change_cmd(&argv)?;
            Ok(String::new())
        }
        PerformAction::HoldJob { job } => {
            let argv = cups::plan_cmd("hold-job", "", "", "", &job, &[]).unwrap();
            cups::change_cmd(&argv)?;
            Ok(String::new())
        }
        PerformAction::ReleaseJob { job } => {
            let argv = cups::plan_cmd("release-job", "", "", "", &job, &[]).unwrap();
            cups::change_cmd(&argv)?;
            Ok(String::new())
        }
        PerformAction::RestartJob { job } => {
            let argv = cups::plan_cmd("restart-job", "", "", "", &job, &[]).unwrap();
            cups::change_cmd(&argv)?;
            Ok(String::new())
        }
        PerformAction::CancelAll { name } => {
            let argv = cups::plan_cmd("cancel-all", &name, "", "", "", &[]).unwrap();
            cups::change_cmd(&argv)?;
            Ok(String::new())
        }
        PerformAction::PausePrinter { name } => {
            let argv = cups::plan_cmd("pause-printer", &name, "", "", "", &[]).unwrap();
            cups::change_cmd(&argv)?;
            Ok(String::new())
        }
        PerformAction::ResumePrinter { name } => {
            let argv = cups::plan_cmd("resume-printer", &name, "", "", "", &[]).unwrap();
            cups::change_cmd(&argv)?;
            Ok(String::new())
        }
        PerformAction::SetOptions { name, options } => {
            let argv = cups::plan_cmd("set-option", &name, "", "", "", &options).unwrap();
            cups::change_cmd(&argv)?;
            Ok(String::new())
        }
    }
}
