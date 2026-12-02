//! Read-only kernel/sysfs/udev/netlink facts complementing NetworkManager (`linkinfo.py` parity).

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::env;
use std::ffi::CStr;
use std::fs;
use std::mem;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct LinkStats {
    pub rx_bytes: Option<u64>,
    pub tx_bytes: Option<u64>,
    pub rx_packets: Option<u64>,
    pub tx_packets: Option<u64>,
    pub rx_errors: Option<u64>,
    pub tx_errors: Option<u64>,
}

#[derive(Debug, Clone, Default)]
pub struct LinkProps {
    pub speed: Option<u32>,
    pub duplex: Option<String>,
    pub carrier: Option<bool>,
}

pub fn sysfs_root() -> String {
    env::var("NFUA_NETWORK_SYSFS").unwrap_or_default()
}

fn read_trimmed(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

fn net_path(iface: &str, parts: &[&str]) -> Option<PathBuf> {
    if iface.is_empty() || iface.contains('/') || iface.starts_with('.') {
        return None;
    }
    let root = sysfs_root();
    let mut p = if root.is_empty() {
        PathBuf::from("/sys")
    } else {
        PathBuf::from(root)
    };
    p.push("class");
    p.push("net");
    p.push(iface);
    for part in parts {
        p.push(part);
    }
    Some(p)
}

pub fn stats(iface: &str) -> LinkStats {
    let read_u64 = |name: &str| -> Option<u64> {
        let p = net_path(iface, &["statistics", name])?;
        read_trimmed(&p)?.parse::<u64>().ok()
    };
    LinkStats {
        rx_bytes: read_u64("rx_bytes"),
        tx_bytes: read_u64("tx_bytes"),
        rx_packets: read_u64("rx_packets"),
        tx_packets: read_u64("tx_packets"),
        rx_errors: read_u64("rx_errors"),
        tx_errors: read_u64("tx_errors"),
    }
}

pub fn link(iface: &str) -> LinkProps {
    let read_i64 = |name: &str| -> Option<i64> {
        let p = net_path(iface, &[name])?;
        read_trimmed(&p)?.parse::<i64>().ok()
    };
    let speed = read_i64("speed").and_then(|v| if v > 0 { Some(v as u32) } else { None });
    let duplex = net_path(iface, &["duplex"])
        .and_then(|p| read_trimmed(&p))
        .filter(|s| s == "full" || s == "half");
    let carrier = read_i64("carrier").map(|v| v != 0);
    LinkProps {
        speed,
        duplex,
        carrier,
    }
}

pub fn description(iface: &str) -> String {
    let Some(idx_path) = net_path(iface, &["ifindex"]) else {
        return String::new();
    };
    let Some(idx) = read_trimmed(&idx_path) else {
        return String::new();
    };
    if idx.is_empty() || !idx.chars().all(|c| c.is_ascii_digit()) {
        return String::new();
    }
    let root = sysfs_root();
    let db = if root.is_empty() {
        PathBuf::from("/run/udev/data")
    } else {
        PathBuf::from(root).join("udev")
    };
    let Ok(text) = fs::read_to_string(db.join(format!("n{idx}"))) else {
        return String::new();
    };
    let mut vals: HashMap<&str, &str> = HashMap::new();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("E:") {
            if let Some((k, v)) = rest.split_once('=') {
                vals.insert(k, v);
            }
        }
    }
    let vendor = vals.get("ID_VENDOR_FROM_DATABASE").copied().unwrap_or("");
    let model_owned: String = if let Some(m) = vals.get("ID_MODEL_FROM_DATABASE") {
        (*m).to_string()
    } else {
        vals.get("ID_MODEL")
            .copied()
            .unwrap_or("")
            .replace('_', " ")
    };
    if !model_owned.is_empty() && !vendor.is_empty() {
        let first_vendor = vendor.split_whitespace().next().unwrap_or("");
        if !first_vendor.is_empty()
            && !model_owned
                .to_ascii_lowercase()
                .starts_with(&first_vendor.to_ascii_lowercase())
        {
            return format!("{} {}", first_vendor.trim_end_matches(','), model_owned);
        }
    }
    if !model_owned.is_empty() {
        model_owned
    } else {
        vendor.to_string()
    }
}

fn uptime_secs() -> f64 {
    let root = sysfs_root();
    let path = if root.is_empty() {
        PathBuf::from("/proc/uptime")
    } else {
        PathBuf::from(root).join("uptime")
    };
    read_trimmed(&path)
        .and_then(|s| s.split_whitespace().next().and_then(|x| x.parse::<f64>().ok()))
        .unwrap_or(0.0)
}

fn if_nameindex_map() -> HashMap<u32, String> {
    let mut map = HashMap::new();
    unsafe {
        let list = libc::if_nameindex();
        if list.is_null() {
            return map;
        }
        let mut cur = list;
        while (*cur).if_index != 0 && !(*cur).if_name.is_null() {
            if let Ok(name) = CStr::from_ptr((*cur).if_name).to_str() {
                map.insert((*cur).if_index, name.to_string());
            }
            cur = cur.add(1);
        }
        libc::if_freenameindex(list);
    }
    map
}

/// Dump kernel interface address creation timestamps via read-only `NETLINK_ROUTE` `RTM_GETADDR`.
fn dump_addresses_netlink() -> Vec<(u32, u8, u32)> {
    const RTM_GETADDR: u16 = 22;
    const RTM_NEWADDR: u16 = 20;
    const NLMSG_DONE: u16 = 3;
    const NLMSG_ERROR: u16 = 2;
    const NLM_F_REQUEST: u16 = 0x1;
    const NLM_F_DUMP: u16 = 0x300;
    const IFA_CACHEINFO: u16 = 6;

    let mut out = Vec::new();
    unsafe {
        let fd = libc::socket(libc::AF_NETLINK, libc::SOCK_RAW | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return out;
        }
        let tv = libc::timeval {
            tv_sec: 1,
            tv_usec: 0,
        };
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            &tv as *const _ as *const libc::c_void,
            mem::size_of::<libc::timeval>() as libc::socklen_t,
        );
        let mut sa: libc::sockaddr_nl = mem::zeroed();
        sa.nl_family = libc::AF_NETLINK as u16;
        if libc::bind(
            fd,
            &sa as *const _ as *const libc::sockaddr,
            mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
        ) < 0
        {
            libc::close(fd);
            return out;
        }

        // nlmsghdr (16) + ifaddrmsg (8) = 24 bytes
        let mut req = [0u8; 24];
        req[0..4].copy_from_slice(&24u32.to_ne_bytes());
        req[4..6].copy_from_slice(&RTM_GETADDR.to_ne_bytes());
        req[6..8].copy_from_slice(&(NLM_F_REQUEST | NLM_F_DUMP).to_ne_bytes());
        req[8..12].copy_from_slice(&1u32.to_ne_bytes());
        if libc::send(fd, req.as_ptr() as *const libc::c_void, req.len(), 0) < 0 {
            libc::close(fd);
            return out;
        }

        let mut buf = vec![0u8; 65536];
        let mut done = false;
        while !done {
            let n = libc::recv(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len(), 0);
            if n <= 0 {
                break;
            }
            let n = n as usize;
            let mut off = 0usize;
            while off + 16 <= n {
                let len = u32::from_ne_bytes(buf[off..off + 4].try_into().unwrap()) as usize;
                let typ = u16::from_ne_bytes(buf[off + 4..off + 6].try_into().unwrap());
                if len < 16 || off + len > n {
                    done = true;
                    break;
                }
                if typ == NLMSG_DONE || typ == NLMSG_ERROR {
                    done = true;
                    break;
                }
                if typ == RTM_NEWADDR && len >= 24 {
                    let scope = buf[off + 16 + 3];
                    let idx = u32::from_ne_bytes(buf[off + 20..off + 24].try_into().unwrap());
                    let mut a = off + 24;
                    let mut cstamp = None;
                    while a + 4 <= off + len {
                        let rlen = u16::from_ne_bytes(buf[a..a + 2].try_into().unwrap()) as usize;
                        let rtype = u16::from_ne_bytes(buf[a + 2..a + 4].try_into().unwrap());
                        if rlen < 4 || a + rlen > off + len {
                            break;
                        }
                        if rtype == IFA_CACHEINFO && rlen >= 20 {
                            let cs =
                                u32::from_ne_bytes(buf[a + 12..a + 16].try_into().unwrap());
                            cstamp = Some(cs);
                        }
                        a += (rlen + 3) & !3;
                    }
                    if let Some(cs) = cstamp {
                        out.push((idx, scope, cs));
                    }
                }
                off += (len + 3) & !3;
            }
        }
        libc::close(fd);
    }
    out
}

pub fn address_ages() -> HashMap<String, f64> {
    let root = sysfs_root();
    if !root.is_empty() {
        let p = PathBuf::from(root).join("address-ages.json");
        if let Ok(text) = fs::read_to_string(p) {
            if let Ok(map) = serde_json::from_str::<HashMap<String, f64>>(&text) {
                return map;
            }
        }
        return HashMap::new();
    }
    let rows = dump_addresses_netlink();
    let up = uptime_secs();
    let names = if_nameindex_map();
    let mut out: HashMap<String, f64> = HashMap::new();
    for (idx, scope, cstamp) in rows {
        if scope != 0 {
            continue;
        }
        if let Some(name) = names.get(&idx) {
            let age = (up - (cstamp as f64) / 100.0).max(0.0);
            let entry = out.entry(name.clone()).or_insert(0.0);
            if age > *entry {
                *entry = age;
            }
        }
    }
    out
}

pub fn duration_text(seconds: Option<f64>) -> String {
    let Some(secs) = seconds else {
        return String::new();
    };
    let s = (secs.max(0.0)) as u64;
    let d = s / 86400;
    let rem = s % 86400;
    let h = rem / 3600;
    let m = (rem % 3600) / 60;
    let sec = rem % 60;
    let hms = format!("{h:02}:{m:02}:{sec:02}");
    if d > 0 {
        format!("{d} day{} {hms}", if d == 1 { "" } else { "s" })
    } else {
        hms
    }
}

pub fn hotspot_clients(iface: &str) -> Vec<(String, String, String)> {
    if iface.is_empty() || iface.contains('/') {
        return Vec::new();
    }
    let root = sysfs_root();
    let base = if root.is_empty() {
        PathBuf::from("/var/lib/NetworkManager")
    } else {
        PathBuf::from(root).join("leases")
    };
    let path = base.join(format!("dnsmasq-{iface}.leases"));
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let now_ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut out = Vec::new();
    for line in text.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 4 {
            if let Ok(exp) = parts[0].parse::<u64>() {
                if exp > 0 && exp < now_ts {
                    continue;
                }
            }
            let name = if parts[3] == "*" {
                String::new()
            } else {
                parts[3].to_string()
            };
            out.push((parts[1].to_string(), parts[2].to_string(), name));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_duration_text() {
        assert_eq!(duration_text(None), "");
        assert_eq!(duration_text(Some(3725.0)), "01:02:05");
        assert_eq!(duration_text(Some(90061.0)), "1 day 01:01:01");
        assert_eq!(duration_text(Some(172800.0)), "2 days 00:00:00");
    }
}
