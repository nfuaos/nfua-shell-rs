//! IPv4 / IPv6 form state, strict field validation, and warning-tier planning (`ipconf.py` parity).

use crate::consts as K;
use crate::model::{self, Device, IpSettings, StaticRoute};
use crate::nm::{self, RawProfile};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::str::FromStr;
use zbus::zvariant::OwnedValue;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpForm {
    pub auto: bool,
    pub addresses: Vec<(String, u32)>,
    pub gateway: String,
    pub dns_auto: bool,
    pub dns: Vec<String>,
    pub dns_also_auto: bool,
    pub search: Vec<String>,
    pub metric: i64,
    pub enabled: bool,
    pub method_other: String,
    pub method: String,
    #[serde(default)]
    pub routes: Vec<StaticRoute>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Problem {
    pub field: String,
    pub text: String,
    pub level: String, // "error" | "warn"
}

pub fn form_of(ip: &IpSettings) -> IpForm {
    let m = if ip.method.is_empty() {
        "auto".to_string()
    } else {
        ip.method.clone()
    };
    let other = if matches!(m.as_str(), "auto" | "manual" | "disabled" | "ignore") {
        String::new()
    } else {
        m.clone()
    };
    let dns = ip.dns.clone();
    IpForm {
        auto: m != "manual",
        addresses: ip.addresses.clone(),
        gateway: ip.gateway.clone(),
        dns_auto: dns.is_empty(),
        dns_also_auto: !dns.is_empty() && !ip.ignore_auto_dns && m != "manual",
        dns,
        search: ip.search.clone(),
        metric: ip.metric,
        enabled: !matches!(m.as_str(), "disabled" | "ignore"),
        method_other: other,
        method: m,
        routes: ip.routes.clone(),
    }
}

pub fn parse_mask(text: &str) -> Result<u32, String> {
    let t = text.trim().trim_start_matches('/');
    if t.is_empty() {
        return Err("Enter a subnet mask.".to_string());
    }
    if t.chars().all(|c| c.is_ascii_digit()) {
        let n: u32 = t
            .parse()
            .map_err(|_| "A prefix length is between 1 and 32.".to_string())?;
        if !(1..=32).contains(&n) {
            return Err("A prefix length is between 1 and 32.".to_string());
        }
        return Ok(n);
    }
    let mask = Ipv4Addr::from_str(t).map_err(|_| format!("{t} is not a subnet mask."))?;
    let u = u32::from(mask);
    if u == 0 {
        return Err("A subnet mask of 0.0.0.0 is not allowed.".to_string());
    }
    let ones = u.leading_ones();
    if u.count_ones() != ones {
        return Err(format!(
            "{t} is not a valid subnet mask: its ones must come first."
        ));
    }
    Ok(ones)
}

pub fn parse_prefix6(text: &str) -> Result<u32, String> {
    let t = text.trim().trim_start_matches('/');
    if !t.chars().all(|c| c.is_ascii_digit()) || t.is_empty() {
        return Err("A subnet prefix length is a number from 1 to 128.".to_string());
    }
    let n: u32 = t
        .parse()
        .map_err(|_| "A subnet prefix length is a number from 1 to 128.".to_string())?;
    if !(1..=128).contains(&n) {
        return Err("A subnet prefix length is a number from 1 to 128.".to_string());
    }
    Ok(n)
}

pub fn check_address(text: &str, fam: u8, what: &str) -> Result<IpAddr, String> {
    let t = text.trim();
    if t.is_empty() {
        return Err(format!("Enter the {what}."));
    }
    if fam == 4 {
        let a = Ipv4Addr::from_str(t).map_err(|_| format!("{t} is not a valid IPv4 address."))?;
        if a.is_unspecified() {
            return Err(format!("{t} cannot be used as an {what}."));
        }
        if a.is_multicast() {
            return Err(format!(
                "{t} is a multicast address and cannot be used as an {what}."
            ));
        }
        if a.is_loopback() {
            return Err(format!("{t} is the computer's own loopback address."));
        }
        if a.octets()[0] >= 240 || t == "255.255.255.255" {
            return Err(format!("{t} is a reserved address."));
        }
        Ok(IpAddr::V4(a))
    } else {
        let clean = t.split('%').next().unwrap_or("");
        let a = Ipv6Addr::from_str(clean)
            .map_err(|_| format!("{t} is not a valid IPv6 address."))?;
        if a.is_unspecified() {
            return Err(format!("{t} cannot be used as an {what}."));
        }
        if a.is_multicast() {
            return Err(format!(
                "{t} is a multicast address and cannot be used as an {what}."
            ));
        }
        if a.is_loopback() {
            return Err(format!("{t} is the computer's own loopback address."));
        }
        Ok(IpAddr::V6(a))
    }
}

fn same_subnet(a: IpAddr, prefix: u32, b: IpAddr) -> bool {
    match (a, b) {
        (IpAddr::V4(v1), IpAddr::V4(v2)) => {
            let mask = if prefix == 0 {
                0
            } else {
                !0u32 << (32 - prefix.min(32))
            };
            (u32::from(v1) & mask) == (u32::from(v2) & mask)
        }
        (IpAddr::V6(v1), IpAddr::V6(v2)) => {
            let mask = if prefix == 0 {
                0
            } else {
                !0u128 << (128 - prefix.min(128))
            };
            (u128::from(v1) & mask) == (u128::from(v2) & mask)
        }
        _ => false,
    }
}

fn is_valid_dns_label(label: &str) -> bool {
    if label.is_empty() || label.len() > 63 {
        return false;
    }
    if label.starts_with('-') || label.ends_with('-') {
        return false;
    }
    label
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

pub fn check(form: &IpForm, fam: u8) -> Vec<Problem> {
    let mut out = Vec::new();
    if !form.enabled {
        return out;
    }
    let mut nets: Vec<(IpAddr, u32)> = Vec::new();
    if !form.auto {
        if form.addresses.is_empty() {
            out.push(Problem {
                field: "address0".into(),
                text: "Enter an IP address, or choose to obtain one automatically.".into(),
                level: "error".into(),
            });
        }
        let mut seen = Vec::new();
        let max_p = if fam == 4 { 32 } else { 128 };
        for (i, (addr, pfx)) in form.addresses.iter().enumerate() {
            let a = match check_address(addr, fam, "IP address") {
                Ok(a) => a,
                Err(e) => {
                    out.push(Problem {
                        field: format!("address{i}"),
                        text: e,
                        level: "error".into(),
                    });
                    continue;
                }
            };
            if let IpAddr::V4(v4) = a {
                if v4.is_link_local() {
                    out.push(Problem {
                        field: format!("address{i}"),
                        text: format!("{v4} is an automatic private address (169.254.x.x); a fixed address should come from your network's range."),
                        level: "warn".into(),
                    });
                }
            }
            if !(1..=max_p).contains(pfx) {
                out.push(Problem {
                    field: format!("prefix{i}"),
                    text: if fam == 4 {
                        "The subnet mask is not valid.".into()
                    } else {
                        "The subnet prefix length is not valid.".into()
                    },
                    level: "error".into(),
                });
                continue;
            }
            if let IpAddr::V4(v4) = a {
                if *pfx <= 30 {
                    let mask = !0u32 << (32 - pfx);
                    let u = u32::from(v4);
                    let net_addr = u & mask;
                    let bcast = net_addr | !mask;
                    if u == net_addr || u == bcast {
                        let which = if u == net_addr {
                            "the network's own address"
                        } else {
                            "the network's broadcast address"
                        };
                        out.push(Problem {
                            field: format!("address{i}"),
                            text: format!(
                                "{v4} is {which} for this subnet mask; choose another address."
                            ),
                            level: "error".into(),
                        });
                        continue;
                    }
                }
            }
            let s = a.to_string();
            if seen.contains(&s) {
                out.push(Problem {
                    field: format!("address{i}"),
                    text: format!("{s} is in the list twice."),
                    level: "error".into(),
                });
            }
            seen.push(s);
            nets.push((a, *pfx));
        }

        let gw = form.gateway.trim();
        if !gw.is_empty() {
            match check_address(gw, fam, "default gateway") {
                Ok(g) => {
                    if nets.iter().any(|(a, _)| *a == g) {
                        out.push(Problem {
                            field: "gateway".into(),
                            text: "The default gateway cannot be this computer's own address.".into(),
                            level: "error".into(),
                        });
                    } else if !nets.is_empty()
                        && !nets.iter().any(|(a, p)| same_subnet(*a, *p, g))
                        && !(fam == 6 && model::is_ipv6_link_local(gw))
                    {
                        out.push(Problem {
                            field: "gateway".into(),
                            text: format!("The default gateway {g} is not in the same network as the address. The connection may not reach other networks."),
                            level: "warn".into(),
                        });
                    }
                }
                Err(e) => {
                    out.push(Problem {
                        field: "gateway".into(),
                        text: e,
                        level: "error".into(),
                    });
                }
            }
        } else if !nets.is_empty() {
            out.push(Problem {
                field: "gateway".into(),
                text: "No default gateway: this computer will only reach its own network.".into(),
                level: "warn".into(),
            });
        }
    }

    if !form.dns_auto {
        let non_empty: Vec<&String> = form.dns.iter().filter(|d| !d.trim().is_empty()).collect();
        if non_empty.is_empty() {
            out.push(Problem {
                field: "dns0".into(),
                text: "Enter at least one DNS server, or choose to obtain the DNS server address automatically.".into(),
                level: "error".into(),
            });
        }
        let mut seen = Vec::new();
        for (i, d) in form.dns.iter().enumerate() {
            if d.trim().is_empty() {
                continue;
            }
            match check_address(d, fam, "DNS server") {
                Ok(a) => {
                    let s = a.to_string();
                    if seen.contains(&s) {
                        out.push(Problem {
                            field: format!("dns{i}"),
                            text: format!("{s} is in the list twice."),
                            level: "warn".into(),
                        });
                    }
                    seen.push(s);
                }
                Err(e) => {
                    out.push(Problem {
                        field: format!("dns{i}"),
                        text: e,
                        level: "error".into(),
                    });
                }
            }
        }
    }

    for (i, s) in form.search.iter().enumerate() {
        let s = s.trim().trim_end_matches('.');
        if s.is_empty() {
            continue;
        }
        if s.len() > 253 || !s.split('.').all(is_valid_dns_label) {
            out.push(Problem {
                field: format!("search{i}"),
                text: format!(
                    "{s} is not a valid DNS suffix (letters, digits, hyphens and dots)."
                ),
                level: "error".into(),
            });
        }
    }

    if form.metric != -1 && !(0..=4294967295i64).contains(&form.metric) {
        out.push(Problem {
            field: "metric".into(),
            text: "The interface metric is a number from 0 to 4294967295 (or automatic).".into(),
            level: "error".into(),
        });
    }
    out
}

pub fn errors(problems: &[Problem]) -> Vec<&Problem> {
    problems.iter().filter(|p| p.level == "error").collect()
}

pub fn classful_mask(addr: &str) -> &'static str {
    let first = addr
        .split('.')
        .next()
        .and_then(|s| s.parse::<u8>().ok())
        .unwrap_or(0);
    match first {
        1..=126 => "255.0.0.0",
        128..=191 => "255.255.0.0",
        192..=223 => "255.255.255.0",
        _ => "",
    }
}

pub fn summary(ip: &IpSettings, fam: u8) -> (String, String) {
    let m = if ip.method.is_empty() {
        "auto"
    } else {
        ip.method.as_str()
    };
    if matches!(m, "disabled" | "ignore") {
        return ("Off".to_string(), String::new());
    }
    let a = match m {
        "auto" | "dhcp" => {
            if fam == 4 {
                "Automatic (DHCP)".to_string()
            } else {
                "Automatic".to_string()
            }
        }
        "manual" => "Manual".to_string(),
        other => {
            let mut ch = other.chars();
            match ch.next() {
                None => "Automatic".to_string(),
                Some(c) => c.to_uppercase().collect::<String>() + ch.as_str(),
            }
        }
    };
    let d = if !ip.dns.is_empty() && (ip.ignore_auto_dns || m == "manual") {
        "Manual".to_string()
    } else {
        "Automatic".to_string()
    };
    (a, d)
}

/// Apply an `IpForm` onto a cloned `RawProfile` section (`"ipv4"` or `"ipv6"`).
pub fn apply_form_to_raw(raw: &mut RawProfile, form: &IpForm, fam: u8) -> Result<(), nm::NmError> {
    let sec_name = if fam == 4 { "ipv4" } else { "ipv6" };
    let sec = raw.entry(sec_name.to_string()).or_default();

    if !form.enabled {
        sec.insert(
            "method".into(),
            OwnedValue::try_from(zbus::zvariant::Value::from("disabled")).unwrap(),
        );
        sec.remove("address-data");
        sec.remove("addresses");
        sec.remove("gateway");
        return Ok(());
    }

    if form.auto {
        let method = if !form.method_other.is_empty() {
            form.method_other.as_str()
        } else {
            "auto"
        };
        sec.insert(
            "method".into(),
            OwnedValue::try_from(zbus::zvariant::Value::from(method)).unwrap(),
        );
        if form.method == "manual" {
            let empty_addrs: Vec<HashMap<String, OwnedValue>> = Vec::new();
            sec.insert(
                "address-data".into(),
                OwnedValue::try_from(zbus::zvariant::Value::from(empty_addrs)).unwrap(),
            );
            sec.remove("addresses");
            sec.remove("gateway");
        }
    } else {
        sec.insert(
            "method".into(),
            OwnedValue::try_from(zbus::zvariant::Value::from("manual")).unwrap(),
        );
        let mut addr_list: Vec<HashMap<String, OwnedValue>> = Vec::new();
        for (a, p) in &form.addresses {
            let clean = a.trim().split('%').next().unwrap_or("");
            let mut m = HashMap::new();
            m.insert(
                "address".to_string(),
                OwnedValue::try_from(zbus::zvariant::Value::from(clean)).unwrap(),
            );
            m.insert(
                "prefix".to_string(),
                OwnedValue::try_from(zbus::zvariant::Value::from(*p)).unwrap(),
            );
            addr_list.push(m);
        }
        sec.insert(
            "address-data".into(),
            OwnedValue::try_from(zbus::zvariant::Value::from(addr_list)).unwrap(),
        );
        sec.remove("addresses");
        let gw = form.gateway.trim().split('%').next().unwrap_or("");
        if gw.is_empty() {
            sec.remove("gateway");
        } else {
            sec.insert(
                "gateway".into(),
                OwnedValue::try_from(zbus::zvariant::Value::from(gw)).unwrap(),
            );
        }
    }

    sec.remove("dns-data");
    if form.dns_auto {
        if fam == 4 {
            let empty: Vec<u32> = Vec::new();
            sec.insert(
                "dns".into(),
                OwnedValue::try_from(zbus::zvariant::Value::from(empty)).unwrap(),
            );
        } else {
            let empty: Vec<Vec<u8>> = Vec::new();
            sec.insert(
                "dns".into(),
                OwnedValue::try_from(zbus::zvariant::Value::from(empty)).unwrap(),
            );
        }
        sec.insert(
            "ignore-auto-dns".into(),
            OwnedValue::try_from(zbus::zvariant::Value::from(false)).unwrap(),
        );
    } else {
        let servers: Vec<&str> = form
            .dns
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        if fam == 4 {
            let mut u32s = Vec::new();
            for s in servers {
                u32s.push(nm::ip4_to_u32(s)?);
            }
            sec.insert(
                "dns".into(),
                OwnedValue::try_from(zbus::zvariant::Value::from(u32s)).unwrap(),
            );
        } else {
            let mut vecs = Vec::new();
            for s in servers {
                vecs.push(nm::ip6_to_bytes(s)?);
            }
            sec.insert(
                "dns".into(),
                OwnedValue::try_from(zbus::zvariant::Value::from(vecs)).unwrap(),
            );
        }
        let ignore_auto = !(form.auto && form.dns_also_auto);
        sec.insert(
            "ignore-auto-dns".into(),
            OwnedValue::try_from(zbus::zvariant::Value::from(ignore_auto)).unwrap(),
        );
    }

    let search: Vec<String> = form
        .search
        .iter()
        .map(|s| s.trim().trim_end_matches('.').to_string())
        .filter(|s| !s.is_empty())
        .collect();
    sec.insert(
        "dns-search".into(),
        OwnedValue::try_from(zbus::zvariant::Value::from(search)).unwrap(),
    );
    sec.insert(
        "route-metric".into(),
        OwnedValue::try_from(zbus::zvariant::Value::from(form.metric)).unwrap(),
    );

    let mut route_list: Vec<HashMap<String, OwnedValue>> = Vec::new();
    for rt in &form.routes {
        let mut m = HashMap::new();
        m.insert(
            "dest".to_string(),
            OwnedValue::try_from(zbus::zvariant::Value::from(rt.dest.as_str())).unwrap(),
        );
        m.insert(
            "prefix".to_string(),
            OwnedValue::try_from(zbus::zvariant::Value::from(rt.prefix)).unwrap(),
        );
        if !rt.next_hop.trim().is_empty() {
            m.insert(
                "next-hop".to_string(),
                OwnedValue::try_from(zbus::zvariant::Value::from(rt.next_hop.trim())).unwrap(),
            );
        }
        if rt.metric >= 0 {
            m.insert(
                "metric".to_string(),
                OwnedValue::try_from(zbus::zvariant::Value::from(rt.metric as u32)).unwrap(),
            );
        }
        route_list.push(m);
    }
    sec.insert(
        "route-data".into(),
        OwnedValue::try_from(zbus::zvariant::Value::from(route_list)).unwrap(),
    );
    sec.remove("routes");
    Ok(())
}

/// Parse a static route line: `DEST/PREFIX [via NEXT_HOP] [metric N]` or `DEST/PREFIX NEXT_HOP [METRIC]`.
pub fn parse_route_line(line: &str, fam: u8) -> Result<StaticRoute, String> {
    let toks: Vec<&str> = line.split_whitespace().collect();
    if toks.is_empty() {
        return Err("Enter a destination network (e.g. 10.0.0.0/8 via 192.0.2.1).".into());
    }
    let (dest_s, pfx_s) = toks[0]
        .split_once('/')
        .ok_or_else(|| "Route destination must include /prefix (e.g. 10.0.0.0/8).".to_string())?;
    let dest = if fam == 4 {
        Ipv4Addr::from_str(dest_s)
            .map(|a| a.to_string())
            .map_err(|_| format!("{dest_s} is not a valid IPv4 route destination."))?
    } else {
        Ipv6Addr::from_str(dest_s)
            .map(|a| a.to_string())
            .map_err(|_| format!("{dest_s} is not a valid IPv6 route destination."))?
    };
    let max_p = if fam == 4 { 32 } else { 128 };
    let prefix: u32 = pfx_s
        .parse()
        .ok()
        .filter(|&p| p <= max_p)
        .ok_or_else(|| format!("Route prefix must be 0 to {max_p}."))?;
    let mut next_hop = String::new();
    let mut metric: i64 = -1;
    let mut i = 1usize;
    while i < toks.len() {
        let t = toks[i];
        if t.eq_ignore_ascii_case("via") && i + 1 < toks.len() {
            next_hop = toks[i + 1].to_string();
            i += 2;
        } else if t.eq_ignore_ascii_case("metric") && i + 1 < toks.len() {
            metric = toks[i + 1]
                .parse::<i64>()
                .ok()
                .filter(|&m| (0..=4294967295).contains(&m))
                .ok_or_else(|| "Route metric must be 0 to 4294967295.".to_string())?;
            i += 2;
        } else if next_hop.is_empty() {
            next_hop = t.to_string();
            i += 1;
        } else if metric < 0 {
            metric = t
                .parse::<i64>()
                .ok()
                .filter(|&m| (0..=4294967295).contains(&m))
                .ok_or_else(|| "Route metric must be 0 to 4294967295.".to_string())?;
            i += 1;
        } else {
            return Err(format!("Unexpected route token {t:?}."));
        }
    }
    if !next_hop.is_empty() {
        check_address(&next_hop, fam, "route next hop")?;
    }
    Ok(StaticRoute {
        dest,
        prefix,
        next_hop,
        metric,
    })
}

/// Validate a cloned MAC address value (empty, keyword `permanent`/`preserve`/`random`/`stable`, or `XX:XX:XX:XX:XX:XX`).
pub fn validate_mac(text: &str) -> Result<String, String> {
    let t = text.trim();
    if t.is_empty() {
        return Ok(String::new());
    }
    let lower = t.to_ascii_lowercase();
    if matches!(lower.as_str(), "permanent" | "preserve" | "random" | "stable") {
        return Ok(lower);
    }
    let parts: Vec<&str> = t.split(':').collect();
    if parts.len() == 6 && parts.iter().all(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_hexdigit())) {
        return Ok(t.to_ascii_uppercase());
    }
    Err("Enter a MAC address like 02:11:22:33:44:55, or leave blank (or random / stable / permanent).".into())
}

/// Apply adapter Properties dialog flags (`ipv4_enabled`, `ipv6_enabled`, `lldp_enabled`, `autoconnect`, `metered`) to `RawProfile`.
pub fn apply_props_to_raw(
    raw: &mut RawProfile,
    ipv4_enabled: bool,
    ipv6_enabled: bool,
    lldp_enabled: bool,
    autoconnect: bool,
    metered: bool,
) {
    let conn = raw.entry("connection".into()).or_default();
    conn.insert(
        "autoconnect".into(),
        OwnedValue::try_from(zbus::zvariant::Value::from(autoconnect)).unwrap(),
    );
    conn.insert(
        "metered".into(),
        OwnedValue::try_from(zbus::zvariant::Value::from(if metered {
            K::METERED_YES
        } else {
            K::METERED_NO
        }))
        .unwrap(),
    );
    conn.insert(
        "lldp".into(),
        OwnedValue::try_from(zbus::zvariant::Value::from(if lldp_enabled { 1i32 } else { 0i32 }))
            .unwrap(),
    );

    for (sec_name, want_en) in [("ipv4", ipv4_enabled), ("ipv6", ipv6_enabled)] {
        let cur_method = raw
            .get(sec_name)
            .and_then(|s| s.get("method"))
            .and_then(nm::val_str)
            .unwrap_or_else(|| "auto".to_string());
        let currently_disabled = matches!(cur_method.as_str(), "disabled" | "ignore");
        if !want_en && !currently_disabled {
            let sec = raw.entry(sec_name.into()).or_default();
            sec.insert(
                "method".into(),
                OwnedValue::try_from(zbus::zvariant::Value::from("disabled")).unwrap(),
            );
            sec.remove("address-data");
            sec.remove("addresses");
            sec.remove("gateway");
        } else if want_en && currently_disabled {
            let sec = raw.entry(sec_name.into()).or_default();
            sec.insert(
                "method".into(),
                OwnedValue::try_from(zbus::zvariant::Value::from("auto")).unwrap(),
            );
        }
    }
}

/// Apply Configure dialog link settings (MTU, speed/duplex, Wake-on-LAN, cloned MAC) to `RawProfile`.
pub fn apply_link_config_to_raw(
    raw: &mut RawProfile,
    mtu: Option<u32>,
    speed_key: &str,
    wol_magic: bool,
    cloned_mac: &str,
) {
    let prof_type = raw
        .get("connection")
        .and_then(|c| c.get("type"))
        .and_then(nm::val_str)
        .unwrap_or_else(|| "802-3-ethernet".to_string());
    let link_sec_name = if prof_type == "802-11-wireless" {
        "802-11-wireless"
    } else {
        "802-3-ethernet"
    };
    let sec = raw.entry(link_sec_name.into()).or_default();
    if let Some(m) = mtu {
        sec.insert(
            "mtu".into(),
            OwnedValue::try_from(zbus::zvariant::Value::from(m)).unwrap(),
        );
    } else {
        sec.remove("mtu");
    }
    if cloned_mac.is_empty() {
        sec.remove("cloned-mac-address");
    } else {
        sec.insert(
            "cloned-mac-address".into(),
            OwnedValue::try_from(zbus::zvariant::Value::from(cloned_mac)).unwrap(),
        );
    }
    if link_sec_name == "802-3-ethernet" {
        sec.insert(
            "wake-on-lan".into(),
            OwnedValue::try_from(zbus::zvariant::Value::from(if wol_magic {
                K::WOL_MAGIC
            } else {
                K::WOL_DEFAULT
            }))
            .unwrap(),
        );
        match speed_key {
            "auto" => {
                sec.insert(
                    "auto-negotiate".into(),
                    OwnedValue::try_from(zbus::zvariant::Value::from(true)).unwrap(),
                );
                sec.remove("speed");
                sec.remove("duplex");
            }
            "leave" | "" => {
                sec.insert(
                    "auto-negotiate".into(),
                    OwnedValue::try_from(zbus::zvariant::Value::from(false)).unwrap(),
                );
                sec.remove("speed");
                sec.remove("duplex");
            }
            other => {
                if let Some((sp_s, dup)) = other.split_once('/') {
                    if let Ok(sp) = sp_s.parse::<u32>() {
                        sec.insert(
                            "auto-negotiate".into(),
                            OwnedValue::try_from(zbus::zvariant::Value::from(false)).unwrap(),
                        );
                        sec.insert(
                            "speed".into(),
                            OwnedValue::try_from(zbus::zvariant::Value::from(sp)).unwrap(),
                        );
                        sec.insert(
                            "duplex".into(),
                            OwnedValue::try_from(zbus::zvariant::Value::from(dup)).unwrap(),
                        );
                    }
                }
            }
        }
    }
}

/// Compute diff + warning tier (`red` / `yellow` / `none`) between two `IpSettings`.
pub fn ip_change_tier(
    profile_id: &str,
    profile_path: &str,
    old: &IpSettings,
    new_form: &IpForm,
    fam: u8,
    dev: Option<&Device>,
) -> (&'static str, String, Vec<(String, String, String)>) {
    let mut changes: Vec<(String, String, String)> = Vec::new();
    let label = if fam == 4 { "IPv4" } else { "IPv6" };
    let new_method = if !new_form.enabled {
        "disabled"
    } else if new_form.auto {
        if new_form.method_other.is_empty() {
            "auto"
        } else {
            new_form.method_other.as_str()
        }
    } else {
        "manual"
    };

    let mut cut_change = false;
    if old.method != new_method {
        changes.push((
            format!("{label} address setting"),
            old.method.clone(),
            new_method.to_string(),
        ));
        cut_change = true;
    }
    let new_addrs = if !new_form.enabled || new_form.auto {
        Vec::new()
    } else {
        new_form.addresses.clone()
    };
    if old.addresses != new_addrs {
        let fmt_a = |v: &[(String, u32)]| -> String {
            if v.is_empty() {
                "(none)".into()
            } else {
                v.iter()
                    .map(|(a, p)| format!("{a}/{p}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        };
        changes.push((
            format!("{label} address"),
            fmt_a(&old.addresses),
            fmt_a(&new_addrs),
        ));
        cut_change = true;
    }
    let new_gw = if !new_form.enabled || new_form.auto {
        String::new()
    } else {
        new_form.gateway.trim().to_string()
    };
    if old.gateway != new_gw {
        changes.push((
            format!("{label} default gateway"),
            if old.gateway.is_empty() {
                "(none)".into()
            } else {
                old.gateway.clone()
            },
            if new_gw.is_empty() {
                "(none)".into()
            } else {
                new_gw
            },
        ));
        cut_change = true;
    }
    let new_dns: Vec<String> = if new_form.dns_auto {
        Vec::new()
    } else {
        new_form
            .dns
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    };
    if old.dns != new_dns {
        let fmt_d = |v: &[String]| -> String {
            if v.is_empty() {
                "(automatic)".into()
            } else {
                v.join(", ")
            }
        };
        changes.push((
            format!("{label} DNS servers"),
            fmt_d(&old.dns),
            fmt_d(&new_dns),
        ));
    }
    if old.search != new_form.search {
        changes.push((
            format!("{label} DNS suffixes"),
            if old.search.is_empty() {
                "(none)".into()
            } else {
                old.search.join(", ")
            },
            if new_form.search.is_empty() {
                "(none)".into()
            } else {
                new_form.search.join(", ")
            },
        ));
    }
    if old.metric != new_form.metric {
        let fm = |m: i64| {
            if m < 0 {
                "automatic".into()
            } else {
                m.to_string()
            }
        };
        changes.push((
            format!("{label} interface metric"),
            fm(old.metric),
            fm(new_form.metric),
        ));
    }
    if old.routes != new_form.routes {
        changes.push((
            format!("{label} static routes"),
            format!("{} route(s)", old.routes.len()),
            format!("{} route(s)", new_form.routes.len()),
        ));
    }

    let active = dev
        .map(|d| d.connection.as_deref() == Some(profile_path) && d.active.is_some())
        .unwrap_or(false);
    let primary = dev.map(|d| d.primary).unwrap_or(false);

    if changes.is_empty() {
        return ("none", "Nothing changes.".to_string(), changes);
    }
    if !active {
        return (
            "none",
            format!("The connection \"{profile_id}\" is not in use: the new settings are saved and take effect the next time it connects. A copy of the old settings is kept."),
            changes,
        );
    }
    if cut_change {
        let suffix = if primary {
            " and carries this computer's Internet traffic"
        } else {
            ""
        };
        return (
            "red",
            format!("The connection \"{profile_id}\" is in use{suffix}. Wrong settings cut this computer off the network: other computers, shared folders and the Internet stop answering until the settings are set back. You get 30 seconds to keep the new settings; without an answer the old ones come back."),
            changes,
        );
    }
    (
        "yellow",
        format!("The connection \"{profile_id}\" is in use. Wrong DNS servers stop names from working (web pages, devices by name); addresses keep working. You get 30 seconds to keep the new settings."),
        changes,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_mask() {
        assert_eq!(parse_mask("255.255.255.0").unwrap(), 24);
        assert_eq!(parse_mask("24").unwrap(), 24);
        assert_eq!(parse_mask("/16").unwrap(), 16);
        assert!(parse_mask("255.0.255.0").is_err());
        assert!(parse_mask("0.0.0.0").is_err());
        assert!(parse_mask("33").is_err());
    }

    #[test]
    fn test_check_manual_ipv4() {
        let mut form = form_of(&IpSettings::default());
        form.auto = false;
        form.addresses = vec![("192.0.2.0".into(), 24)];
        let probs = check(&form, 4);
        assert!(errors(&probs).iter().any(|p| p.field == "address0"));

        form.addresses = vec![("192.0.2.50".into(), 24)];
        form.gateway = "192.0.2.1".into();
        form.dns_auto = false;
        form.dns = vec!["1.1.1.1".into()];
        let probs = check(&form, 4);
        assert!(errors(&probs).is_empty());
    }

    #[test]
    fn test_classful_mask() {
        assert_eq!(classful_mask("10.0.0.5"), "255.0.0.0");
        assert_eq!(classful_mask("172.16.0.5"), "255.255.0.0");
        assert_eq!(classful_mask("192.168.1.5"), "255.255.255.0");
    }

    #[test]
    fn test_parse_route_line_and_mac_validation() {
        let rt = parse_route_line("10.0.0.0/8 via 192.168.1.1 metric 150", 4).unwrap();
        assert_eq!(rt.dest, "10.0.0.0");
        assert_eq!(rt.prefix, 8);
        assert_eq!(rt.next_hop, "192.168.1.1");
        assert_eq!(rt.metric, 150);
        assert!(parse_route_line("10.0.0.0", 4).is_err());

        assert_eq!(validate_mac("").unwrap(), "");
        assert_eq!(validate_mac("random").unwrap(), "random");
        assert_eq!(
            validate_mac("02:aa:bb:cc:dd:ee").unwrap(),
            "02:AA:BB:CC:DD:EE"
        );
        assert!(validate_mac("not-a-mac").is_err());
    }

    #[test]
    fn test_apply_props_and_link_config_to_raw() {
        let mut raw: RawProfile = HashMap::new();
        apply_props_to_raw(&mut raw, true, false, true, false, true);
        assert_eq!(
            raw.get("connection").and_then(|c| c.get("autoconnect")).and_then(nm::val_bool),
            Some(false)
        );
        assert_eq!(
            raw.get("connection").and_then(|c| c.get("lldp")).and_then(nm::val_i32),
            Some(1)
        );
        assert_eq!(
            raw.get("ipv6").and_then(|s| s.get("method")).and_then(nm::val_str).as_deref(),
            Some("disabled")
        );

        apply_link_config_to_raw(&mut raw, Some(9000), "1000/full", true, "02:11:22:33:44:55");
        let eth = raw.get("802-3-ethernet").unwrap();
        assert_eq!(eth.get("mtu").and_then(nm::val_u32), Some(9000));
        assert_eq!(eth.get("speed").and_then(nm::val_u32), Some(1000));
        assert_eq!(eth.get("duplex").and_then(nm::val_str).as_deref(), Some("full"));
        assert_eq!(eth.get("wake-on-lan").and_then(nm::val_u32), Some(K::WOL_MAGIC));
        assert_eq!(
            eth.get("cloned-mac-address").and_then(nm::val_str).as_deref(),
            Some("02:11:22:33:44:55")
        );
    }
}
