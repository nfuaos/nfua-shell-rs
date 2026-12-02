//! Read-only troubleshooting checks for a single tile, matching `nfua_devices/troubleshoot.py`.

use crate::hw::{Page, Tile};

#[derive(Debug, Clone)]
pub struct CheckRow {
    pub check: String,
    pub ok: bool,
    pub answer: String,
}

fn row(check: &str, ok: bool, good: String, bad: String) -> CheckRow {
    CheckRow {
        check: check.to_string(),
        ok,
        answer: if ok { good } else { bad },
    }
}

pub fn checks(t: &Tile, page: Option<&Page>) -> Vec<CheckRow> {
    let mut out = Vec::new();
    if t.bus == "cups" {
        if let Some(ref q) = t.tile_ref.queue {
            let svc = page.map(|p| p.printing.service.as_str()).unwrap_or("on");
            out.push(row(
                "Print service",
                svc == "on",
                "The print service is running.".into(),
                "Printing is off: use 'Turn on printing' in the Printers group.".into(),
            ));
            out.push(row(
                "Printer paused",
                q.state != 5,
                "The printer is not paused.".into(),
                "The printer is paused: open See what's printing and clear Printer > Pause Printing.".into(),
            ));
            out.push(row(
                "Accepting documents",
                q.accepting,
                "The printer takes new documents.".into(),
                "The printer refuses new documents; remove it and add it again if this stays.".into(),
            ));
            let held = q.jobs.iter().filter(|j| j.held).count();
            out.push(row(
                "Paused documents",
                held == 0,
                "No document is paused.".into(),
                format!(
                    "{held} document(s) are paused: open See what's printing, select them and choose Resume."
                ),
            ));
            let offline = q
                .reasons
                .iter()
                .any(|r| r == "offline-report" || r == "offline");
            out.push(row(
                "Printer reachable",
                !offline,
                "The printer answers.".into(),
                format!(
                    "The printer does not answer: check that it is on and connected ({}).",
                    q.uri
                ),
            ));
            if !q.reasons.is_empty() && !offline {
                out.push(row(
                    "Printer messages",
                    false,
                    String::new(),
                    format!("The printer reports: {}.", q.reasons.join(", ")),
                ));
            }
        }
        return out;
    }

    if t.bus == "bluetooth" {
        let bt_on = page.map(|p| p.bt.state == "on").unwrap_or(false);
        let bt_txt = page
            .map(|p| p.bt.text.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("Bluetooth is not available");
        out.push(row(
            "Bluetooth",
            bt_on,
            "Bluetooth is on.".into(),
            format!("{bt_txt}."),
        ));
        if let Some(ref d) = t.tile_ref.bt {
            out.push(row(
                "Connected",
                d.connected,
                "The device is connected.".into(),
                "The device is not connected: turn it on and bring it close, then choose Connect.".into(),
            ));
            out.push(row(
                "Blocked",
                !d.blocked,
                "The device is not blocked.".into(),
                "The device is blocked: remove it and add it again with Add a device.".into(),
            ));
            if let Some(bat) = d.battery {
                out.push(row(
                    "Battery",
                    bat > 15,
                    format!("The battery is at {bat} %."),
                    format!("The battery is low ({bat} %): charge the device."),
                ));
            }
        }
        return out;
    }

    // Wired devices and this computer
    out.push(row(
        "Driver",
        t.problem.is_empty(),
        "Every function of the device has a working driver.".into(),
        format!(
            "{} Device Manager shows which function and offers its properties.",
            t.problem
        ),
    ));
    if t.kind == "storage" {
        let drv = t.tile_ref.drive.as_ref();
        out.push(row(
            "Disk service",
            drv.is_some(),
            "The disk service knows this drive.".into(),
            format!(
                "The disk service does not know this drive ({}).",
                t.tile_ref.eject_why.as_deref().unwrap_or("")
            ),
        ));
        if let Some(d) = drv {
            let msg = if !d.mounts.is_empty() {
                format!("Opened at {}.", d.mounts.join(", "))
            } else {
                "No file system on it is opened; it can be unplugged.".to_string()
            };
            out.push(row("Opened", true, msg, String::new()));
        }
    }
    if t.kind == "printer" && t.bus == "usb" {
        out.push(row(
            "Print queue",
            false,
            String::new(),
            "This printer has no print queue yet: use Add a printer.".into(),
        ));
    }
    if t.kind == "computer" {
        if let Some(pg) = page {
            out.push(row(
                "Print service",
                pg.printing.service == "on",
                "The print service is running.".into(),
                format!("{}.", pg.printing.text),
            ));
            let bt_ok = pg.bt.state == "on" || pg.bt.state == "no-adapter";
            out.push(row(
                "Bluetooth",
                bt_ok,
                format!("{}.", pg.bt.text),
                format!("{}.", pg.bt.text),
            ));
        }
    }
    out
}
