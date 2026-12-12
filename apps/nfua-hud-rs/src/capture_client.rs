//! The layer's side of the capture socket, driven by the `nfua-hud-bg` thread (no extra thread,
//! no timers: the socket and the daemon's UI eventfd join the thread's existing `ppoll` set).

use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;

use nfua_capture_proto::ctl::{self, CtlMap};
use nfua_capture_proto::msg::{Api, Hello, Msg, RingInfo, CAP_EXPORT_OPAQUE, CAP_TIMELINE, CAP_TRANSFER_SRC};
use nfua_capture_proto::{sock, PROTO_VERSION};

use crate::capture::{self, CaptureRing, Target, RING_SLOTS, SLOT_USAGE};
use crate::vk_abi::{VK_QUEUE_COMPUTE_BIT, VK_QUEUE_GRAPHICS_BIT, VK_QUEUE_TRANSFER_BIT, VK_SUCCESS};

/// Held while a ring is being built, and by the swapchain/device teardown hooks, so a ring is
/// never built against objects that are being destroyed.
pub fn build_lock() -> &'static Mutex<()> {
    static L: Mutex<()> = Mutex::new(());
    &L
}

/// A ring retired by a teardown hook (generation), to be announced to the daemon.
static RETIRED: AtomicU32 = AtomicU32::new(0);

pub fn ring_retired(gen: u32) {
    RETIRED.store(gen, Ordering::Release);
    capture::set_ring_gen(0, 0);
    crate::recorder::wake_bg();
}

struct Conn {
    sock: OwnedFd,
    ui: Option<OwnedFd>,
    welcomed: bool,
    /// Ring generation the daemon knows (0 = none), its swapchain and queue family.
    ring_gen: u32,
    ring_sc: u64,
    ring_qf: u32,
}

#[derive(Default)]
pub struct Client {
    conn: Option<Conn>,
    /// Layer-signalled ring in use (fence completion done here, on the bg thread).
    fence_sync: Option<std::sync::Arc<capture::FenceSync>>,
    /// The daemon asked us to (re)connect, or we have not tried yet with a target.
    want_connect: bool,
    tried_target: Option<u64>,
    next_gen: u32,
}

/// Bounded wait for a disarmed / replaced ring's last copies (its swapchain stays alive; a ring
/// still busy after it is left to the device teardown).
const RETIRE_WAIT_NS: u64 = 2_000_000_000;

fn api_of() -> Api {
    match crate::recorder::presenting_api_name() {
        "DXVK" => Api::Dxvk,
        "VKD3D" => Api::Vkd3d,
        _ => Api::Vulkan,
    }
}

/// The executable path for game naming, with the home directory folded to `~` (the folder
/// names below it are all the daemon needs).
fn exe_for_naming(exe: &str, home: Option<&str>) -> String {
    match home {
        Some(h) if !h.is_empty() && h != "/" && exe.strip_prefix(h).is_some_and(|r| r.starts_with('/')) => format!("~{}", &exe[h.len()..]),
        _ => exe.to_string(),
    }
}

fn hello(t: &Target) -> Hello {
    let comm = std::fs::read_to_string("/proc/self/comm").unwrap_or_default().trim().to_string();
    let exe = std::fs::read_link("/proc/self/exe").map(|p| p.display().to_string()).unwrap_or_default();
    let home = std::env::var("HOME").ok();
    Hello {
        proto_ver: PROTO_VERSION,
        pid: std::process::id(),
        api: api_of(),
        xid: 0,
        device_uuid: t.ident.device_uuid,
        driver_uuid: t.ident.driver_uuid,
        driver_id: t.ident.driver_id,
        swap_w: t.extent.width,
        swap_h: t.extent.height,
        swap_fmt: t.format as u32,
        caps: CAP_EXPORT_OPAQUE | CAP_TIMELINE | CAP_TRANSFER_SRC,
        steam_app_id: std::env::var("SteamAppId").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0),
        comm,
        exe: exe_for_naming(&exe, home.as_deref()),
    }
}

fn target_key(t: &Target) -> u64 {
    t.swapchain ^ ((t.device_key as u64) << 1)
}

/// A ring built under the build lock, to be announced once the lock is released.
struct Built {
    info: RingInfo,
    fds: capture::RingFds,
    swapchain: u64,
    qf: u32,
    fence_sync: Option<std::sync::Arc<capture::FenceSync>>,
}

impl Client {
    pub fn request_connect(&mut self) {
        self.want_connect = true;
    }

    /// Fds for the bg thread's poll set: `[socket, ui eventfd]` (-1 = none).
    pub fn poll_fds(&self) -> [i32; 2] {
        match &self.conn {
            Some(c) => [c.sock.as_raw_fd(), c.ui.as_ref().map(|u| u.as_raw_fd()).unwrap_or(-1)],
            None => [-1, -1],
        }
    }

    pub fn connected(&self) -> bool {
        self.conn.as_ref().is_some_and(|c| c.welcomed)
    }

    fn try_connect(&mut self, t: &Target) {
        let name = sock::abstract_name(unsafe { libc::geteuid() });
        let s = match sock::connect(&name, true) {
            Ok(s) => s,
            Err(e) => {
                if crate::debug_enabled() {
                    eprintln!("nfua-hud: capture daemon not reachable ({e})");
                }
                return;
            }
        };
        if crate::debug_enabled() {
            eprintln!("nfua-hud: connected to the capture daemon");
        }
        if !sock::peer_is_self_uid(&s) {
            return;
        }
        if sock::send_msg(&s, &Msg::Hello(hello(t)), &[]).is_err() {
            return;
        }
        self.conn = Some(Conn { sock: s, ui: None, welcomed: false, ring_gen: 0, ring_sc: 0, ring_qf: u32::MAX });
    }

    /// Drop the connection. Never called with the build lock held (the ring is retired under it).
    fn disconnect(&mut self) {
        capture::clear_ctl();
        self.conn = None;
        self.fence_sync = None;
        crate::recorder::set_menu_visible(false);
        retire_ring_any();
    }

    /// Socket readable / hung up.
    pub fn on_socket(&mut self, revents: i16) {
        if revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 && revents & libc::POLLIN == 0 {
            self.disconnect();
            return;
        }
        loop {
            let Some(c) = self.conn.as_mut() else { return };
            match sock::recv_msg(&c.sock) {
                Ok(Some((Msg::Welcome, fds))) => {
                    // Exactly one welcome per connection: a second one is a protocol error (and
                    // would leak a mapping per message).
                    if c.welcomed {
                        self.disconnect();
                        return;
                    }
                    let mut it = fds.into_iter();
                    let (Some(page_fd), Some(door), Some(ui)) = (it.next(), it.next(), it.next()) else {
                        self.disconnect();
                        return;
                    };
                    let Ok(map) = CtlMap::open(&page_fd) else {
                        self.disconnect();
                        return;
                    };
                    // Never unmapped: the present thread may read it at any time.
                    let page: &'static CtlMap = Box::leak(Box::new(map));
                    if !capture::publish_ctl(page, door) {
                        self.disconnect();
                        return;
                    }
                    c.ui = Some(ui);
                    c.welcomed = true;
                }
                Ok(Some(_)) => {}
                Ok(None) => return,
                Err(_) => {
                    self.disconnect();
                    return;
                }
            }
        }
    }

    /// The daemon rang the UI eventfd (menu / toast / work bits changed).
    pub fn on_ui(&mut self) {
        if let Some(fd) = self.conn.as_ref().and_then(|c| c.ui.as_ref()) {
            sock::drain(fd.as_raw_fd());
        }
    }

    /// Layer-signalled ring: mark slots whose copies finished READY. `true` = still pending.
    pub fn complete_frames(&mut self) -> bool {
        let Some(fs) = self.fence_sync.clone() else { return false };
        let _g = build_lock().lock();
        if !fs.alive.load(Ordering::Acquire) {
            self.fence_sync = None;
            return false;
        }
        capture::complete_fenced(&fs)
    }

    /// Some layer-signalled copy is still waiting for its fence (poll again soon).
    pub fn frames_pending(&self) -> bool {
        self.fence_sync.as_ref().is_some_and(|fs| fs.alive.load(Ordering::Acquire) && fs.pending.load(Ordering::Acquire) != 0)
    }

    /// Bring the ring in line with what the daemon wants. Called on every bg wake-up; cheap
    /// when nothing changed.
    pub fn maintain(&mut self) {
        let target = capture::target();
        if self.conn.is_none() {
            if let Some(t) = target {
                let key = target_key(&t);
                if self.want_connect || self.tried_target != Some(key) {
                    self.tried_target = Some(key);
                    self.want_connect = false;
                    self.try_connect(&t);
                }
            }
            return;
        }
        let retired = RETIRED.swap(0, Ordering::AcqRel);
        if retired != 0 {
            if !self.send(&Msg::RingDestroyed { gen: retired }, &[]) {
                self.disconnect();
                return;
            }
            if let Some(c) = self.conn.as_mut() {
                if c.ring_gen == retired {
                    c.ring_gen = 0;
                }
            }
        }
        if !self.connected() {
            return;
        }
        let page = match capture::ctl() {
            Some(p) => p,
            None => return,
        };
        let work = page.present_work.load(Ordering::Acquire);
        if work & ctl::WORK_MENU != 0 {
            // Draw from the very next present; the bg paint keeps it in step afterwards.
            crate::recorder::set_menu_visible(true);
        }
        let want_ring = work & (ctl::WORK_CAPTURE | ctl::WORK_SHOT) != 0;
        let (have, have_sc, have_qf) = self.conn.as_ref().map(|c| (c.ring_gen, c.ring_sc, c.ring_qf)).unwrap_or((0, 0, u32::MAX));
        match (want_ring, have, target) {
            (true, 0, Some(t)) => self.build_ring(&t),
            // The game now presents this swapchain from another queue family: rebuild for it.
            (true, g, Some(t)) if g != 0 && t.swapchain == have_sc && capture::observed_family(have_sc).is_some_and(|qf| qf != have_qf) => self.build_ring(&t),
            // Disarmed: the ring goes once the daemon has read every slot (a screenshot that
            // was just copied must not lose its ring under it).
            (false, g, _) if g != 0 && page.all_free(g, RING_SLOTS) => {
                retire_ring_any();
                if !self.send(&Msg::RingDestroyed { gen: g }, &[]) {
                    self.disconnect();
                    return;
                }
                if let Some(c) = self.conn.as_mut() {
                    c.ring_gen = 0;
                }
            }
            _ => {}
        }
    }

    /// `true` = sent. A failed send is handled by the caller (after releasing any lock).
    fn send(&mut self, m: &Msg, fds: &[i32]) -> bool {
        self.conn.as_ref().is_some_and(|c| sock::send_msg(&c.sock, m, fds).is_ok())
    }

    fn build_ring(&mut self, t: &Target) {
        // The ring's command pool belongs to the family the game presents from: wait until a
        // present of this swapchain was seen.
        let Some(qf) = capture::observed_family(t.swapchain) else { return };
        // A wrapped generation could meet a stale slot of the same number on this page: start a
        // fresh connection (and page) instead.
        let gen = ctl::next_gen(self.next_gen);
        if gen <= self.next_gen {
            self.next_gen = 0;
            self.disconnect();
            self.want_connect = true;
            return;
        }
        self.next_gen = gen;
        let built = {
            let _g = build_lock().lock();
            self.build_locked(t, qf, gen)
        };
        // Lock released: a failed send may now disconnect (which takes the build lock itself).
        let Some(b) = built else { return };
        self.fence_sync = b.fence_sync.clone();
        let ok = self.send(&Msg::RingCreated(b.info), &capture::raw_fds(&b.fds));
        drop(b.fds);
        if !ok {
            self.disconnect();
            return;
        }
        if let Some(c) = self.conn.as_mut() {
            c.ring_gen = gen;
            c.ring_sc = b.swapchain;
            c.ring_qf = b.qf;
            capture::set_ring_gen(gen, b.swapchain);
        }
    }

    /// Build and install a ring (build lock held). Never sends, never disconnects.
    fn build_locked(&mut self, t: &Target, qf: u32, gen: u32) -> Option<Built> {
        // The target may have gone while we waited for the lock.
        if capture::target().map(|x| x.swapchain) != Some(t.swapchain) {
            return None;
        }
        let (h, mp, sld, queries, qf_flags) = crate::with_overlay(t.device_key, |ov| {
            (ov.handle(), ov.mem_props, ov.set_loader_data, ov.capture.queries, ov.queue_family_flags.get(qf as usize).copied().unwrap_or(0))
        })?;
        // The copy needs a queue that can do transfers.
        if qf_flags & (VK_QUEUE_GRAPHICS_BIT | VK_QUEUE_COMPUTE_BIT | VK_QUEUE_TRANSFER_BIT) == 0 {
            return None;
        }
        let get_imgs = h.vt.get_swapchain_images?;
        let mut n = 0u32;
        unsafe {
            if get_imgs(h.dev, t.swapchain, &mut n, std::ptr::null_mut()) != VK_SUCCESS || n == 0 {
                return None;
            }
        }
        let mut imgs = vec![0u64; n as usize];
        unsafe {
            if get_imgs(h.dev, t.swapchain, &mut n, imgs.as_mut_ptr()) != VK_SUCCESS {
                return None;
            }
        }
        imgs.truncate(n as usize);
        let (ring, fds) = match unsafe { CaptureRing::create(&h, &mp, sld, &queries, t, qf, &imgs, gen) } {
            Ok(r) => r,
            Err(why) => {
                if crate::debug_enabled() {
                    eprintln!("nfua-hud: capture ring not built: {why}");
                }
                return None;
            }
        };
        if crate::debug_enabled() {
            eprintln!("nfua-hud: capture ring {} built ({}x{}, {} slots, family {qf})", gen, ring.w, ring.h, RING_SLOTS);
        }
        let info = RingInfo {
            gen,
            sync: ring.sync,
            n_slots: RING_SLOTS as u32,
            w: ring.w,
            h: ring.h,
            vk_format: ring.format as u32,
            usage: SLOT_USAGE,
            mem_size: ring.mem_sizes.clone(),
            mem_type: ring.mem_types.clone(),
        };
        let fence_sync = ring.fence_sync.clone();
        // Install, replacing (and retiring) any older ring of this device. The daemon learns
        // about the new generation below; until then the present path ignores the new ring.
        capture::set_ring_gen(0, 0);
        let old = crate::with_overlay(t.device_key, |ov| ov.capture.ring.replace(ring)).flatten();
        if let Some(o) = old {
            let sc = o.swapchain;
            if let Some(sems) = unsafe { o.retire(&h, RETIRE_WAIT_NS) } {
                crate::with_overlay(t.device_key, |ov| ov.retain_capture_semaphores(sc, sems));
            }
        }
        if let Some(page) = capture::ctl() {
            page.reset_ring(gen, RING_SLOTS);
        }
        Some(Built { info, fds, swapchain: t.swapchain, qf, fence_sync })
    }
}

impl Drop for Client {
    /// The bg worker is leaving: nothing may keep pointing at this connection.
    fn drop(&mut self) {
        if self.conn.is_some() {
            self.disconnect();
        }
    }
}

/// Retire the ring of the current target's device (disarm / disconnect). Takes the build lock.
fn retire_ring_any() {
    capture::set_ring_gen(0, 0);
    let Some(t) = capture::target() else { return };
    let _g = build_lock().lock();
    if let Some((h, Some(r))) = crate::with_overlay(t.device_key, |ov| (ov.handle(), ov.capture.ring.take())) {
        let sc = r.swapchain;
        if let Some(sems) = unsafe { r.retire(&h, RETIRE_WAIT_NS) } {
            crate::with_overlay(t.device_key, |ov| ov.retain_capture_semaphores(sc, sems));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_is_folded_out_of_the_exe_path() {
        assert_eq!(exe_for_naming("/srv/player/Games/Foo/bin/foo", Some("/srv/player")), "~/Games/Foo/bin/foo");
        assert_eq!(exe_for_naming("/srv/player2/foo", Some("/srv/player")), "/srv/player2/foo", "prefix of another dir");
        assert_eq!(exe_for_naming("/usr/bin/vkcube", Some("/srv/player")), "/usr/bin/vkcube");
        assert_eq!(exe_for_naming("/x/y", Some("/")), "/x/y");
        assert_eq!(exe_for_naming("/x/y", None), "/x/y");
    }

    /// A failed send while a ring is being built must never re-enter the build lock from the
    /// thread that holds it (it used to disconnect inside the locked section).
    #[test]
    fn a_failed_ring_announcement_never_deadlocks_on_the_build_lock() {
        let (a, b) = sock::pair().unwrap();
        drop(b); // the daemon is gone: every send fails
        let mut c = Client::default();
        c.conn = Some(Conn { sock: a, ui: None, welcomed: true, ring_gen: 0, ring_sc: 0, ring_qf: 0 });
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let d = done.clone();
        let t = std::thread::spawn(move || {
            // What build_ring does after building: release the lock, then announce.
            let built = {
                let _g = build_lock().lock();
                Some(())
            };
            if built.is_some() && !c.send(&Msg::RingDestroyed { gen: 1 }, &[]) {
                c.disconnect(); // takes the build lock: must not be held here
            }
            assert!(c.conn.is_none());
            d.store(true, Ordering::Release);
        });
        let t0 = std::time::Instant::now();
        while !done.load(Ordering::Acquire) && t0.elapsed() < std::time::Duration::from_secs(5) {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(done.load(Ordering::Acquire), "disconnect after a failed send deadlocked");
        t.join().unwrap();
        assert!(build_lock().try_lock().is_ok(), "lock released");
    }
}
