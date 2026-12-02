//! NetworkManager dispatcher logic for dual-NIC subnet route healing
//! (1:1 with `system/90-nfua-route-heal`).

use std::fs;
use std::net::Ipv4Addr;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use serde_json::Value;

pub const ACTIONS: &[&str] = &["up", "down", "dhcp4-change", "connectivity-change", "reapply"];
pub const ETHERNET_METRIC: u64 = 100;
pub const WIRELESS_METRIC: u64 = 600;
pub const OTHER_METRIC: u64 = 700;
pub const SYS_NET: &str = "/sys/class/net";

pub fn ip_binary() -> String {
    for p in ["/usr/sbin/ip", "/usr/bin/ip", "/sbin/ip", "/bin/ip"] {
        if let Ok(meta) = fs::metadata(p) {
            if meta.is_file() && (meta.permissions().mode() & 0o111) != 0 {
                return p.to_string();
            }
        }
    }
    "ip".to_string()
}

pub fn nic_kind(name: &str, sys_net: &Path) -> &'static str {
    let d = sys_net.join(name);
    if d.join("wireless").exists() || d.join("phy80211").exists() {
        return "wireless";
    }
    match fs::read_to_string(d.join("type")) {
        Ok(s) if s.trim() == "1" => "ethernet",
        _ => "other",
    }
}

pub fn is_physical(name: &str, sys_net: &Path) -> bool {
    name != "lo" && sys_net.join(name).join("device").exists()
}

fn kind_metric(kind: &str) -> u64 {
    match kind {
        "ethernet" => ETHERNET_METRIC,
        "wireless" => WIRELESS_METRIC,
        _ => OTHER_METRIC,
    }
}

/// Compute IPv4 subnet CIDR string (`198.51.100.50`, `24` -> `"198.51.100.0/24"`).
pub fn ipv4_network(addr: &str, prefixlen: u32) -> Option<String> {
    if prefixlen > 32 {
        return None;
    }
    let ip: Ipv4Addr = addr.parse().ok()?;
    let mask: u32 = if prefixlen == 0 {
        0
    } else {
        !0u32 << (32 - prefixlen)
    };
    let net = Ipv4Addr::from(u32::from(ip) & mask);
    Some(format!("{net}/{prefixlen}"))
}

fn run_json<F>(run: &mut F, argv: &[String]) -> Option<Vec<Value>>
where
    F: FnMut(&[String]) -> Result<String, String>,
{
    let raw = run(argv).ok()?;
    if raw.trim().is_empty() {
        return None;
    }
    match serde_json::from_str::<Value>(&raw).ok()? {
        Value::Array(arr) => Some(arr),
        _ => None,
    }
}

/// Add back every missing subnet route on physical interfaces that are up;
/// returns the list of `ip` commands executed.
pub fn heal<F, L>(run: &mut F, ip: &str, sys_net: &Path, mut log: L) -> Vec<Vec<String>>
where
    F: FnMut(&[String]) -> Result<String, String>,
    L: FnMut(&str),
{
    let route_cmd: Vec<String> = [ip, "-j", "-4", "route", "show", "table", "all"]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let Some(raw_routes) = run_json(run, &route_cmd) else {
        log("could not read the routing table (ip -j route failed): nothing changed");
        return Vec::new();
    };
    let mut routes: Vec<Value> = raw_routes
        .into_iter()
        .filter(|v| v.is_object())
        .collect();

    let addr_cmd: Vec<String> = [ip, "-j", "-4", "addr", "show"]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let Some(links) = run_json(run, &addr_cmd) else {
        log("could not read the addresses (ip -j addr failed): nothing changed");
        return Vec::new();
    };

    let mut addrs: Vec<(String, String, String)> = Vec::new();
    for link in links {
        let Some(obj) = link.as_object() else {
            continue;
        };
        let name = obj
            .get("ifname")
            .and_then(Value::as_str)
            .unwrap_or("");
        let oper = obj
            .get("operstate")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !is_physical(name, sys_net) || !matches!(oper, "UP" | "UNKNOWN") {
            continue;
        }
        let Some(info_list) = obj.get("addr_info").and_then(Value::as_array) else {
            continue;
        };
        for a in info_list {
            let fam = a.get("family").and_then(Value::as_str).unwrap_or("inet");
            let scope = a.get("scope").and_then(Value::as_str).unwrap_or("");
            let local = a.get("local").and_then(Value::as_str).unwrap_or("");
            if fam != "inet" || scope != "global" || local.is_empty() {
                continue;
            }
            let prefixlen = a
                .get("prefixlen")
                .and_then(Value::as_u64)
                .unwrap_or(32) as u32;
            if prefixlen >= 32 {
                continue;
            }
            if let Some(net) = ipv4_network(local, prefixlen) {
                addrs.push((name.to_string(), local.to_string(), net));
            }
        }
    }

    let mut done = Vec::new();
    for (name, addr, net) in addrs {
        let exists = routes.iter().any(|r| {
            r.get("dev").and_then(Value::as_str) == Some(name.as_str())
                && r.get("dst").and_then(Value::as_str) == Some(net.as_str())
        });
        if exists {
            continue;
        }
        let metric = routes
            .iter()
            .find(|r| {
                r.get("dev").and_then(Value::as_str) == Some(name.as_str())
                    && r.get("dst").and_then(Value::as_str) == Some("default")
                    && r.get("table").is_none()
            })
            .map(|r| r.get("metric").and_then(Value::as_u64).unwrap_or(0))
            .unwrap_or_else(|| kind_metric(nic_kind(&name, sys_net)));

        let argv: Vec<String> = vec![
            ip.to_string(),
            "-4".to_string(),
            "route".to_string(),
            "add".to_string(),
            net.clone(),
            "dev".to_string(),
            name.clone(),
            "proto".to_string(),
            "kernel".to_string(),
            "scope".to_string(),
            "link".to_string(),
            "src".to_string(),
            addr,
            "metric".to_string(),
            metric.to_string(),
        ];
        match run(&argv) {
            Ok(_) => log(&format!(
                "{name}: the subnet route {net} was missing; added it back with metric {metric}"
            )),
            Err(e) => log(&format!(
                "{name}: could not add the subnet route {net} ({e})"
            )),
        }
        routes.push(serde_json::json!({
            "dev": name,
            "dst": net,
            "metric": metric,
        }));
        done.push(argv);
    }
    done
}

fn run_real(argv: &[String]) -> Result<String, String> {
    if argv.is_empty() {
        return Err("empty argv".to_string());
    }
    let out = Command::new(&argv[0])
        .args(&argv[1..])
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() {
            format!("exit {}", out.status.code().unwrap_or(1))
        } else {
            err
        });
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// CLI dispatcher entry point (`--route-heal IFACE ACTION` or `90-nfua-route-heal IFACE ACTION`).
pub fn main_route_heal(args: &[String]) -> i32 {
    let action = args.get(1).map(String::as_str).unwrap_or("");
    if !ACTIONS.contains(&action) {
        return 0;
    }
    let ip = ip_binary();
    let mut runner = run_real;
    let _ = heal(&mut runner, &ip, Path::new(SYS_NET), |msg| {
        eprintln!("nfua-route-heal: {msg}");
    });
    0
}
