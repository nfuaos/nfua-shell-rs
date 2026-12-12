//! Socket tables of this machine: the parsing and netlink code is shared
//! (`nfua_common_rs::net::sockdiag`); this module only reads the `/proc/net` files.

use std::path::Path;

pub use nfua_common_rs::net::sockdiag::*;

use crate::procfs;

pub fn tables(root: &Path, include_udp: bool) -> Vec<SocketRow> {
    let mut rows = Vec::new();
    let names: &[(&str, &'static str, bool)] = if include_udp {
        &[
            ("tcp", "TCP", false),
            ("tcp6", "TCP", true),
            ("udp", "UDP", false),
            ("udp6", "UDP", true),
        ]
    } else {
        &[("tcp", "TCP", false), ("tcp6", "TCP", true)]
    };
    for &(file, proto, v6) in names {
        if let Some(b) = procfs::read_all(&root.join("net").join(file)) {
            rows.extend(parse_table(&b, proto, v6));
        }
    }
    rows
}
