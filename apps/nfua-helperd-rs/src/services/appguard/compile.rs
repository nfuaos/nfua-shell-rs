//! Firewall program rules → kernel maps.
//!
//! Precedence inside one app: host+port beats host, host beats port, port beats protocol, and
//! any of those beats the app-level verdict, which beats the global mode. On a tie deny wins.
//! The kernel walks the rules in order and the first match decides, so the order is the
//! precedence.

use super::abi::{self, FwApp, FwRule};
use super::{AppRuleIn, Compiled, Hook, Matcher, Resolved, Settings};
use crate::hash::sha256_hex;
use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;

/// Global switches that are not rules.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Runtime {
    /// A live view is open.
    pub monitor: bool,
    /// The notifier is running.
    pub alerts: bool,
}

/// A stable, non-zero app id for a program key.
pub fn app_id(key: &str, taken: &BTreeSet<u32>) -> u32 {
    let h = sha256_hex(key.as_bytes());
    let mut id = u32::from_str_radix(&h[..8], 16).unwrap_or(1).max(1);
    while taken.contains(&id) {
        id = id.wrapping_add(1).max(1);
    }
    id
}

/// Port ranges of a `remote_ports` text (`80,443,1000:2000`); empty = any port.
pub fn port_ranges(spec: &str) -> Result<Vec<(u16, u16)>, String> {
    if spec.trim().is_empty() {
        return Ok(vec![(0, 0)]);
    }
    let one = |t: &str| t.trim().parse::<u16>().ok().filter(|p| *p > 0).ok_or_else(|| format!("bad port {t:?}"));
    spec.split(',')
        .map(|part| match part.split_once(':') {
            Some((a, b)) => {
                let (a, b) = (one(a)?, one(b)?);
                if a > b {
                    Err(format!("bad port range {part:?}"))
                } else {
                    Ok((a, b))
                }
            }
            None => one(part).map(|p| (p, p)),
        })
        .collect()
}

/// `(family, prefix, addr bytes)` of an address text; `None` = any address.
pub fn parse_net(text: &str) -> Result<Option<(u8, u8, [u8; 16])>, String> {
    let t = text.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("any") {
        return Ok(None);
    }
    let (ip, len) = t.split_once('/').map(|(a, b)| (a, Some(b))).unwrap_or((t, None));
    let ip: IpAddr = ip.parse().map_err(|_| format!("not an address: {t:?}"))?;
    let mut addr = [0u8; 16];
    let (family, max) = match ip {
        IpAddr::V4(v) => {
            addr[..4].copy_from_slice(&v.octets());
            (abi::FWF_V4 as u8, 32u8)
        }
        IpAddr::V6(v) => match v.to_ipv4_mapped() {
            Some(v4) => {
                addr[..4].copy_from_slice(&v4.octets());
                (abi::FWF_V4 as u8, 32u8)
            }
            None => {
                addr.copy_from_slice(&v.octets());
                (abi::FWF_V6 as u8, 128u8)
            }
        },
    };
    let prefix = match len {
        None => max,
        Some(l) => {
            let p: u8 = l.parse().map_err(|_| format!("bad prefix in {t:?}"))?;
            if ip.is_ipv6() && max == 32 {
                // A mapped ::ffff:a.b.c.d/120 is a /24 of IPv4.
                if !(96..=128).contains(&p) {
                    return Err(format!("bad prefix in {t:?}"));
                }
                p - 96
            } else if p > max {
                return Err(format!("bad prefix in {t:?}"));
            } else {
                p
            }
        }
    };
    Ok(Some((family, prefix, addr)))
}

fn proto_of(p: &str) -> u8 {
    match p {
        "tcp" => abi::FWP_TCP as u8,
        "udp" => abi::FWP_UDP as u8,
        _ => abi::FWP_ANY as u8,
    }
}

/// Specificity for ordering: (host+port..any, prefix, narrow ports, deny first).
fn rank(r: &FwRule) -> (u8, u8, u32, u8) {
    let host = r.prefix > 0;
    let port = r.port_hi > 0;
    let level = match (host, port) {
        (true, true) => 3,
        (true, false) => 2,
        (false, true) => 1,
        (false, false) => 0,
    };
    let width = if port { u32::from(r.port_hi - r.port_lo) } else { u32::MAX };
    let deny_first = if r.action == abi::FWR_DENY as u8 { 0 } else { 1 };
    (3 - level, 128 - r.prefix.min(128), width, deny_first)
}

/// Expand one host/port rule into kernel rules.
pub fn net_rules(r: &AppRuleIn) -> Result<Vec<FwRule>, String> {
    let action = if r.denies() { abi::FWR_DENY } else { abi::FWR_ALLOW } as u8;
    let proto = proto_of(&r.protocol);
    let ports = port_ranges(&r.remote_ports)?;
    let nets: Vec<Option<(u8, u8, [u8; 16])>> = if r.remote_addresses.iter().all(|a| a.trim().is_empty()) {
        vec![None]
    } else {
        r.remote_addresses.iter().map(|a| parse_net(a)).collect::<Result<_, _>>()?
    };
    let mut out = Vec::new();
    for net in &nets {
        for (lo, hi) in &ports {
            let (family, prefix, addr) = net.unwrap_or((abi::FWF_ANY as u8, 0, [0; 16]));
            out.push(FwRule { family, proto, action, prefix, port_lo: *lo, port_hi: *hi, addr });
        }
    }
    Ok(out)
}

struct AppAcc {
    key: String,
    matcher: Matcher,
    allow_all: bool,
    block_all: bool,
    loopback: bool,
    alert: bool,
    rules: Vec<FwRule>,
    ids: Vec<String>,
}

/// Compile the program rules. `resolve` turns a rule's program into kernel keys.
pub fn compile(
    rules: &[AppRuleIn],
    settings: &Settings,
    rt: Runtime,
    resolve: &dyn Fn(&AppRuleIn) -> Resolved,
) -> Result<Compiled, String> {
    let mut c = Compiled::default();
    if !settings.enabled {
        return Ok(c);
    }
    // Group by program key + matcher: one app per program.
    let mut apps: BTreeMap<(String, Matcher), AppAcc> = BTreeMap::new();
    for r in rules {
        let acc = apps.entry((r.program.clone(), r.matcher)).or_insert_with(|| AppAcc {
            key: r.program.clone(),
            matcher: r.matcher,
            allow_all: false,
            block_all: false,
            loopback: false,
            alert: false,
            rules: Vec::new(),
            ids: Vec::new(),
        });
        acc.ids.push(r.id.clone());
        acc.loopback |= r.loopback;
        acc.alert |= r.alert;
        if r.app_level() {
            if r.denies() {
                acc.block_all = true;
            } else {
                acc.allow_all = true;
            }
        } else {
            acc.rules.extend(net_rules(r).map_err(|e| format!("rule {:?}: {e}", r.name))?);
        }
    }

    let mut taken = BTreeSet::new();
    let mut any_block = false;
    let mut any_net = false;
    let mut any_udp = false;
    let mut any_flags = false;
    let mut any_inherit = false;
    for acc in apps.values_mut() {
        let probe = AppRuleIn { program: acc.key.clone(), matcher: acc.matcher, ..AppRuleIn::default() };
        let resolved = resolve(&probe);
        if resolved == Resolved::Missing {
            c.waiting.extend(acc.ids.iter().cloned());
            continue;
        }
        if acc.rules.len() > abi::FW_MAX_RULES {
            return Err(format!(
                "{} has {} host/port rules; at most {} fit one app",
                acc.key,
                acc.rules.len(),
                abi::FW_MAX_RULES
            ));
        }
        acc.rules.sort_by_key(rank);
        // On a tie deny wins: an app both allowed and blocked as a whole is blocked.
        let block_all = acc.block_all;
        let allow_all = acc.allow_all && !block_all;
        let mut flags = 0u32;
        if block_all {
            flags |= abi::FWA_BLOCK_ALL;
        }
        if allow_all {
            flags |= abi::FWA_ALLOW_ALL;
        }
        if !acc.rules.is_empty() {
            flags |= abi::FWA_NET_RULES;
            if acc.rules.iter().any(|r| r.proto == abi::FWP_ANY as u8 || r.proto == abi::FWP_UDP as u8) {
                flags |= abi::FWA_UDP_RULES;
            }
        }
        if acc.loopback {
            flags |= abi::FWA_LOOPBACK;
        }
        if acc.alert {
            flags |= abi::FWA_ALERT;
        }
        if acc.matcher == Matcher::ExeChildren {
            flags |= abi::FWA_INHERIT;
        }
        // Kernel-made MPTCP subflows cannot be hooked: such apps fall back to plain TCP.
        if flags & (abi::FWA_NET_RULES | abi::FWA_BLOCK_ALL) != 0 {
            flags |= abi::FWA_NO_MPTCP;
        }
        let id = app_id(&format!("{}|{}", acc.matcher.as_str(), acc.key), &taken);
        taken.insert(id);
        let app = FwApp { app_id: id, flags };
        match resolved {
            Resolved::Exe(keys) => {
                for k in keys {
                    c.apps.insert(k, app);
                }
            }
            Resolved::Cgroups(ids) => {
                for g in ids {
                    c.cgroups.insert(g, app);
                }
            }
            Resolved::Uid(u) => {
                c.uids.insert(u, app);
            }
            Resolved::Missing => unreachable!(),
        }
        if !acc.rules.is_empty() {
            c.rules.insert(id, acc.rules.clone());
        }
        c.names.insert(id, acc.key.clone());
        c.enforced.extend(acc.ids.iter().cloned());
        any_flags = true;
        // "Including this PC" too: sockets opened before the rule still need connect/sendto.
        any_block |= block_all;
        any_inherit |= acc.matcher == Matcher::ExeChildren;
        any_net |= !acc.rules.is_empty();
        any_udp |= flags & abi::FWA_UDP_RULES != 0;
    }
    if c.apps.len() > abi::FW_MAX_APPS {
        return Err(format!(
            "{} program files have rules; App Guard holds at most {}",
            c.apps.len(),
            abi::FW_MAX_APPS
        ));
    }
    if c.cgroups.len() > abi::FW_MAX_CGROUPS {
        return Err(format!("too many service rules (at most {})", abi::FW_MAX_CGROUPS));
    }
    if c.uids.len() > abi::FW_MAX_UIDS {
        return Err(format!("too many user rules (at most {})", abi::FW_MAX_UIDS));
    }

    let deny = settings.deny_by_default();
    c.mode = if deny { abi::FWM_DENY } else { abi::FWM_ALLOW };
    if settings.hardened {
        c.flags |= abi::FWC_HARDENED;
    }
    // An open live view sets FWC_MONITOR and FWC_ATTRIB at run time (fw_live), never in a ruleset.
    if settings.attrib {
        c.flags |= abi::FWC_ATTRIB;
    }
    if rt.alerts && settings.alerts {
        c.flags |= abi::FWC_ALERTS;
    }
    if !c.cgroups.is_empty() {
        c.flags |= abi::FWC_HAS_CG;
    }
    if !c.uids.is_empty() {
        c.flags |= abi::FWC_HAS_UID;
    }

    // Only the hooks the ruleset needs. Nothing at all while there is nothing to enforce or show.
    let active = any_flags || deny;
    if !active && !rt.monitor && !settings.attrib {
        return Ok(c);
    }
    // Stamps carry hardened identity and the launcher of "exe+children" across exec and fork,
    // so either one needs all three exec hooks.
    if settings.hardened || any_inherit {
        c.hooks.extend([Hook::ExecCheck, Hook::Exec, Hook::Fork]);
    }
    c.hooks.insert(Hook::SockCreate);
    if deny || any_net || any_block {
        c.hooks.extend([Hook::Connect4, Hook::Connect6]);
    }
    if deny || any_udp || any_block {
        c.hooks.extend([Hook::Sendmsg4, Hook::Sendmsg6]);
    }
    Ok(c)
}
