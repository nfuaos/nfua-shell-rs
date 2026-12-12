//! Socket messages. One `SOCK_SEQPACKET` datagram = one message: a `u32` tag followed by
//! little-endian fields. File descriptors travel alongside as `SCM_RIGHTS`; each message documents
//! which ones it carries and in what order.

use crate::ctl::MAX_SLOTS;

const T_HELLO: u32 = 1;
const T_WELCOME: u32 = 2;
const T_RING_CREATED: u32 = 3;
const T_RING_DESTROYED: u32 = 4;
const T_RING_ACK: u32 = 5;
const T_COMMAND: u32 = 6;
const T_REPLY: u32 = 7;
const T_EVENT: u32 = 8;

/// Largest datagram either side sends.
pub const MAX_MSG: usize = 4096;

/// Graphics API of the game (for the menu title).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Api {
    Vulkan = 0,
    Dxvk = 1,
    Vkd3d = 2,
}

// `Hello::caps` bits.
pub const CAP_EXPORT_OPAQUE: u32 = 1 << 0;
pub const CAP_TIMELINE: u32 = 1 << 1;
pub const CAP_TRANSFER_SRC: u32 = 1 << 2;

/// Layer -> daemon, first message on a connection. No fds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hello {
    pub proto_ver: u32,
    pub pid: u32,
    pub api: Api,
    /// X11 window the swapchain presents to (0 = unknown).
    pub xid: u32,
    pub device_uuid: [u8; 16],
    pub driver_uuid: [u8; 16],
    pub driver_id: u32,
    pub swap_w: u32,
    pub swap_h: u32,
    pub swap_fmt: u32,
    pub caps: u32,
    /// `SteamAppId` of the game (0 = none).
    pub steam_app_id: u32,
    pub comm: String,
    pub exe: String,
}

/// Copies are signalled by an exported timeline semaphore (one extra fd).
pub const SYNC_TIMELINE: u32 = 0;
/// The driver cannot export a timeline: the layer waits on its own fences (off the present
/// thread) and only then marks a slot READY; no semaphore fd is sent.
pub const SYNC_LAYER: u32 = 1;

/// One exported ring. Carries `n_slots` memory fds, then the timeline semaphore fd when
/// `sync == SYNC_TIMELINE`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RingInfo {
    pub gen: u32,
    pub sync: u32,
    pub n_slots: u32,
    pub w: u32,
    pub h: u32,
    pub vk_format: u32,
    /// `VkImageUsageFlags` the slot images were created with (the importer must match).
    pub usage: u32,
    pub mem_size: Vec<u64>,
    pub mem_type: Vec<u32>,
}

/// Largest ring image side accepted from a peer (Vulkan's common `maxImageDimension2D`).
pub const MAX_RING_SIDE: u32 = 16_384;
/// Usage bits a ring image may carry; copy and sampling are what the daemon needs.
pub const RING_USAGE_ALLOWED: u32 = 0x1 | 0x2 | 0x4; // TRANSFER_SRC | TRANSFER_DST | SAMPLED
pub const RING_USAGE_REQUIRED: u32 = 0x1 | 0x4; // TRANSFER_SRC | SAMPLED

impl RingInfo {
    /// Everything a peer can get wrong before it reaches Vulkan: generation, slot count, size,
    /// usage and one memory descriptor per slot. `mem_types` = memory types of the importing
    /// device (each slot's type index must exist there).
    pub fn check(&self, mem_types: u32) -> Result<(), &'static str> {
        if self.gen == 0 || self.gen > 0x00ff_ffff {
            return Err("bad ring generation");
        }
        if self.sync > SYNC_LAYER {
            return Err("bad sync mode");
        }
        if self.n_slots == 0 || self.n_slots as usize > MAX_SLOTS {
            return Err("bad slot count");
        }
        if self.w == 0 || self.h == 0 || self.w > MAX_RING_SIDE || self.h > MAX_RING_SIDE {
            return Err("bad ring size");
        }
        if self.usage & !RING_USAGE_ALLOWED != 0 || self.usage & RING_USAGE_REQUIRED != RING_USAGE_REQUIRED {
            return Err("bad ring usage");
        }
        let n = self.n_slots as usize;
        if self.mem_size.len() != n || self.mem_type.len() != n {
            return Err("memory descriptors do not match the slots");
        }
        if self.mem_type.iter().any(|&t| t >= mem_types.min(32)) {
            return Err("unknown memory type");
        }
        // At least 4 bytes per pixel and no absurd sizes.
        let min = self.w as u64 * self.h as u64 * 4;
        if self.mem_size.iter().any(|&b| b < min || b > (1 << 32)) {
            return Err("bad slot memory size");
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Msg {
    Hello(Hello),
    /// Daemon -> layer. Fds: `[ctl_page memfd, doorbell eventfd (layer -> daemon),
    /// ui eventfd (daemon -> layer)]`.
    Welcome,
    /// Layer -> daemon. Fds: memory x `n_slots`, then the timeline semaphore.
    RingCreated(RingInfo),
    /// Layer -> daemon: stop using ring `gen`; reply with `RingAck`.
    RingDestroyed { gen: u32 },
    /// Daemon -> layer: every import of ring `gen` is closed, its memory may be freed.
    RingAck { gen: u32 },
    /// Control client -> daemon (`nfua-capture-ctl`), a text command line.
    Command(String),
    /// Daemon -> control client.
    Reply(String),
    /// Daemon -> layer: an event the layer reacts to (e.g. `shot-saved <path>`).
    Event(String),
}

struct W(Vec<u8>);

impl W {
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn bytes(&mut self, b: &[u8]) {
        self.0.extend_from_slice(b);
    }
    fn str(&mut self, s: &str) {
        let b = &s.as_bytes()[..s.len().min(1024)];
        self.u32(b.len() as u32);
        self.bytes(b);
    }
}

struct R<'a>(&'a [u8]);

impl R<'_> {
    fn take(&mut self, n: usize) -> Option<&[u8]> {
        if self.0.len() < n {
            return None;
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Some(a)
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn arr16(&mut self) -> Option<[u8; 16]> {
        self.take(16)?.try_into().ok()
    }
    fn str(&mut self) -> Option<String> {
        let n = self.u32()? as usize;
        if n > 1024 {
            return None;
        }
        Some(String::from_utf8_lossy(self.take(n)?).into_owned())
    }
}

impl Msg {
    /// Number of fds this message carries (the receiver checks it).
    pub fn fd_count(&self) -> usize {
        match self {
            Msg::Welcome => 3,
            Msg::RingCreated(r) => r.n_slots as usize + (r.sync == SYNC_TIMELINE) as usize,
            _ => 0,
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut w = W(Vec::with_capacity(128));
        match self {
            Msg::Hello(h) => {
                w.u32(T_HELLO);
                w.u32(h.proto_ver);
                w.u32(h.pid);
                w.u32(h.api as u32);
                w.u32(h.xid);
                w.bytes(&h.device_uuid);
                w.bytes(&h.driver_uuid);
                w.u32(h.driver_id);
                w.u32(h.swap_w);
                w.u32(h.swap_h);
                w.u32(h.swap_fmt);
                w.u32(h.caps);
                w.u32(h.steam_app_id);
                w.str(&h.comm);
                w.str(&h.exe);
            }
            Msg::Welcome => w.u32(T_WELCOME),
            Msg::RingCreated(r) => {
                w.u32(T_RING_CREATED);
                w.u32(r.gen);
                w.u32(r.sync);
                w.u32(r.n_slots);
                w.u32(r.w);
                w.u32(r.h);
                w.u32(r.vk_format);
                w.u32(r.usage);
                for i in 0..r.n_slots as usize {
                    w.u64(r.mem_size.get(i).copied().unwrap_or(0));
                    w.u32(r.mem_type.get(i).copied().unwrap_or(0));
                }
            }
            Msg::RingDestroyed { gen } => {
                w.u32(T_RING_DESTROYED);
                w.u32(*gen);
            }
            Msg::RingAck { gen } => {
                w.u32(T_RING_ACK);
                w.u32(*gen);
            }
            Msg::Command(s) => {
                w.u32(T_COMMAND);
                w.str(s);
            }
            Msg::Reply(s) => {
                w.u32(T_REPLY);
                w.str(s);
            }
            Msg::Event(s) => {
                w.u32(T_EVENT);
                w.str(s);
            }
        }
        w.0
    }

    pub fn decode(buf: &[u8]) -> Option<Msg> {
        let mut r = R(buf);
        let m = match r.u32()? {
            T_HELLO => Msg::Hello(Hello {
                proto_ver: r.u32()?,
                pid: r.u32()?,
                api: match r.u32()? {
                    1 => Api::Dxvk,
                    2 => Api::Vkd3d,
                    _ => Api::Vulkan,
                },
                xid: r.u32()?,
                device_uuid: r.arr16()?,
                driver_uuid: r.arr16()?,
                driver_id: r.u32()?,
                swap_w: r.u32()?,
                swap_h: r.u32()?,
                swap_fmt: r.u32()?,
                caps: r.u32()?,
                steam_app_id: r.u32()?,
                comm: r.str()?,
                exe: r.str()?,
            }),
            T_WELCOME => Msg::Welcome,
            T_RING_CREATED => {
                let gen = r.u32()?;
                let sync = r.u32()?;
                if sync > SYNC_LAYER {
                    return None;
                }
                let n_slots = r.u32()?;
                if n_slots == 0 || n_slots as usize > MAX_SLOTS {
                    return None;
                }
                let (w, h, vk_format, usage) = (r.u32()?, r.u32()?, r.u32()?, r.u32()?);
                let mut mem_size = Vec::new();
                let mut mem_type = Vec::new();
                for _ in 0..n_slots {
                    mem_size.push(r.u64()?);
                    mem_type.push(r.u32()?);
                }
                Msg::RingCreated(RingInfo { gen, sync, n_slots, w, h, vk_format, usage, mem_size, mem_type })
            }
            T_RING_DESTROYED => Msg::RingDestroyed { gen: r.u32()? },
            T_RING_ACK => Msg::RingAck { gen: r.u32()? },
            T_COMMAND => Msg::Command(r.str()?),
            T_REPLY => Msg::Reply(r.str()?),
            T_EVENT => Msg::Event(r.str()?),
            _ => return None,
        };
        r.0.is_empty().then_some(m)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_info_check_refuses_what_vulkan_must_never_see() {
        let ok = RingInfo { gen: 3, sync: SYNC_TIMELINE, n_slots: 2, w: 1366, h: 768, vk_format: 44, usage: 0x7, mem_size: vec![1366 * 768 * 4; 2], mem_type: vec![1, 2] };
        assert_eq!(ok.check(8), Ok(()));
        let bad = |f: &dyn Fn(&mut RingInfo)| {
            let mut r = ok.clone();
            f(&mut r);
            r.check(8).is_err()
        };
        assert!(bad(&|r| r.w = 0), "zero width");
        assert!(bad(&|r| r.h = 0), "zero height");
        assert!(bad(&|r| r.w = 40_000), "huge");
        assert!(bad(&|r| r.gen = 0));
        assert!(bad(&|r| r.mem_type[1] = 8), "type index past the device's types");
        assert!(bad(&|r| r.mem_type.pop().map(|_| ()).unwrap()), "descriptor count");
        assert!(bad(&|r| r.usage = 0x10), "colour attachment is not ours to import");
        assert!(bad(&|r| r.usage = 0x2), "no sampling");
        assert!(bad(&|r| r.mem_size[0] = 16), "too small for the image");
        assert!(bad(&|r| r.sync = 7));
    }

    fn hello() -> Hello {
        Hello {
            proto_ver: crate::PROTO_VERSION,
            pid: 4242,
            api: Api::Dxvk,
            xid: 0x0340_0007,
            device_uuid: [7; 16],
            driver_uuid: [9; 16],
            driver_id: 4,
            swap_w: 3840,
            swap_h: 2160,
            swap_fmt: 44,
            caps: CAP_EXPORT_OPAQUE | CAP_TIMELINE,
            steam_app_id: 730,
            comm: "cs2".into(),
            exe: "/games/Counter-Strike Global Offensive/game/bin/linuxsteamrt64/cs2".into(),
        }
    }

    #[test]
    fn every_message_roundtrips() {
        let ring = RingInfo {
            gen: 3,
            sync: SYNC_TIMELINE,
            n_slots: 4,
            w: 3840,
            h: 2160,
            vk_format: 44,
            usage: 0x7,
            mem_size: vec![33_554_432; 4],
            mem_type: vec![1, 1, 1, 1],
        };
        for m in [
            Msg::Hello(hello()),
            Msg::Welcome,
            Msg::RingCreated(ring.clone()),
            Msg::RingDestroyed { gen: 3 },
            Msg::RingAck { gen: 3 },
            Msg::Command("save 60".into()),
            Msg::Reply("OK saved".into()),
            Msg::Event("shot-saved /x/Snip.png".into()),
        ] {
            let b = m.encode();
            assert!(b.len() <= MAX_MSG);
            assert_eq!(Msg::decode(&b), Some(m.clone()));
        }
        assert_eq!(Msg::RingCreated(ring.clone()).fd_count(), 5);
        assert_eq!(Msg::RingCreated(RingInfo { sync: SYNC_LAYER, ..ring }).fd_count(), 4, "no semaphore fd");
        assert_eq!(Msg::Welcome.fd_count(), 3);
    }

    #[test]
    fn truncated_trailing_or_hostile_input_is_rejected() {
        let b = Msg::Hello(hello()).encode();
        for cut in 0..b.len() {
            assert!(Msg::decode(&b[..cut]).is_none(), "cut at {cut}");
        }
        let mut extra = b.clone();
        extra.push(0);
        assert!(Msg::decode(&extra).is_none(), "trailing bytes");
        // A ring claiming more slots than exist.
        let mut bad = vec![];
        bad.extend_from_slice(&T_RING_CREATED.to_le_bytes());
        bad.extend_from_slice(&1u32.to_le_bytes());
        bad.extend_from_slice(&0u32.to_le_bytes());
        bad.extend_from_slice(&99u32.to_le_bytes());
        assert!(Msg::decode(&bad).is_none());
        // A string length larger than the datagram.
        let mut s = T_COMMAND.to_le_bytes().to_vec();
        s.extend_from_slice(&u32::MAX.to_le_bytes());
        assert!(Msg::decode(&s).is_none());
        assert!(Msg::decode(&[0xff, 0, 0, 0]).is_none(), "unknown tag");
    }
}
