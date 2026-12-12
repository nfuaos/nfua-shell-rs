//! The ready-to-type `ssh <user>@<address>` line shown while SSH access is on.
//!
//! Everything is read at runtime: the signed-in user name, the interface that carries the
//! default route (`/proc/net/route`, then `/proc/net/ipv6_route`) and its address. The parsing
//! and the choice of address are pure functions over text and lists, tested on fixtures.

use std::ffi::CStr;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Interface of the IPv4 default route with the lowest metric (`/proc/net/route` text).
pub fn default_route_iface_v4(route: &str) -> Option<String> {
    const RTF_UP: u32 = 0x1;
    route
        .lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            let (iface, dest, flags, metric, mask) = (f.first()?, f.get(1)?, f.get(3)?, f.get(6)?, f.get(7)?);
            let flags = u32::from_str_radix(flags, 16).ok()?;
            let metric: u32 = metric.parse().ok()?;
            (*dest == "00000000" && *mask == "00000000" && flags & RTF_UP != 0 && *iface != "lo")
                .then(|| (metric, iface.to_string()))
        })
        .min()
        .map(|(_, i)| i)
}

/// Interface of the IPv6 default route with the lowest metric (`/proc/net/ipv6_route` text).
pub fn default_route_iface_v6(route: &str) -> Option<String> {
    const RTF_UP: u32 = 0x1;
    const RTF_REJECT: u32 = 0x200;
    route
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            if f.len() < 10 {
                return None;
            }
            let (dest, plen, metric, flags, iface) = (f[0], f[1], f[5], f[8], f[9]);
            let metric = u32::from_str_radix(metric, 16).ok()?;
            let flags = u32::from_str_radix(flags, 16).ok()?;
            (dest.bytes().all(|b| b == b'0')
                && plen == "00"
                && flags & RTF_UP != 0
                && flags & RTF_REJECT == 0
                && iface != "lo")
                .then(|| (metric, iface.to_string()))
        })
        .min()
        .map(|(_, i)| i)
}

/// The default-route interface of this machine now (IPv4 first), `None` offline.
pub fn default_route_iface_live() -> Option<String> {
    fs::read_to_string("/proc/net/route")
        .ok()
        .and_then(|t| default_route_iface_v4(&t))
        .or_else(|| fs::read_to_string("/proc/net/ipv6_route").ok().and_then(|t| default_route_iface_v6(&t)))
}

fn usable_v4(a: &Ipv4Addr) -> bool {
    !(a.is_loopback() || a.is_unspecified() || a.is_link_local() || a.is_multicast() || a.is_broadcast())
}

fn usable_v6(a: &Ipv6Addr) -> bool {
    // Link-local (fe80::/10) needs a zone id that other machines cannot use as typed.
    !(a.is_loopback() || a.is_unspecified() || a.is_multicast() || (a.segments()[0] & 0xffc0) == 0xfe80)
}

/// Name prefixes of interfaces other machines on the LAN cannot reach this one through:
/// container and VM bridges, their virtual cables, and tunnels.
const VIRTUAL_IFACES: &[&str] = &[
    "docker", "veth", "virbr", "br-", "lxcbr", "lxdbr", "podman", "cni", "flannel", "vnet", "vboxnet", "vmnet",
    "tun", "tap",
];

/// Loopback, or a container / VM / tunnel interface (see [`VIRTUAL_IFACES`]).
pub fn virtual_iface(name: &str) -> bool {
    name == "lo" || VIRTUAL_IFACES.iter().any(|p| name.starts_with(p))
}

/// The address others reach this machine at: an IPv4 address of the default-route interface,
/// else one of any other interface, else a routable IPv6 address the same way. Loopback and
/// virtual interfaces (containers, VMs, tunnels) never count, even when they carry the default
/// route. `addrs` are `(interface, address)` pairs in the system's order.
pub fn pick_address(addrs: &[(String, IpAddr)], route_iface: Option<&str>) -> Option<IpAddr> {
    let on_route = |i: &str| route_iface.is_some_and(|r| r == i) && !virtual_iface(i);
    let v4 = |a: &IpAddr| matches!(a, IpAddr::V4(v) if usable_v4(v));
    let v6 = |a: &IpAddr| matches!(a, IpAddr::V6(v) if usable_v6(v));
    let not_lo = |i: &str| !virtual_iface(i);
    addrs
        .iter()
        .find(|(i, a)| on_route(i) && v4(a))
        .or_else(|| addrs.iter().find(|(i, a)| not_lo(i) && v4(a)))
        .or_else(|| addrs.iter().find(|(i, a)| on_route(i) && v6(a)))
        .or_else(|| addrs.iter().find(|(i, a)| not_lo(i) && v6(a)))
        .map(|(_, a)| *a)
}

/// `ssh user@address` (IPv6 without brackets: ssh reads `user@2001:db8::1` as is).
pub fn connect_line(user: &str, addr: IpAddr) -> Option<String> {
    let ok = !user.is_empty()
        && user.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '$'));
    ok.then(|| format!("ssh {user}@{addr}"))
}

/// The signed-in user's login name (passwd entry of the real uid, else `$USER`).
fn current_user() -> Option<String> {
    // SAFETY: getpwuid returns a pointer into static storage or null; the name is copied at once.
    let from_passwd = unsafe {
        let pw = libc::getpwuid(libc::getuid());
        (!pw.is_null() && !(*pw).pw_name.is_null()).then(|| CStr::from_ptr((*pw).pw_name).to_string_lossy().into_owned())
    };
    from_passwd.filter(|n| !n.is_empty()).or_else(|| std::env::var("USER").ok().filter(|n| !n.is_empty()))
}

/// Every `(interface, address)` of this machine (`getifaddrs`), in the system's order.
fn interface_addresses() -> Vec<(String, IpAddr)> {
    let mut out = Vec::new();
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills `head` with a list we walk read-only and free once below.
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return out;
    }
    let mut cur = head;
    while !cur.is_null() {
        // SAFETY: `cur` is a node of the list getifaddrs returned and is not freed yet.
        let ifa = unsafe { &*cur };
        cur = ifa.ifa_next;
        if ifa.ifa_addr.is_null() || ifa.ifa_name.is_null() {
            continue;
        }
        // SAFETY: a non-null interface name is a NUL-terminated string owned by the list.
        let name = unsafe { CStr::from_ptr(ifa.ifa_name) }.to_string_lossy().into_owned();
        // SAFETY: `sa_family` tells which sockaddr layout `ifa_addr` points to.
        let addr = unsafe {
            match i32::from((*ifa.ifa_addr).sa_family) {
                libc::AF_INET => {
                    let sin = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                    Some(IpAddr::V4(Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr))))
                }
                libc::AF_INET6 => {
                    let sin6 = &*(ifa.ifa_addr as *const libc::sockaddr_in6);
                    Some(IpAddr::V6(Ipv6Addr::from(sin6.sin6_addr.s6_addr)))
                }
                _ => None,
            }
        };
        if let Some(a) = addr {
            out.push((name, a));
        }
    }
    // SAFETY: frees the list getifaddrs allocated; no references into it remain.
    unsafe { libc::freeifaddrs(head) };
    out
}

/// `ssh <user>@<lan address>` for this machine now, `None` without a user or an address.
pub fn connect_command_live() -> Option<String> {
    let user = current_user()?;
    let iface = default_route_iface_live();
    let addr = pick_address(&interface_addresses(), iface.as_deref())?;
    connect_line(&user, addr)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROUTE: &str = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
        wlan0\t00000000\t0101A8C0\t0003\t0\t0\t600\t00000000\t0\t0\t0\n\
        enp5s0\t00000000\t0101A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0\n\
        enp5s0\t0001A8C0\t00000000\t0001\t0\t0\t100\t00FFFFFF\t0\t0\t0\n\
        docker0\t000011AC\t00000000\t0001\t0\t0\t0\t0000FFFF\t0\t0\t0\n";

    #[test]
    fn the_lowest_metric_default_route_wins() {
        assert_eq!(default_route_iface_v4(ROUTE).as_deref(), Some("enp5s0"));
        // A down route (flags without RTF_UP) and a non-default prefix never count.
        let down = "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\n\
            eth0\t00000000\t0101A8C0\t0002\t0\t0\t0\t00000000\n\
            eth1\t0001A8C0\t00000000\t0001\t0\t0\t0\t00FFFFFF\n";
        assert_eq!(default_route_iface_v4(down), None);
        assert_eq!(default_route_iface_v4(""), None);
        assert_eq!(default_route_iface_v4("Iface\n garbage line\n"), None);
    }

    #[test]
    fn ipv6_default_route_skips_reject_and_loopback() {
        let z = "00000000000000000000000000000000";
        let t = format!(
            "{z} 00 {z} 00 fe800000000000000000000000000001 00000400 00000001 00000000 00000003 wlan0\n\
             {z} 00 {z} 00 {z} ffffffff 00000001 00000000 00200200 lo\n\
             {z} 00 {z} 00 fe800000000000000000000000000001 00000064 00000001 00000000 00000003 enp5s0\n"
        );
        assert_eq!(default_route_iface_v6(&t).as_deref(), Some("enp5s0"));
        assert_eq!(default_route_iface_v6(""), None);
    }

    fn a(i: &str, s: &str) -> (String, IpAddr) {
        (i.to_string(), s.parse().unwrap())
    }

    #[test]
    fn the_route_interface_ipv4_address_is_preferred() {
        let addrs = vec![
            a("lo", "127.0.0.1"),
            a("docker0", "172.17.0.1"),
            a("enp5s0", "fe80::1"),
            a("enp5s0", "192.168.1.50"),
            a("enp5s0", "2001:db8::50"),
        ];
        assert_eq!(pick_address(&addrs, Some("enp5s0")), Some("192.168.1.50".parse().unwrap()));
        // Without a default route, the first usable IPv4 address of a real interface.
        assert_eq!(pick_address(&addrs, None), Some("192.168.1.50".parse().unwrap()));
    }

    #[test]
    fn container_vm_and_tunnel_interfaces_are_never_shown() {
        for name in ["lo", "docker0", "veth1a2b3c", "virbr0", "br-5f3c9a", "lxcbr0", "lxdbr0", "podman0", "cni0", "vnet3", "tun0", "tap1", "vboxnet0", "vmnet8"] {
            assert!(virtual_iface(name), "{name}");
        }
        for name in ["eth0", "enp5s0", "wlan0", "wlp2s0", "eno1", "bond0", "br0"] {
            assert!(!virtual_iface(name), "{name}");
        }
        let addrs = vec![
            a("docker0", "172.17.0.1"),
            a("veth9", "169.254.1.1"),
            a("virbr0", "192.168.122.1"),
            a("br-1234", "172.18.0.1"),
            a("tun0", "10.8.0.6"),
            a("wlan0", "192.168.1.77"),
        ];
        // Even a VPN tunnel holding the default route is skipped for the LAN address.
        assert_eq!(pick_address(&addrs, Some("tun0")), Some("192.168.1.77".parse().unwrap()));
        assert_eq!(pick_address(&addrs, None), Some("192.168.1.77".parse().unwrap()));
        // Only virtual interfaces: no line at all.
        assert_eq!(pick_address(&addrs[..5], None), None);
        assert_eq!(pick_address(&[a("virbr0", "fd00::1")], None), None);
    }

    #[test]
    fn ipv6_only_uses_a_routable_address_never_link_local() {
        let addrs = vec![a("lo", "::1"), a("eth0", "fe80::abcd"), a("eth0", "2001:db8::7")];
        assert_eq!(pick_address(&addrs, Some("eth0")), Some("2001:db8::7".parse().unwrap()));
        assert_eq!(pick_address(&[a("lo", "127.0.0.1"), a("eth0", "fe80::1"), a("eth0", "169.254.3.4")], Some("eth0")), None);
    }

    #[test]
    fn the_connect_line_is_plain_and_refuses_odd_names() {
        assert_eq!(connect_line("alex", "192.168.1.50".parse().unwrap()).as_deref(), Some("ssh alex@192.168.1.50"));
        assert_eq!(connect_line("svc-user.1", "2001:db8::7".parse().unwrap()).as_deref(), Some("ssh svc-user.1@2001:db8::7"));
        assert_eq!(connect_line("", "10.0.0.2".parse().unwrap()), None);
        assert_eq!(connect_line("a b", "10.0.0.2".parse().unwrap()), None);
        assert_eq!(connect_line("x;rm", "10.0.0.2".parse().unwrap()), None);
    }

    #[test]
    fn the_live_line_has_the_expected_shape() {
        // No fixed user or address: only the shape is checked on whatever machine runs this.
        if let Some(line) = connect_command_live() {
            let rest = line.strip_prefix("ssh ").expect("starts with ssh");
            let (user, host) = rest.split_once('@').expect("user@host");
            assert!(!user.is_empty());
            assert!(host.parse::<IpAddr>().is_ok(), "{host}");
        }
    }
}
