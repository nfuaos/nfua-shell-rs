//! Read-only adapter diagnostics (`diagnose.py` H-26 parity).
//!
//! Every gateway ping and DNS UDP query leaves strictly through the diagnosed adapter
//! (`ping -I <iface>`, link-local IPv6 scope `%<iface>`, DNS socket `SO_BINDTODEVICE`
//! + adapter source address bind). Honors `$NFUA_NETWORK_PROBE` in test bus mode.

use crate::consts as K;
use crate::gate;
use crate::model::{self, Device, NetworkSnapshot};
use serde::{Deserialize, Serialize};
use std::env;
use std::ffi::CString;
use std::fs;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::os::fd::AsRawFd;
use std::process::Command;
use std::str::FromStr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagRow {
    pub check: String,
    pub status: String, // "ok" | "warn" | "fail" | "skip"
    pub text: String,
    pub advice: String,
}

fn row(check: &str, status: &str, text: impl Into<String>, advice: impl Into<String>) -> DiagRow {
    DiagRow {
        check: check.to_string(),
        status: status.to_string(),
        text: text.into(),
        advice: advice.into(),
    }
}

fn standin() -> Option<serde_json::Value> {
    let path = env::var("NFUA_NETWORK_PROBE").ok()?;
    if path.is_empty() || !gate::test_bus() {
        return None;
    }
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn standin_answer(table: Option<&serde_json::Value>, ip: &str, iface: &str) -> bool {
    let Some(map) = table.and_then(|v| v.as_object()) else {
        return false;
    };
    if !iface.is_empty() {
        let key = format!("{ip}@{iface}");
        if let Some(v) = map.get(&key) {
            return v.as_bool().unwrap_or(false);
        }
    }
    map.get(ip).and_then(|v| v.as_bool()).unwrap_or(false)
}

pub fn ping_argv(ip: &str, iface: &str, timeout_secs: u64) -> Vec<String> {
    let mut argv = vec![
        "ping".to_string(),
        "-n".to_string(),
        "-c".to_string(),
        "1".to_string(),
        "-W".to_string(),
        timeout_secs.max(1).to_string(),
    ];
    let mut target = ip.to_string();
    if !iface.is_empty() {
        argv.push("-I".to_string());
        argv.push(iface.to_string());
        if !ip.contains('%') && model::is_ipv6_link_local(ip) {
            target = format!("{ip}%{iface}");
        }
    }
    argv.push(target);
    argv
}

pub fn ping(ip: &str, iface: &str) -> bool {
    if let Some(s) = standin() {
        return standin_answer(s.get("ping"), ip, iface);
    }
    if gate::in_harness() {
        return false;
    }
    let argv = ping_argv(ip, iface, 2);
    Command::new(&argv[0])
        .args(&argv[1..])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

pub fn source_address(dev: &Device, server: &str) -> String {
    let clean = server.split('%').next().unwrap_or(server);
    let Ok(addr) = IpAddr::from_str(clean) else {
        return String::new();
    };
    match addr {
        IpAddr::V4(_) => {
            if let Some((ip, _)) = dev
                .ip4
                .addresses
                .iter()
                .find(|(a, _)| !model::is_ipv4_link_local(a))
            {
                return ip.clone();
            }
            dev.ip4
                .addresses
                .first()
                .map(|(a, _)| a.clone())
                .unwrap_or_default()
        }
        IpAddr::V6(_) => {
            let want_ll = model::is_ipv6_link_local(clean);
            dev.ip6
                .addresses
                .iter()
                .find(|(a, _)| model::is_ipv6_link_local(a) == want_ll)
                .map(|(a, _)| a.clone())
                .unwrap_or_default()
        }
    }
}

pub fn dns_query(server: &str, iface: &str, source: &str) -> bool {
    if let Some(s) = standin() {
        return standin_answer(s.get("dns"), server, iface);
    }
    if gate::in_harness() {
        return false;
    }
    let clean = server.split('%').next().unwrap_or(server);
    let Ok(target_ip) = IpAddr::from_str(clean) else {
        return false;
    };
    let bind_addr: SocketAddr = if !source.is_empty() {
        let sclean = source.split('%').next().unwrap_or(source);
        match IpAddr::from_str(sclean) {
            Ok(ip) => SocketAddr::new(ip, 0),
            Err(_) => {
                if target_ip.is_ipv6() {
                    SocketAddr::from(([0u16; 8], 0))
                } else {
                    SocketAddr::from(([0u8; 4], 0))
                }
            }
        }
    } else if target_ip.is_ipv6() {
        SocketAddr::from(([0u16; 8], 0))
    } else {
        SocketAddr::from(([0u8; 4], 0))
    };

    let Ok(sock) = UdpSocket::bind(bind_addr) else {
        return false;
    };
    if !iface.is_empty() {
        if let Ok(c_if) = CString::new(iface) {
            unsafe {
                let _ = libc::setsockopt(
                    sock.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_BINDTODEVICE,
                    c_if.as_ptr() as *const libc::c_void,
                    (iface.len() + 1) as libc::socklen_t,
                );
            }
        }
    }
    let _ = sock.set_read_timeout(Some(Duration::from_millis(1500)));
    let _ = sock.set_write_timeout(Some(Duration::from_millis(1500)));

    let qid = (SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(1)
        & 0xffff) as u16;
    let mut pkt = [0u8; 17];
    pkt[0..2].copy_from_slice(&qid.to_be_bytes());
    pkt[2..4].copy_from_slice(&0x0100u16.to_be_bytes());
    pkt[4..6].copy_from_slice(&1u16.to_be_bytes());
    // root zone '.' (0x00), QTYPE=NS (2), QCLASS=IN (1)
    pkt[12] = 0;
    pkt[13..15].copy_from_slice(&2u16.to_be_bytes());
    pkt[15..17].copy_from_slice(&1u16.to_be_bytes());

    let dest = SocketAddr::new(target_ip, 53);
    if sock.send_to(&pkt, dest).is_err() {
        return false;
    }
    let mut buf = [0u8; 512];
    let Ok((n, _)) = sock.recv_from(&mut buf) else {
        return false;
    };
    if n < 12 {
        return false;
    }
    let rid = u16::from_be_bytes([buf[0], buf[1]]);
    let flags = u16::from_be_bytes([buf[2], buf[3]]);
    rid == qid && (flags & 0x8000) != 0 && (flags & 0x000f) != 5
}

pub fn run(snap: &NetworkSnapshot, dev: Option<&Device>) -> Vec<DiagRow> {
    let mut rows = Vec::new();
    if !snap.running {
        rows.push(row(
            "NetworkManager",
            "fail",
            "NetworkManager is not running.",
            "Start it again (it runs as a system service), or restart the computer.",
        ));
        return rows;
    }
    rows.push(row("NetworkManager", "ok", "NetworkManager is running.", ""));
    let Some(d) = dev else {
        rows.push(row(
            "Adapter",
            "fail",
            "The network adapter is not there any more.",
            "Check that it is plugged in (USB) or enabled in the firmware settings.",
        ));
        return rows;
    };
    let name = if d.connection_id.is_empty() {
        &d.iface
    } else {
        &d.connection_id
    };
    if !d.managed {
        rows.push(row(
            "Adapter",
            "fail",
            format!("{} is not managed by NetworkManager.", d.iface),
            "Another program or a configuration file controls it.",
        ));
        return rows;
    }
    if d.disabled {
        rows.push(row(
            "Adapter",
            "fail",
            format!("{} is disabled.", d.iface),
            "Enable it in Network Connections.",
        ));
        return rows;
    }
    if d.firmware_missing {
        rows.push(row(
            "Adapter",
            "fail",
            format!("The driver's firmware for {} is missing.", d.iface),
            "Install the firmware package for this adapter.",
        ));
        return rows;
    }
    rows.push(row(
        "Adapter",
        "ok",
        format!(
            "{} is present and enabled.",
            if d.description.is_empty() {
                &d.iface
            } else {
                &d.description
            }
        ),
        "",
    ));

    let st = d.state;
    if d.kind == "ethernet" {
        if !d.carrier {
            rows.push(row(
                "Cable",
                "fail",
                format!("No network cable is connected to {}.", d.iface),
                "Plug the cable in firmly at both ends, or try another cable or port.",
            ));
            return rows;
        }
        let sp = model::speed_text(d.speed);
        let sp_str = if sp.is_empty() {
            String::new()
        } else {
            format!(" ({sp})")
        };
        rows.push(row(
            "Cable",
            "ok",
            format!("The cable is connected{sp_str}."),
            "",
        ));
    } else if d.kind == "wifi" {
        if !snap.wireless.enabled || !snap.wireless.hardware {
            rows.push(row(
                "Wi-Fi",
                "fail",
                "Wi-Fi is turned off.",
                if snap.wireless.hardware {
                    "Turn Wi-Fi on (and airplane mode off)."
                } else {
                    "A switch or key on the computer turned the radio off."
                },
            ));
            return rows;
        }
        if st != K::ACTIVATED {
            let r = K::reason_word(d.reason);
            let r_txt = if r.is_empty() {
                String::new()
            } else {
                format!(": {r}")
            };
            rows.push(row(
                "Wi-Fi",
                "fail",
                format!("Not connected to a Wi-Fi network{r_txt}."),
                if K::is_wrong_key_reason(d.reason) {
                    "Check the network security key and connect again."
                } else {
                    "Pick a network in the Wi-Fi list."
                },
            ));
            return rows;
        }
        rows.push(row("Wi-Fi", "ok", format!("Connected to \"{name}\"."), ""));
    }

    if K::is_activating(st) {
        rows.push(row(
            "Connection",
            "warn",
            format!("{name} is still connecting."),
            "Wait a moment and run the check again.",
        ));
        return rows;
    }
    if st != K::ACTIVATED {
        let r = K::reason_word(d.reason);
        let r_txt = if r.is_empty() {
            String::new()
        } else {
            format!(": {r}")
        };
        rows.push(row(
            "Connection",
            "fail",
            format!("{} is not connected{r_txt}.", d.iface),
            if matches!(d.reason, 5 | 17) {
                "The network's address service (DHCP) did not answer: restart the router, or set a fixed address."
            } else {
                "Connect it from Network Connections."
            },
        ));
        return rows;
    }

    let v4: Vec<String> = d.ip4.addresses.iter().map(|(a, _)| a.clone()).collect();
    let v6g: Vec<String> = d
        .ip6
        .addresses
        .iter()
        .filter(|(a, _)| !model::is_ipv6_link_local(a))
        .map(|(a, _)| a.clone())
        .collect();
    if v4.is_empty() && v6g.is_empty() {
        rows.push(row(
            "Address",
            "fail",
            format!("{} has no IP address.", d.iface),
            "The network did not give an address: restart the router, or set a fixed address in IPv4 properties.",
        ));
        return rows;
    }
    if !v4.is_empty() && v4.iter().all(|a| model::is_ipv4_link_local(a)) && v6g.is_empty() {
        rows.push(row(
            "Address",
            "fail",
            format!(
                "Only an automatic private address ({}): no answer from the network's address service.",
                v4[0]
            ),
            "Restart the router, or set a fixed address in IPv4 properties.",
        ));
        return rows;
    }
    let mut all_ips = v4;
    all_ips.extend(v6g);
    rows.push(row(
        "Address",
        "ok",
        format!("IP address {}.", all_ips.join(", ")),
        "",
    ));

    let gw = if !d.ip4.gateway.is_empty() {
        d.ip4.gateway.as_str()
    } else {
        d.ip6.gateway.as_str()
    };
    let via = if d.ip_iface.is_empty() {
        d.iface.as_str()
    } else {
        d.ip_iface.as_str()
    };
    if gw.is_empty() {
        rows.push(row(
            "Gateway",
            "warn",
            "No default gateway: only the local network can be reached.",
            "Set the default gateway in IPv4 properties, or obtain the settings automatically.",
        ));
    } else if ping(gw, via) {
        rows.push(row(
            "Gateway",
            "ok",
            format!("The default gateway {gw} answers."),
            "",
        ));
    } else {
        rows.push(row(
            "Gateway",
            "fail",
            format!("The default gateway {gw} does not answer."),
            "Restart the router. If the address was set by hand, check the gateway address.",
        ));
    }

    let mut servers = d.ip4.dns.clone();
    servers.extend(d.ip6.dns.clone());
    if servers.is_empty() {
        rows.push(row(
            "DNS",
            "warn",
            "No DNS server: names (web addresses) cannot be looked up.",
            "Set a DNS server in IPv4 properties, or obtain it automatically.",
        ));
    } else {
        let good: Vec<String> = servers
            .iter()
            .filter(|sv| dns_query(sv, via, &source_address(d, sv)))
            .cloned()
            .collect();
        if !good.is_empty() {
            rows.push(row(
                "DNS",
                "ok",
                format!("DNS server {} answers.", good.join(", ")),
                "",
            ));
        } else {
            rows.push(row(
                "DNS",
                "fail",
                format!("No DNS server answers ({}).", servers.join(", ")),
                "Check the DNS server addresses in IPv4 properties, or obtain them automatically.",
            ));
        }
    }

    if d.primary {
        match snap.connectivity {
            K::CONN_FULL => rows.push(row("Internet", "ok", "The Internet can be reached.", "")),
            K::CONN_PORTAL => rows.push(row(
                "Internet",
                "warn",
                "A sign-in page stands between this network and the Internet.",
                "Open a web browser and sign in.",
            )),
            K::CONN_UNKNOWN => rows.push(row(
                "Internet",
                "skip",
                "Internet access is not checked on this computer.",
                "",
            )),
            _ => rows.push(row(
                "Internet",
                "fail",
                "No Internet access through this connection.",
                "Restart the router and modem; check with the provider.",
            )),
        }
    }
    rows
}

pub fn verdict(rows: &[DiagRow]) -> (&'static str, String) {
    if let Some(r) = rows.iter().find(|r| r.status == "fail") {
        return ("fail", format!("Problem found: {}", r.text));
    }
    if let Some(r) = rows.iter().find(|r| r.status == "warn") {
        return ("warn", format!("Something to look at: {}", r.text));
    }
    ("ok", "No problem found.".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ping_argv_interface_binding() {
        let a4 = ping_argv("192.0.2.1", "eth0", 2);
        assert!(a4.contains(&"-I".to_string()));
        assert!(a4.contains(&"eth0".to_string()));
        assert_eq!(a4.last().map(|s| s.as_str()), Some("192.0.2.1"));

        let a6 = ping_argv("fe80::1", "eth1", 2);
        assert_eq!(a6.last().map(|s| s.as_str()), Some("fe80::1%eth1"));
    }

    #[test]
    fn test_verdict() {
        let ok_rows = vec![row("NetworkManager", "ok", "NetworkManager is running.", "")];
        assert_eq!(verdict(&ok_rows), ("ok", "No problem found.".to_string()));
    }
}
