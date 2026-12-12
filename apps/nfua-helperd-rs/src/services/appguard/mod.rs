//! App Guard: per-app outbound rules enforced in the kernel by BPF socket hooks.
//!
//! The firewall service routes every outbound rule that names a program here instead of into
//! nftables. A ruleset is compiled (`compile`) into maps, staged into the inactive half of the
//! double-buffered maps (`Guard::stage`), and switched on with one word (`Guard::commit`) only
//! after nftables accepted its part of the same change. The kernel side keeps running after the
//! helper exits: every map and link is pinned under `/sys/fs/bpf/nfua-fw/`.
//!
//! `eval` is a pure copy of the kernel decision, so the rules can be tested without a kernel;
//! `FakeGuard` stands in for the kernel in every test (a test root never reaches `KernelGuard`).
//!
//! # What is enforced, and what is not
//!
//! Enforced: `socket()`, `connect()` and every send that names an address (`sendto`,
//! `sendmsg`, `sendmmsg`, TCP Fast Open, io_uring all take these paths), for IPv4, IPv6 and
//! IPv4-mapped IPv6. An app with a block or host rule, and any app without an allow in deny
//! mode, gets no raw, ping, SCTP or other socket the address hooks would not see; MPTCP falls
//! back to TCP. When an app is blocked or its host rules change, its connections that the new
//! rules refuse are closed (unless "keep existing connections" was chosen).
//!
//! By design, a socket that is already connected sends without running any hook, so a rule
//! reaches it through the close above, not per packet. Not covered at all: local IPC (UNIX
//! sockets, D-Bus), packet sockets (they need `CAP_NET_RAW`) and netlink. Loopback is exempt
//! unless a rule says "including this PC", so a local proxy or the 127.0.0.53 resolver can
//! still relay for a blocked app. NAT64 addresses (`64:ff9b::/96`) are IPv6 to the rules.
//!
//! A rule on an executable is about that file (by inode). In allow mode a copy of the file,
//! an in-memory executable, or another program it hands the work to (`curl`) is not that
//! file; deny by default, or a rule on the user or the service, is the boundary where that
//! matters. A program started through the dynamic loader directly is seen as the loader.

pub mod abi;
pub mod compile;
pub mod destroy;
pub mod dns;
pub mod eval;
pub mod fake;
pub mod history;
pub mod ident;
pub mod kernel;
pub mod monitor;
pub mod safety;

#[cfg(test)]
mod tests;

use abi::FwIdent;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// The `appguard` section of `/etc/nfua-firewall/config.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// App rules are enforced (nothing is loaded into the kernel until a rule needs it).
    pub enabled: bool,
    /// `allow` (default) or `deny`: what happens to apps no rule mentions.
    pub mode: String,
    /// Identity stamped at exec and copied on fork (immune to `PR_SET_MM` exe swaps).
    pub hardened: bool,
    /// Record the owner of every internet socket even while no live view is open.
    pub attrib: bool,
    /// `lockdown` (default) or `alert`: what boot does when the programs cannot be loaded.
    pub fail: String,
    /// Per-flow UDP byte counters (conntrack accounting, a small per-packet cost).
    pub udp_bytes: bool,
    /// Reverse lookups of remote addresses in the live view.
    pub reverse_dns: bool,
    /// Notify on blocked attempts.
    pub alerts: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: true,
            mode: "allow".into(),
            hardened: true,
            attrib: false,
            fail: "lockdown".into(),
            udp_bytes: false,
            reverse_dns: false,
            alerts: false,
        }
    }
}

impl Settings {
    pub fn normalized(mut self) -> Self {
        if self.mode != "deny" {
            self.mode = "allow".into();
        }
        if self.fail != "alert" {
            self.fail = "lockdown".into();
        }
        self
    }

    pub fn deny_by_default(&self) -> bool {
        self.mode == "deny"
    }
}

/// How a rule finds its processes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum Matcher {
    /// The executable file (the default).
    #[default]
    Exe,
    /// The executable and everything it launches.
    #[serde(rename = "exe+children")]
    ExeChildren,
    /// A system unit, through its cgroup.
    Service,
    /// A system user.
    Uid,
}

impl Matcher {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "" | "exe" => Matcher::Exe,
            "exe+children" => Matcher::ExeChildren,
            "service" => Matcher::Service,
            "uid" => Matcher::Uid,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Matcher::Exe => "exe",
            Matcher::ExeChildren => "exe+children",
            Matcher::Service => "service",
            Matcher::Uid => "uid",
        }
    }
}

/// One outbound program rule, as the firewall record keeps it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppRuleIn {
    pub id: String,
    pub name: String,
    /// A full path (`exe`, `exe+children`), a unit name (`service`) or a uid (`uid`).
    pub program: String,
    pub matcher: Matcher,
    /// `allow`, `deny` or `reject`.
    pub action: String,
    /// `any`, `tcp` or `udp`.
    pub protocol: String,
    pub remote_addresses: Vec<String>,
    pub remote_ports: String,
    pub loopback: bool,
    pub alert: bool,
}

impl AppRuleIn {
    /// A rule without host, port or protocol: it decides for the whole app.
    pub fn app_level(&self) -> bool {
        self.remote_addresses.iter().all(|a| a.is_empty())
            && self.remote_ports.is_empty()
            && matches!(self.protocol.as_str(), "" | "any")
    }

    pub fn denies(&self) -> bool {
        matches!(self.action.as_str(), "deny" | "reject")
    }
}

/// What a program key resolves to on this system right now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Resolved {
    Exe(Vec<FwIdent>),
    Cgroups(Vec<u64>),
    Uid(u32),
    /// Not on disk / no such unit or user: the rule waits.
    Missing,
}

/// One kernel attach point; the name is also the pin name below `links/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Hook {
    ExecCheck,
    Exec,
    Fork,
    SockCreate,
    Connect4,
    Connect6,
    Sendmsg4,
    Sendmsg6,
}

impl Hook {
    pub const ALL: [Hook; 8] = [
        Hook::ExecCheck,
        Hook::Exec,
        Hook::Fork,
        Hook::SockCreate,
        Hook::Connect4,
        Hook::Connect6,
        Hook::Sendmsg4,
        Hook::Sendmsg6,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Hook::ExecCheck => "exec_check",
            Hook::Exec => "exec",
            Hook::Fork => "fork",
            Hook::SockCreate => "sock_create",
            Hook::Connect4 => "connect4",
            Hook::Connect6 => "connect6",
            Hook::Sendmsg4 => "sendmsg4",
            Hook::Sendmsg6 => "sendmsg6",
        }
    }

    /// The program in `nfua_fw.bpf.c`.
    pub fn prog(self) -> &'static str {
        match self {
            Hook::ExecCheck => "fw_exec_check",
            Hook::Exec => "fw_exec",
            Hook::Fork => "fw_fork",
            Hook::SockCreate => "fw_sock_create",
            Hook::Connect4 => "fw_connect4",
            Hook::Connect6 => "fw_connect6",
            Hook::Sendmsg4 => "fw_sendmsg4",
            Hook::Sendmsg6 => "fw_sendmsg6",
        }
    }

    pub fn attach_type(self) -> nfua_bpf::AttachType {
        use nfua_bpf::AttachType as A;
        match self {
            Hook::ExecCheck | Hook::Exec => A::LsmMac,
            Hook::Fork => A::TraceRawTp,
            Hook::SockCreate => A::CgroupInetSockCreate,
            Hook::Connect4 => A::CgroupInet4Connect,
            Hook::Connect6 => A::CgroupInet6Connect,
            Hook::Sendmsg4 => A::CgroupUdp4Sendmsg,
            Hook::Sendmsg6 => A::CgroupUdp6Sendmsg,
        }
    }
}

/// A ruleset ready for the kernel.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Compiled {
    pub mode: u32,
    pub flags: u32,
    pub apps: BTreeMap<FwIdent, abi::FwApp>,
    pub rules: BTreeMap<u32, Vec<abi::FwRule>>,
    pub cgroups: BTreeMap<u64, abi::FwApp>,
    pub uids: BTreeMap<u32, abi::FwApp>,
    pub hooks: BTreeSet<Hook>,
    /// app id → program key, to name apps in events and hit counters.
    pub names: BTreeMap<u32, String>,
    /// Rule ids that are enforced in this ruleset, and the ones waiting for their program.
    pub enforced: BTreeSet<String>,
    pub waiting: BTreeSet<String>,
}

impl Compiled {
    /// Nothing for the kernel to do: all programs can stay unloaded.
    pub fn is_empty(&self) -> bool {
        self.hooks.is_empty()
    }
}

/// Kernel-side state as the window shows it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KernelStatus {
    /// The programs are in the kernel (pinned).
    pub loaded: bool,
    pub hooks: Vec<String>,
    pub generation: u64,
    pub mode: u32,
    pub flags: u32,
    /// Why the programs cannot be used here, if so.
    pub error: String,
    pub lockdown: String,
    /// `fw_stats` summed over CPUs.
    pub stats: BTreeMap<String, u64>,
}

/// One socket owner record as `fw_sk` holds it.
pub type SkOwner = abi::FwSk;

/// The kernel (or a stand-in): everything App Guard does outside its own files.
pub trait Guard: Send + Sync {
    /// Programs loaded, hooks attached, active generation.
    fn status(&self) -> KernelStatus;
    /// The identity the hooks will see for this file.
    fn ident_of(&self, path: &Path) -> std::io::Result<FwIdent>;
    /// Fill the inactive maps and attach hooks the new ruleset adds. Nothing switches yet.
    fn stage(&self, c: &Compiled, generation: u64) -> Result<(), String>;
    /// Switch to the staged ruleset in one word, then detach hooks it no longer needs.
    fn commit(&self, c: &Compiled, generation: u64) -> Result<(), String>;
    /// Undo a `stage` that will not be committed (detach the hooks it added).
    fn abandon(&self, c: &Compiled);
    /// Remove every program, map and pin.
    fn unload(&self) -> Result<(), String>;
    /// Live view open/closed: wake the ring buffer and record socket owners.
    fn set_monitor(&self, on: bool) -> Result<(), String>;
    /// Blocked attempts per app id: (count, last time in ns since boot).
    fn hits(&self) -> BTreeMap<u32, (u64, u64)>;
    /// The `fw_sk` map id (for `INET_DIAG_REQ_SK_BPF_STORAGES`) and an fd to keep it alive.
    fn sk_map(&self) -> Option<(u32, std::os::fd::OwnedFd)>;
    /// Take the denial events waiting in the ring buffer.
    fn drain_events(&self) -> Vec<abi::FwEvent>;
    /// The executable identity of every process (process id → key), read by the kernel without
    /// opening any file. `None` when the programs are not loaded.
    fn exe_idents(&self) -> Option<std::collections::HashMap<u32, FwIdent>> {
        None
    }
}

/// Lockdown mode from `/sys/kernel/security/lockdown` (`[none] integrity confidentiality`).
pub fn lockdown_mode(text: &str) -> String {
    text.split_whitespace()
        .find_map(|w| w.strip_prefix('[').and_then(|w| w.strip_suffix(']')))
        .unwrap_or("none")
        .to_string()
}
