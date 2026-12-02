//! Tab 3: Audio & Network diagnostics + strictly user-confirmed fixes (Restart Audio Stack, Flush DNS).

use crate::processes::ActionResult;
use crate::{safety, sysroot};
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::env;
use std::net::ToSocketAddrs;
use std::path::Path;
use std::process::Command;
use std::sync::mpsc;
use std::time::Duration;

fn which_exists(bin: &str) -> bool {
    let path_env = env::var("PATH").unwrap_or_default();
    for dir in path_env.split(':') {
        if !dir.is_empty() && Path::new(dir).join(bin).is_file() {
            return true;
        }
    }
    false
}

#[derive(Debug, Clone, Serialize)]
pub struct AudioScan {
    pub services: BTreeMap<String, String>,
    pub default_sink: String,
    pub sinks: Vec<String>,
    pub dummy_output: bool,
    pub bluetooth_hfp: Vec<String>,
    pub issues: Vec<String>,
    pub ok: bool,
}

pub fn scan_audio() -> AudioScan {
    let mut services = BTreeMap::new();
    if !sysroot::is_mocked() && which_exists("systemctl") {
        for svc in ["pipewire", "pipewire-pulse", "wireplumber"] {
            let st = Command::new("systemctl")
                .args(["--user", "is-active", svc])
                .output()
                .ok()
                .map(|o| {
                    let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
                    if s.is_empty() {
                        "inactive".into()
                    } else {
                        s
                    }
                })
                .unwrap_or_else(|| "unknown".into());
            services.insert(svc.to_string(), st);
        }
    }

    let mut default_sink = String::new();
    let mut sinks = Vec::new();
    let mut bt_hfp = Vec::new();

    if let Some(mock_sink) = sysroot::read_text("/run/user/1000/syscheck_audio_sink") {
        default_sink = mock_sink;
    } else if !sysroot::is_mocked() && which_exists("pactl") {
        if let Ok(out) = Command::new("pactl").arg("info").output() {
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                if let Some(rhs) = line.strip_prefix("Default Sink:") {
                    default_sink = rhs.trim().to_string();
                }
            }
        }
        if let Ok(out) = Command::new("pactl")
            .args(["-f", "json", "list", "sinks"])
            .output()
        {
            if out.status.success() {
                if let Ok(Value::Array(arr)) = serde_json::from_slice::<Value>(&out.stdout) {
                    for s in arr {
                        let name = s
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        if !name.is_empty() {
                            sinks.push(name.clone());
                        }
                        if name.to_ascii_lowercase().contains("bluez") {
                            let prof = s
                                .get("properties")
                                .and_then(|p| p.get("api.bluez5.profile"))
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_ascii_lowercase();
                            if matches!(
                                prof.as_str(),
                                "headset-head-unit" | "handsfree_head_unit" | "hfp" | "hsp"
                            ) {
                                let desc = s
                                    .get("description")
                                    .and_then(Value::as_str)
                                    .filter(|d| !d.is_empty())
                                    .unwrap_or(&name)
                                    .to_string();
                                bt_hfp.push(desc);
                            }
                        }
                    }
                }
            }
        }
    }

    let low_sink = default_sink.to_ascii_lowercase();
    let dummy_output =
        default_sink == "auto_null" || default_sink == "Dummy Output" || low_sink.contains("auto_null");

    let mut issues = Vec::new();
    if dummy_output {
        issues.push(
            "Default audio output is Dummy Output (auto_null) — no real sound device active.".into(),
        );
    }
    for (svc, st) in &services {
        if st != "active" && st != "unknown" {
            issues.push(format!("Audio service {svc} is {st}."));
        }
    }
    if !bt_hfp.is_empty() {
        issues.push(format!(
            "Bluetooth headset in low-quality HFP/HSP call profile ({}).",
            bt_hfp.join(", ")
        ));
    }

    let ok = issues.is_empty();
    AudioScan {
        services,
        default_sink: if default_sink.is_empty() {
            "unknown".into()
        } else {
            default_sink
        },
        sinks,
        dummy_output,
        bluetooth_hfp: bt_hfp,
        issues,
        ok,
    }
}

pub fn restart_audio_stack() -> ActionResult {
    if let Some(why) = safety::gate(false) {
        return ActionResult {
            ok: false,
            refused: true,
            message: why,
        };
    }
    if !which_exists("systemctl") {
        return ActionResult {
            ok: false,
            refused: false,
            message: "systemctl not found.".into(),
        };
    }
    match Command::new("systemctl")
        .args(["--user", "restart", "pipewire", "pipewire-pulse", "wireplumber"])
        .output()
    {
        Ok(o) if o.status.success() => ActionResult {
            ok: true,
            refused: false,
            message: "Audio stack restarted (pipewire, pipewire-pulse, wireplumber).".into(),
        },
        Ok(o) => {
            let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
            ActionResult {
                ok: false,
                refused: false,
                message: if err.is_empty() {
                    "Restart failed.".into()
                } else {
                    err
                },
            }
        }
        Err(e) => ActionResult {
            ok: false,
            refused: false,
            message: format!("Restart failed: {e}"),
        },
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct NetInterface {
    pub name: String,
    pub operstate: String,
    pub up: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct NetworkScan {
    pub interfaces: Vec<NetInterface>,
    pub link_ok: bool,
    pub gateway_iface: Option<String>,
    pub gateway_ip: Option<String>,
    pub router_ok: bool,
    pub nameservers: Vec<String>,
    pub dns_ok: bool,
    pub stuck_vpn_dns: bool,
    pub internet_status: String,
    pub issues: Vec<String>,
    pub ok: bool,
}

fn default_gateway() -> (Option<String>, Option<String>) {
    let raw = sysroot::read_text("/proc/net/route").unwrap_or_default();
    for line in raw.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() >= 3 && cols[1] == "00000000" {
            if let Ok(gw_int) = u32::from_str_radix(cols[2], 16) {
                let ip = format!(
                    "{}.{}.{}.{}",
                    gw_int & 0xFF,
                    (gw_int >> 8) & 0xFF,
                    (gw_int >> 16) & 0xFF,
                    (gw_int >> 24) & 0xFF
                );
                return (Some(cols[0].to_string()), Some(ip));
            }
        }
    }
    (None, None)
}

pub fn probe_dns_with_timeout(host: &str, port: u16, timeout_ms: u64) -> (bool, String) {
    let addr_str = format!("{host}:{port}");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let res = addr_str.to_socket_addrs().map(|_| ()).map_err(|e| e.to_string());
        let _ = tx.send(res);
    });
    match rx.recv_timeout(Duration::from_millis(timeout_ms)) {
        Ok(Ok(())) => (true, "Reachable (DNS resolved)".into()),
        Ok(Err(e)) => (false, format!("Unreachable ({e})")),
        Err(_) => (
            false,
            format!(
                "Unreachable (DNS lookup timed out after {:.1}s)",
                timeout_ms as f64 / 1000.0
            ),
        ),
    }
}

pub fn scan_network(probe_internet: bool, dns_timeout_ms: u64) -> NetworkScan {
    let mut ifaces = Vec::new();
    for name in sysroot::listdir("/sys/class/net") {
        if name == "lo" {
            continue;
        }
        let state = sysroot::read_text(&format!("/sys/class/net/{name}/operstate"))
            .unwrap_or_else(|| "unknown".into());
        let carrier = sysroot::read_text(&format!("/sys/class/net/{name}/carrier"));
        let up = state == "up" || carrier.as_deref() == Some("1");
        ifaces.push(NetInterface {
            name,
            operstate: state,
            up,
        });
    }

    let link_ok = ifaces.iter().any(|i| i.up);
    let (gw_iface, gw_ip) = default_gateway();
    let router_ok = gw_ip.is_some();

    let resolv_txt = sysroot::read_text("/etc/resolv.conf").unwrap_or_default();
    let nameservers: Vec<String> = resolv_txt
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.starts_with("nameserver ") {
                trimmed.split_whitespace().nth(1).map(str::to_string)
            } else {
                None
            }
        })
        .collect();

    let vpn_ifaces: Vec<&NetInterface> = ifaces
        .iter()
        .filter(|i| {
            ["tun", "tap", "wg", "tailscale", "proton"]
                .iter()
                .any(|p| i.name.starts_with(p))
        })
        .collect();
    let vpn_up = vpn_ifaces.iter().any(|i| i.up);
    let mut stuck_vpn_dns = false;
    if !sysroot::is_mocked() && which_exists("resolvectl") {
        if let Ok(out) = Command::new("resolvectl").arg("status").output() {
            if out.status.success() {
                let stdout = String::from_utf8_lossy(&out.stdout);
                if stdout.contains("~.") && !vpn_up && !vpn_ifaces.is_empty() {
                    stuck_vpn_dns = true;
                }
            }
        }
    }

    let mut dns_ok = !nameservers.is_empty();
    let mut internet_status = "Skipped (offline/fast scan)".to_string();
    if probe_internet && !sysroot::is_mocked() {
        let (ok_dns, msg) = probe_dns_with_timeout("deb.debian.org", 443, dns_timeout_ms);
        internet_status = msg;
        if ok_dns {
            dns_ok = true;
        }
    }

    let mut issues = Vec::new();
    if !link_ok {
        issues.push("No active network link (Ethernet unplugged or Wi-Fi disconnected).".into());
    } else if !router_ok {
        issues.push("Link is up, but no default router/gateway route was found.".into());
    }
    if !dns_ok {
        issues.push("No DNS nameservers configured in /etc/resolv.conf.".into());
    }
    if stuck_vpn_dns {
        issues.push("Possible stuck VPN DNS routing (~.) with VPN interface down.".into());
    }

    let ok = issues.is_empty();
    NetworkScan {
        interfaces: ifaces,
        link_ok,
        gateway_iface: gw_iface,
        gateway_ip: gw_ip,
        router_ok,
        nameservers,
        dns_ok,
        stuck_vpn_dns,
        internet_status,
        issues,
        ok,
    }
}

pub fn flush_dns() -> ActionResult {
    if let Some(why) = safety::gate(false) {
        return ActionResult {
            ok: false,
            refused: true,
            message: why,
        };
    }
    if !which_exists("resolvectl") {
        return ActionResult {
            ok: false,
            refused: false,
            message: "resolvectl is not installed.".into(),
        };
    }
    match Command::new("resolvectl").arg("flush-caches").output() {
        Ok(o) if o.status.success() => ActionResult {
            ok: true,
            refused: false,
            message: "System DNS cache flushed.".into(),
        },
        Ok(o) => {
            let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
            ActionResult {
                ok: false,
                refused: false,
                message: if err.is_empty() {
                    "Failed to flush DNS.".into()
                } else {
                    err
                },
            }
        }
        Err(e) => ActionResult {
            ok: false,
            refused: false,
            message: format!("Failed to flush DNS: {e}"),
        },
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct BluetoothScan {
    pub ok: bool,
    pub lockup_detected: bool,
    pub matches: Vec<String>,
    pub issues: Vec<String>,
    pub tip: String,
    pub source: String,
}

fn matches_bt_lockup(line: &str) -> bool {
    let low = line.to_ascii_lowercase();
    if let Some(idx) = low.find("fw") {
        let rest = &low[idx..];
        if rest.contains("download")
            && rest.contains("error")
            && rest.contains("recovery")
            && rest.contains("failed")
            && rest.contains("-19")
        {
            return true;
        }
    }
    if let Some(idx) = low.find("btusb") {
        if low[idx..].contains("-19") {
            return true;
        }
    }
    false
}

pub fn scan_bluetooth(klog_text: Option<&str>) -> BluetoothScan {
    let mut source = if klog_text.is_some() {
        "klog_text"
    } else {
        "none"
    };
    let text_owned: String;
    let text: &str = if let Some(t) = klog_text {
        t
    } else if let Some(mock) = sysroot::read_text("/run/user/1000/syscheck_bt_klog") {
        source = "mock";
        text_owned = mock;
        &text_owned
    } else if !sysroot::is_mocked() {
        let mut collected = String::new();
        if which_exists("journalctl") {
            if let Ok(out) = Command::new("journalctl")
                .args(["-k", "-b", "-n", "200", "--no-pager", "-o", "cat"])
                .output()
            {
                if out.status.success() {
                    let s = String::from_utf8_lossy(&out.stdout).into_owned();
                    if !s.trim().is_empty() {
                        collected = s;
                        source = "journalctl";
                    }
                }
            }
        }
        if source == "none" && which_exists("dmesg") {
            if let Ok(out) = Command::new("dmesg").output() {
                if out.status.success() {
                    collected = String::from_utf8_lossy(&out.stdout).into_owned();
                    source = "dmesg";
                }
            }
        }
        text_owned = collected;
        &text_owned
    } else {
        ""
    };

    let mut matches = Vec::new();
    for line in text.lines() {
        if matches_bt_lockup(line) {
            let s: String = line.trim().chars().take(200).collect();
            matches.push(s);
        }
    }
    let mut issues = Vec::new();
    let mut tip = String::new();
    if !matches.is_empty() {
        issues.push(
            "Bluetooth firmware download recovery failed (-19) on USB controller (btusb).".into(),
        );
        tip = "Intel AX200/AX201 Bluetooth controllers can enter a USB radio lockup after a warm reboot from another OS. Perform a full power-off for 10 seconds (cold boot) to reset the USB Bluetooth controller.".into();
    }
    matches.truncate(5);
    BluetoothScan {
        ok: issues.is_empty(),
        lockup_detected: !matches.is_empty(),
        matches,
        issues,
        tip,
        source: source.into(),
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct AudioNetScan {
    pub audio: AudioScan,
    pub bluetooth: BluetoothScan,
    pub network: NetworkScan,
}

pub fn scan(probe_internet: bool) -> AudioNetScan {
    AudioNetScan {
        audio: scan_audio(),
        bluetooth: scan_bluetooth(None),
        network: scan_network(probe_internet, 3000),
    }
}
