//! In-game capture, layer side: one GPU copy per captured frame into an exportable ring that
//! `nfua-capture-d` imports. Nothing here runs unless the daemon armed capture.
//!
//! - Create time (`vkCreateDevice`): the external-memory/semaphore extensions (and timeline
//!   semaphores, if the game did not enable them) are added to a COPY of the create info. If
//!   the driver refuses, the game's own create info is used and capture stays off for that
//!   device: a game never fails to start because of capture.
//! - Ring: allocated on the background thread when the daemon arms capture, never on the
//!   present thread. Copy command buffers are recorded once per (swapchain image, slot).
//! - Present: claim a FREE slot (CAS) or drop the frame; submit the pre-recorded copy waiting on
//!   the game's semaphores; publish the slot; ring the daemon's eventfd. No fence waits, no
//!   allocations, no CPU copies. The game's queue never waits on anything the daemon does.

use std::ffi::{c_char, c_void, CStr};
use std::os::fd::{FromRawFd, OwnedFd};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use nfua_capture_proto::ctl::{self, CtlPage, ReadySlot};

use crate::overlay::DeviceHandle;
use crate::vk_abi::*;

/// Slots in a ring (4 x 33 MB at 4K, only while armed).
pub const RING_SLOTS: usize = 4;
const WAIT_TIMEOUT_NS: u64 = 2_000_000_000;

// ---------------------------------------------------------------------------------------------
// Device creation: extension and feature injection
// ---------------------------------------------------------------------------------------------

/// Extensions capture needs on top of what the game enabled (promoted ones are harmless to add).
const WANT_EXTS: [&CStr; 5] = [
    c"VK_KHR_external_memory",
    c"VK_KHR_external_memory_fd",
    c"VK_KHR_external_semaphore",
    c"VK_KHR_external_semaphore_fd",
    c"VK_KHR_timeline_semaphore",
];

/// How the game's `pNext` chain enables timeline semaphores.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimelineInChain {
    /// No feature struct that covers it: we may prepend our own.
    Absent,
    /// Present and enabled.
    Enabled,
    /// Present but disabled (we cannot change the game's struct): no capture.
    Disabled,
    /// The chain is longer than we walk: nothing is known, so capture stays off (prepending a
    /// feature struct that may already be further down would make device creation invalid).
    Unknown,
}

/// Longest `pNext` chain walked.
const MAX_CHAIN: usize = 128;

/// Walk a device create `pNext` chain.
///
/// # Safety
/// `p` must be NULL or a valid Vulkan `pNext` chain.
pub unsafe fn scan_timeline(mut p: *const c_void) -> TimelineInChain {
    let mut guard = 0;
    while !p.is_null() {
        if guard >= MAX_CHAIN {
            return TimelineInChain::Unknown;
        }
        let base = &*(p as *const VkBaseInStructure);
        match base.sType {
            VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_2_FEATURES => {
                let f = &*(p as *const VkPhysicalDeviceVulkan12FeaturesHead);
                return if f.timelineSemaphore != 0 { TimelineInChain::Enabled } else { TimelineInChain::Disabled };
            }
            VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_TIMELINE_SEMAPHORE_FEATURES => {
                let f = &*(p as *const VkPhysicalDeviceTimelineSemaphoreFeatures);
                return if f.timelineSemaphore != 0 { TimelineInChain::Enabled } else { TimelineInChain::Disabled };
            }
            _ => {}
        }
        p = base.pNext as *const c_void;
        guard += 1;
    }
    TimelineInChain::Absent
}

/// A modified device create info and everything it points to.
pub struct DevicePlan {
    pub ci: VkDeviceCreateInfo,
    _names: Vec<*const c_char>,
    _timeline: Box<VkPhysicalDeviceTimelineSemaphoreFeatures>,
}

/// Extension names to add (pure): every wanted one the device has and the game did not enable.
pub fn missing_exts<'a>(enabled: &[&CStr], supported: &[&CStr], want: &[&'a CStr]) -> Option<Vec<&'a CStr>> {
    let has = |n: &CStr| supported.contains(&n);
    // The fd handle types are required; the rest is only added where the device lists it.
    if !has(c"VK_KHR_external_memory_fd") || !has(c"VK_KHR_external_semaphore_fd") {
        return None;
    }
    Some(want.iter().copied().filter(|n| has(n) && !enabled.contains(n)).collect())
}

/// Build the capture create info. `None` = leave the game's create info alone (capture off).
///
/// # Safety
/// `ci` must be a valid create info; `enum_exts` / `features2` the next layer's functions for
/// `phys`.
pub unsafe fn plan_device(
    ci: &VkDeviceCreateInfo,
    phys: VkPhysicalDevice,
    enum_exts: PFN_vkEnumerateDeviceExtensionProperties,
    features2: Option<PFN_vkGetPhysicalDeviceFeatures2>,
) -> Option<DevicePlan> {
    let mut n: u32 = 0;
    if enum_exts(phys, ptr::null(), &mut n, ptr::null_mut()) != VK_SUCCESS || n == 0 {
        return None;
    }
    let mut props: Vec<VkExtensionProperties> = (0..n).map(|_| std::mem::zeroed()).collect();
    if enum_exts(phys, ptr::null(), &mut n, props.as_mut_ptr()) != VK_SUCCESS {
        return None;
    }
    let supported: Vec<&CStr> = props[..n as usize].iter().map(|p| CStr::from_ptr(p.extensionName.as_ptr())).collect();
    let enabled: Vec<&CStr> = (0..ci.enabledExtensionCount as usize)
        .filter_map(|i| {
            let p = *ci.ppEnabledExtensionNames.add(i);
            (!p.is_null()).then(|| CStr::from_ptr(p))
        })
        .collect();
    let add = missing_exts(&enabled, &supported, &WANT_EXTS)?;
    let timeline = scan_timeline(ci.pNext);
    if matches!(timeline, TimelineInChain::Disabled | TimelineInChain::Unknown) {
        return None;
    }
    let mut feat = Box::new(VkPhysicalDeviceTimelineSemaphoreFeatures {
        sType: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_TIMELINE_SEMAPHORE_FEATURES,
        pNext: ptr::null_mut(),
        timelineSemaphore: VK_FALSE,
    });
    let mut out = VkDeviceCreateInfo { ..*ci };
    if timeline == TimelineInChain::Absent {
        // Only if the device has the feature at all.
        let f2 = features2?;
        let mut probe = VkPhysicalDeviceTimelineSemaphoreFeatures {
            sType: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_TIMELINE_SEMAPHORE_FEATURES,
            pNext: ptr::null_mut(),
            timelineSemaphore: VK_FALSE,
        };
        let mut fq = VkPhysicalDeviceFeatures2Raw {
            sType: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2,
            pNext: &mut probe as *mut _ as *mut c_void,
            features: [0; 55],
        };
        f2(phys, &mut fq);
        if probe.timelineSemaphore == 0 {
            return None;
        }
        feat.timelineSemaphore = VK_TRUE;
        feat.pNext = ci.pNext as *mut c_void;
        out.pNext = &*feat as *const _ as *const c_void;
    }
    let mut names: Vec<*const c_char> = enabled.iter().map(|n| n.as_ptr()).collect();
    names.extend(add.iter().map(|n| n.as_ptr()));
    out.enabledExtensionCount = names.len() as u32;
    out.ppEnabledExtensionNames = names.as_ptr();
    Some(DevicePlan { ci: out, _names: names, _timeline: feat })
}

// ---------------------------------------------------------------------------------------------
// Per-device capture facts
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default)]
pub struct DeviceIdentity {
    pub device_uuid: [u8; 16],
    pub driver_uuid: [u8; 16],
    pub driver_id: u32,
}

/// Identity of `phys` (UUIDs are what lets the daemon open the very same GPU).
///
/// # Safety
/// `props2` must be the instance's `vkGetPhysicalDeviceProperties2`.
pub unsafe fn identity(phys: VkPhysicalDevice, props2: PFN_vkGetPhysicalDeviceProperties2) -> DeviceIdentity {
    let mut drv = VkPhysicalDeviceDriverProperties {
        sType: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DRIVER_PROPERTIES,
        pNext: ptr::null_mut(),
        driverID: 0,
        driverName: [0; 256],
        driverInfo: [0; 256],
        conformanceVersion: [0; 4],
    };
    let mut id = VkPhysicalDeviceIDProperties {
        sType: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_ID_PROPERTIES,
        pNext: &mut drv as *mut _ as *mut c_void,
        deviceUUID: [0; 16],
        driverUUID: [0; 16],
        deviceLUID: [0; 8],
        deviceNodeMask: 0,
        deviceLUIDValid: 0,
    };
    let mut p = VkPhysicalDeviceProperties2Raw { sType: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2, pNext: &mut id as *mut _ as *mut c_void, properties: [0; 128] };
    props2(phys, &mut p);
    DeviceIdentity { device_uuid: id.deviceUUID, driver_uuid: id.driverUUID, driver_id: drv.driverID }
}

/// Instance-level queries a ring needs before it creates anything.
#[derive(Clone, Copy, Default)]
pub struct CaptureQueries {
    pub phys: usize,
    pub image_format2: Option<PFN_vkGetPhysicalDeviceImageFormatProperties2>,
    pub ext_semaphore: Option<PFN_vkGetPhysicalDeviceExternalSemaphoreProperties>,
}

/// Capture state of one device (inside its overlay mutex).
#[derive(Default)]
pub struct DeviceCapture {
    /// The device was created with the capture extensions and timeline semaphores.
    pub enabled: bool,
    pub ident: DeviceIdentity,
    pub queries: CaptureQueries,
    pub ring: Option<CaptureRing>,
}

/// Can an `OPAQUE_FD` exportable image of this exact shape be created? (VUID-VkImageCreateInfo-pNext-00990)
///
/// # Safety
/// `q` must hold the instance's functions for `q.phys`.
pub unsafe fn image_exportable(q: &CaptureQueries, format: VkFormat, usage: VkFlags) -> bool {
    let Some(f) = q.image_format2 else { return false };
    let ext_info = VkPhysicalDeviceExternalImageFormatInfo {
        sType: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_EXTERNAL_IMAGE_FORMAT_INFO,
        pNext: ptr::null(),
        handleType: VK_EXTERNAL_HANDLE_TYPE_OPAQUE_FD_BIT,
    };
    let info = VkPhysicalDeviceImageFormatInfo2 {
        sType: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_IMAGE_FORMAT_INFO_2,
        pNext: &ext_info as *const _ as *const c_void,
        format,
        imageType: VK_IMAGE_TYPE_2D,
        tiling: VK_IMAGE_TILING_OPTIMAL,
        usage,
        flags: 0,
    };
    let mut ext_props = VkExternalImageFormatProperties {
        sType: VK_STRUCTURE_TYPE_EXTERNAL_IMAGE_FORMAT_PROPERTIES,
        pNext: ptr::null_mut(),
        externalMemoryProperties: VkExternalMemoryProperties::default(),
    };
    let mut props = VkImageFormatProperties2 {
        sType: VK_STRUCTURE_TYPE_IMAGE_FORMAT_PROPERTIES_2,
        pNext: &mut ext_props as *mut _ as *mut c_void,
        imageFormatProperties: VkImageFormatProperties::default(),
    };
    f(q.phys as VkPhysicalDevice, &info, &mut props) == VK_SUCCESS
        && ext_props.externalMemoryProperties.externalMemoryFeatures & VK_EXTERNAL_MEMORY_FEATURE_EXPORTABLE_BIT != 0
        && ext_props.externalMemoryProperties.compatibleHandleTypes & VK_EXTERNAL_HANDLE_TYPE_OPAQUE_FD_BIT != 0
}

/// Can a timeline semaphore be exported as `OPAQUE_FD`? `false` = layer-signalled sync.
///
/// # Safety
/// `q` must hold the instance's functions for `q.phys`.
pub unsafe fn timeline_exportable(q: &CaptureQueries) -> bool {
    let Some(f) = q.ext_semaphore else { return false };
    let ty = VkSemaphoreTypeCreateInfo { sType: VK_STRUCTURE_TYPE_SEMAPHORE_TYPE_CREATE_INFO, pNext: ptr::null(), semaphoreType: VK_SEMAPHORE_TYPE_TIMELINE, initialValue: 0 };
    let info = VkPhysicalDeviceExternalSemaphoreInfo {
        sType: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_EXTERNAL_SEMAPHORE_INFO,
        pNext: &ty as *const _ as *const c_void,
        handleType: VK_EXTERNAL_HANDLE_TYPE_OPAQUE_FD_BIT,
    };
    let mut out = VkExternalSemaphoreProperties {
        sType: VK_STRUCTURE_TYPE_EXTERNAL_SEMAPHORE_PROPERTIES,
        pNext: ptr::null_mut(),
        exportFromImportedHandleTypes: 0,
        compatibleHandleTypes: 0,
        externalSemaphoreFeatures: 0,
    };
    f(q.phys as VkPhysicalDevice, &info, &mut out);
    out.externalSemaphoreFeatures & VK_EXTERNAL_SEMAPHORE_FEATURE_EXPORTABLE_BIT != 0
        && out.compatibleHandleTypes & VK_EXTERNAL_HANDLE_TYPE_OPAQUE_FD_BIT != 0
}

/// Format whose bytes are a verbatim copy of the swapchain's (sRGB -> UNORM).
pub fn unorm_of(f: VkFormat) -> VkFormat {
    match f {
        50 => 44,
        43 => 37,
        57 => 51,
        other => other,
    }
}

// ---------------------------------------------------------------------------------------------
// Daemon connection globals (written by the bg thread, read on the present path)
// ---------------------------------------------------------------------------------------------

/// Mapped control page of the connected daemon (never unmapped: a page that was ever published
/// stays valid for the life of the process, so the present thread can never touch freed memory).
static CTL: AtomicPtr<CtlPage> = AtomicPtr::new(ptr::null_mut());
/// Doorbell fd NUMBER rung by the present path. It is created once and never closed: on connect
/// the daemon's eventfd is `dup3`ed onto it, on disconnect a private dummy eventfd is. A present
/// that loaded the number just before a disconnect therefore rings a harmless dummy, never a
/// file the game opened under a recycled fd number.
static DOORBELL: AtomicI32 = AtomicI32::new(-1);
/// The private dummy eventfd (never closed either).
static DUMMY_DOOR: AtomicI32 = AtomicI32::new(-1);
/// Generation of the ring the daemon knows about (0 = none) and its swapchain.
static RING_GEN: AtomicU32 = AtomicU32::new(0);
static RING_SC: AtomicU64 = AtomicU64::new(0);
/// The capture target swapchain, and the queue family it was last seen presenting from.
static TARGET_SC: AtomicU64 = AtomicU64::new(0);
static OBSERVED_SC: AtomicU64 = AtomicU64::new(0);
static OBSERVED_QF: AtomicU32 = AtomicU32::new(u32::MAX);

#[inline]
pub fn ctl() -> Option<&'static CtlPage> {
    let p = CTL.load(Ordering::Acquire);
    // SAFETY: published pages are leaked (never unmapped).
    (!p.is_null()).then(|| unsafe { &*p })
}

/// The stable doorbell number (bg thread; created on first use).
fn doorbell_slot() -> Option<(i32, i32)> {
    let (d, s) = (DUMMY_DOOR.load(Ordering::Acquire), DOORBELL.load(Ordering::Acquire));
    if d >= 0 && s >= 0 {
        return Some((d, s));
    }
    let dummy = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    if dummy < 0 {
        return None;
    }
    let stable = unsafe { libc::fcntl(dummy, libc::F_DUPFD_CLOEXEC, 0) };
    if stable < 0 {
        unsafe { libc::close(dummy) };
        return None;
    }
    DUMMY_DOOR.store(dummy, Ordering::Release);
    DOORBELL.store(stable, Ordering::Release);
    Some((dummy, stable))
}

/// Publish a connection (bg thread): the doorbell first, the page last. `false` = could not
/// install the doorbell (the connection is then not used).
pub fn publish_ctl(page: &'static CtlPage, doorbell: OwnedFd) -> bool {
    use std::os::fd::AsRawFd;
    let Some((_, stable)) = doorbell_slot() else { return false };
    if unsafe { libc::dup3(doorbell.as_raw_fd(), stable, libc::O_CLOEXEC) } < 0 {
        return false;
    }
    drop(doorbell);
    CTL.store(page as *const CtlPage as *mut CtlPage, Ordering::Release);
    true
}

/// Retire the published connection (bg thread). The page stays mapped; the doorbell number now
/// refers to the dummy eventfd.
pub fn clear_ctl() {
    CTL.store(ptr::null_mut(), Ordering::Release);
    set_ring_gen(0, 0);
    let (d, s) = (DUMMY_DOOR.load(Ordering::Acquire), DOORBELL.load(Ordering::Acquire));
    if d >= 0 && s >= 0 {
        unsafe { libc::dup3(d, s, libc::O_CLOEXEC) };
    }
}

/// The ring the daemon knows (`gen` 0 = none).
pub fn set_ring_gen(gen: u32, swapchain: VkSwapchainKHR) {
    RING_SC.store(if gen == 0 { 0 } else { swapchain }, Ordering::Release);
    RING_GEN.store(gen, Ordering::Release);
}

fn ring_doorbell() {
    let fd = DOORBELL.load(Ordering::Acquire);
    if fd >= 0 {
        nfua_capture_proto::sock::ring(fd);
    }
}

/// Queue family the target swapchain was last presented from (`None` until seen).
pub fn observed_family(swapchain: VkSwapchainKHR) -> Option<u32> {
    let qf = OBSERVED_QF.load(Ordering::Acquire);
    (swapchain != 0 && OBSERVED_SC.load(Ordering::Acquire) == swapchain && qf != u32::MAX).then_some(qf)
}

fn note_present_family(swapchain: VkSwapchainKHR, qf: u32) {
    if observed_family(swapchain) != Some(qf) {
        OBSERVED_QF.store(qf, Ordering::Release);
        OBSERVED_SC.store(swapchain, Ordering::Release);
        crate::recorder::wake_bg();
    }
}

/// What one present has to do for capture, decided from atomics only (no lock).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Due {
    /// Copy this frame (`pts` = on the CFR grid; `shot` = a screenshot was asked for).
    Frame { pts: Option<u64>, shot: bool },
    /// The target swapchain presents but its queue family is not known yet: note it.
    Observe,
}

/// Present thread, before any lock: is there capture work for this present? Advances the CFR
/// grid only for the ring's own swapchain.
///
/// # Safety
/// `pi` must be a valid present info.
#[inline]
pub unsafe fn precheck(page: &CtlPage, pi: &VkPresentInfoKHR, work: u32, now: u64) -> Option<Due> {
    if pi.swapchainCount != 1 || pi.pSwapchains.is_null() || pi.pImageIndices.is_null() {
        return None;
    }
    let sc = *pi.pSwapchains;
    decide_due(sc, RING_SC.load(Ordering::Acquire), TARGET_SC.load(Ordering::Relaxed), OBSERVED_SC.load(Ordering::Relaxed), work, || page.cfr_due(now))
}

/// [`precheck`] on plain values (pure; `cfr` advances the grid and is only called for the
/// ring's own swapchain with capture armed).
pub fn decide_due(sc: u64, ring_sc: u64, target_sc: u64, observed_sc: u64, work: u32, cfr: impl FnOnce() -> Option<u64>) -> Option<Due> {
    if sc == 0 {
        return None;
    }
    if sc == ring_sc {
        let shot = work & ctl::WORK_SHOT != 0;
        let pts = if work & ctl::WORK_CAPTURE != 0 { cfr() } else { None };
        return (pts.is_some() || shot).then_some(Due::Frame { pts, shot });
    }
    (sc == target_sc && observed_sc != sc).then_some(Due::Observe)
}

// ---------------------------------------------------------------------------------------------
// The capture target (primary swapchain) for the bg thread
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy)]
pub struct Target {
    pub device_key: usize,
    pub swapchain: VkSwapchainKHR,
    pub format: VkFormat,
    pub extent: VkExtent2D,
    pub ident: DeviceIdentity,
}

unsafe impl Send for Target {}

fn target_slot() -> &'static Mutex<Option<Target>> {
    static T: Mutex<Option<Target>> = Mutex::new(None);
    &T
}

pub fn set_target(t: Option<Target>) {
    if let Ok(mut g) = target_slot().lock() {
        *g = t;
    }
    TARGET_SC.store(t.map(|t| t.swapchain).unwrap_or(0), Ordering::Release);
    crate::recorder::wake_bg();
}

pub fn target() -> Option<Target> {
    target_slot().lock().ok().and_then(|g| *g)
}

/// Forget the target if it is `sc` (swapchain destroyed).
pub fn drop_target_if(sc: VkSwapchainKHR) {
    if let Ok(mut g) = target_slot().lock() {
        if g.is_some_and(|t| t.swapchain == sc) {
            *g = None;
            TARGET_SC.store(0, Ordering::Release);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The ring
// ---------------------------------------------------------------------------------------------

/// Layer-signalled completion (drivers that cannot export a timeline semaphore): the present
/// thread submits with a per-slot fence and flags the slot; the bg thread waits on the fence
/// and only then marks the slot READY.
pub struct FenceSync {
    pub dev: DeviceHandle,
    pub fences: Vec<VkFence>,
    /// Bit `s` = slot `s` submitted, waiting for its fence.
    pub pending: AtomicU32,
    /// Cleared (under the build lock) before the fences are destroyed.
    pub alive: AtomicBool,
    pub gen: u32,
}

unsafe impl Send for FenceSync {}
unsafe impl Sync for FenceSync {}

pub struct CaptureRing {
    pub gen: u32,
    /// `msg::SYNC_TIMELINE` or `msg::SYNC_LAYER`.
    pub sync: u32,
    pub fence_sync: Option<Arc<FenceSync>>,
    fence_used: [bool; RING_SLOTS],
    pub swapchain: VkSwapchainKHR,
    pub w: u32,
    pub h: u32,
    pub format: VkFormat,
    pub queue_family: u32,
    images: Vec<VkImage>,
    mems: Vec<VkDeviceMemory>,
    pub mem_sizes: Vec<u64>,
    pub mem_types: Vec<u32>,
    pub timeline: VkSemaphore,
    /// Last timeline value submitted.
    pub tl_last: u64,
    pool: VkCommandPool,
    /// `cmds[image * slots + slot]`.
    cmds: Vec<VkCommandBuffer>,
    /// Signalled by the capture submit for swapchain image `i`; the present (or the HUD draw)
    /// waits on it instead of the game's semaphores.
    present_sems: Vec<VkSemaphore>,
    n_images: usize,
}

unsafe impl Send for CaptureRing {}

pub const SLOT_USAGE: VkFlags = VK_IMAGE_USAGE_TRANSFER_DST_BIT | VK_IMAGE_USAGE_TRANSFER_SRC_BIT | VK_IMAGE_USAGE_SAMPLED_BIT;

fn find_type(mp: &VkPhysicalDeviceMemoryProperties, bits: u32, want: VkFlags) -> Option<u32> {
    (0..mp.memoryTypeCount)
        .find(|&i| bits & (1 << i) != 0 && mp.memoryTypes[i as usize].propertyFlags & want == want)
        .or_else(|| (0..mp.memoryTypeCount).find(|&i| bits & (1 << i) != 0))
}

/// The fds to send with `RING_CREATED`: one per slot memory, then the timeline semaphore.
pub struct RingFds(pub Vec<OwnedFd>);

impl CaptureRing {
    /// Allocate and record a ring for `t` (bg thread; no layer lock held).
    ///
    /// # Safety
    /// `h` must be the live device of `t.swapchain`; `sc_images` its images.
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn create(
        h: &DeviceHandle,
        mp: &VkPhysicalDeviceMemoryProperties,
        set_loader_data: Option<PFN_vkSetDeviceLoaderData>,
        queries: &CaptureQueries,
        t: &Target,
        queue_family: u32,
        sc_images: &[VkImage],
        gen: u32,
    ) -> Result<(CaptureRing, RingFds), &'static str> {
        let vt = &h.vt;
        let dev = h.dev;
        // Ask before creating: an exportable image of exactly this format and usage, and an
        // exportable timeline (else the layer signals completion itself).
        if !image_exportable(queries, unorm_of(t.format), SLOT_USAGE) {
            return Err("this format cannot be exported");
        }
        let export_timeline = timeline_exportable(queries);
        let (Some(create_img), Some(req), Some(alloc), Some(bind), Some(get_fd), Some(create_sem), Some(get_sem_fd)) = (
            vt.create_image,
            vt.get_image_mem_req,
            vt.allocate_memory,
            vt.bind_image_mem,
            vt.get_memory_fd,
            vt.create_semaphore,
            vt.get_semaphore_fd,
        ) else {
            return Err("missing device functions");
        };
        let (Some(create_pool), Some(alloc_cbs), Some(begin), Some(end), Some(barrier), Some(copy)) =
            (vt.create_cmd_pool, vt.alloc_cmd_bufs, vt.begin_cmd_buf, vt.end_cmd_buf, vt.cmd_pipeline_barrier, vt.cmd_copy_image)
        else {
            return Err("missing command functions");
        };
        let mut ring = CaptureRing {
            gen,
            sync: nfua_capture_proto::msg::SYNC_TIMELINE,
            fence_sync: None,
            fence_used: [false; RING_SLOTS],
            swapchain: t.swapchain,
            w: t.extent.width,
            h: t.extent.height,
            format: unorm_of(t.format),
            queue_family,
            images: Vec::new(),
            mems: Vec::new(),
            mem_sizes: Vec::new(),
            mem_types: Vec::new(),
            timeline: 0,
            tl_last: 0,
            pool: 0,
            cmds: Vec::new(),
            present_sems: Vec::new(),
            n_images: sc_images.len(),
        };
        let mut fds = Vec::new();
        let fail = |ring: CaptureRing, why: &'static str| -> Result<(CaptureRing, RingFds), &'static str> {
            ring.destroy_now(h);
            Err(why)
        };
        for _ in 0..RING_SLOTS {
            let ext = VkExternalMemoryImageCreateInfo {
                sType: VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO,
                pNext: ptr::null(),
                handleTypes: VK_EXTERNAL_HANDLE_TYPE_OPAQUE_FD_BIT,
            };
            let ci = VkImageCreateInfo {
                sType: VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO,
                pNext: &ext as *const _ as *const c_void,
                flags: 0,
                imageType: VK_IMAGE_TYPE_2D,
                format: ring.format,
                extent: VkExtent3D { width: ring.w, height: ring.h, depth: 1 },
                mipLevels: 1,
                arrayLayers: 1,
                samples: 1,
                tiling: VK_IMAGE_TILING_OPTIMAL,
                usage: SLOT_USAGE,
                sharingMode: VK_SHARING_MODE_EXCLUSIVE,
                queueFamilyIndexCount: 0,
                pQueueFamilyIndices: ptr::null(),
                initialLayout: VK_IMAGE_LAYOUT_UNDEFINED,
            };
            let mut img: VkImage = 0;
            if create_img(dev, &ci, ptr::null(), &mut img) != VK_SUCCESS {
                return fail(ring, "slot image");
            }
            ring.images.push(img);
            let mut r = VkMemoryRequirements::default();
            req(dev, img, &mut r);
            let Some(ty) = find_type(mp, r.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT) else {
                return fail(ring, "no memory type");
            };
            let ded = VkMemoryDedicatedAllocateInfo { sType: VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO, pNext: ptr::null(), image: img, buffer: 0 };
            let exp = VkExportMemoryAllocateInfo {
                sType: VK_STRUCTURE_TYPE_EXPORT_MEMORY_ALLOCATE_INFO,
                pNext: &ded as *const _ as *const c_void,
                handleTypes: VK_EXTERNAL_HANDLE_TYPE_OPAQUE_FD_BIT,
            };
            let ai = VkMemoryAllocateInfo { sType: VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO, pNext: &exp as *const _ as *const c_void, allocationSize: r.size, memoryTypeIndex: ty };
            let mut mem: VkDeviceMemory = 0;
            if alloc(dev, &ai, ptr::null(), &mut mem) != VK_SUCCESS {
                return fail(ring, "slot memory");
            }
            ring.mems.push(mem);
            ring.mem_sizes.push(r.size);
            ring.mem_types.push(ty);
            if bind(dev, img, mem, 0) != VK_SUCCESS {
                return fail(ring, "bind slot");
            }
            let gi = VkMemoryGetFdInfoKHR { sType: VK_STRUCTURE_TYPE_MEMORY_GET_FD_INFO_KHR, pNext: ptr::null(), memory: mem, handleType: VK_EXTERNAL_HANDLE_TYPE_OPAQUE_FD_BIT };
            let mut fd: i32 = -1;
            if get_fd(dev, &gi, &mut fd) != VK_SUCCESS || fd < 0 {
                return fail(ring, "export memory");
            }
            fds.push(OwnedFd::from_raw_fd(fd));
        }
        // Timeline semaphore, exported once (only where the driver says it can be).
        let exp = VkExportSemaphoreCreateInfo { sType: VK_STRUCTURE_TYPE_EXPORT_SEMAPHORE_CREATE_INFO, pNext: ptr::null(), handleTypes: VK_EXTERNAL_HANDLE_TYPE_OPAQUE_FD_BIT };
        let ty = VkSemaphoreTypeCreateInfo { sType: VK_STRUCTURE_TYPE_SEMAPHORE_TYPE_CREATE_INFO, pNext: &exp as *const _ as *const c_void, semaphoreType: VK_SEMAPHORE_TYPE_TIMELINE, initialValue: 0 };
        let sci = VkSemaphoreCreateInfo { sType: VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO, pNext: &ty as *const _ as *const c_void, flags: 0 };
        let mut exported = false;
        if export_timeline && create_sem(dev, &sci, ptr::null(), &mut ring.timeline) == VK_SUCCESS {
            let gi = VkSemaphoreGetFdInfoKHR { sType: VK_STRUCTURE_TYPE_SEMAPHORE_GET_FD_INFO_KHR, pNext: ptr::null(), semaphore: ring.timeline, handleType: VK_EXTERNAL_HANDLE_TYPE_OPAQUE_FD_BIT };
            let mut fd: i32 = -1;
            if get_sem_fd(dev, &gi, &mut fd) == VK_SUCCESS && fd >= 0 {
                fds.push(OwnedFd::from_raw_fd(fd));
                exported = true;
            }
        }
        if !exported {
            // No exportable timeline on this driver: per-slot fences waited by our bg thread.
            if ring.timeline != 0 {
                h.destroy_semaphore(ring.timeline);
                ring.timeline = 0;
            }
            let Some(create_fence) = vt.create_fence else { return fail(ring, "fences") };
            let fci = VkFenceCreateInfo { sType: VK_STRUCTURE_TYPE_FENCE_CREATE_INFO, pNext: ptr::null(), flags: 0 };
            let mut fences = Vec::new();
            for _ in 0..RING_SLOTS {
                let mut f: VkFence = 0;
                if create_fence(dev, &fci, ptr::null(), &mut f) != VK_SUCCESS {
                    if let Some(df) = vt.destroy_fence {
                        for f in fences {
                            df(dev, f, ptr::null());
                        }
                    }
                    return fail(ring, "fences");
                }
                fences.push(f);
            }
            ring.sync = nfua_capture_proto::msg::SYNC_LAYER;
            ring.fence_sync = Some(Arc::new(FenceSync { dev: *h, fences, pending: AtomicU32::new(0), alive: AtomicBool::new(true), gen }));
        }
        // Present semaphores (binary), one per swapchain image.
        let bin = VkSemaphoreCreateInfo { sType: VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO, pNext: ptr::null(), flags: 0 };
        for _ in 0..sc_images.len() {
            let mut s: VkSemaphore = 0;
            if create_sem(dev, &bin, ptr::null(), &mut s) != VK_SUCCESS {
                return fail(ring, "present semaphore");
            }
            ring.present_sems.push(s);
        }
        // Copy command buffers.
        let pci = VkCommandPoolCreateInfo { sType: VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO, pNext: ptr::null(), flags: 0, queueFamilyIndex: ring.queue_family };
        if create_pool(dev, &pci, ptr::null(), &mut ring.pool) != VK_SUCCESS {
            return fail(ring, "command pool");
        }
        let count = sc_images.len() * RING_SLOTS;
        ring.cmds = vec![ptr::null_mut(); count];
        let cai = VkCommandBufferAllocateInfo {
            sType: VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO,
            pNext: ptr::null(),
            commandPool: ring.pool,
            level: VK_COMMAND_BUFFER_LEVEL_PRIMARY,
            commandBufferCount: count as u32,
        };
        if alloc_cbs(dev, &cai, ring.cmds.as_mut_ptr()) != VK_SUCCESS {
            ring.cmds.clear();
            return fail(ring, "command buffers");
        }
        let color = VkImageSubresourceRange { aspectMask: VK_IMAGE_ASPECT_COLOR_BIT, baseMipLevel: 0, levelCount: 1, baseArrayLayer: 0, layerCount: 1 };
        let layers = VkImageSubresourceLayers { aspectMask: VK_IMAGE_ASPECT_COLOR_BIT, mipLevel: 0, baseArrayLayer: 0, layerCount: 1 };
        for (i, &sc_img) in sc_images.iter().enumerate() {
            for s in 0..RING_SLOTS {
                let cb = ring.cmds[i * RING_SLOTS + s];
                if let Some(f) = set_loader_data {
                    if f(dev, cb) != VK_SUCCESS {
                        return fail(ring, "loader data");
                    }
                }
                let bi = VkCommandBufferBeginInfo { sType: VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO, pNext: ptr::null(), flags: 0, pInheritanceInfo: ptr::null() };
                if begin(cb, &bi) != VK_SUCCESS {
                    return fail(ring, "record");
                }
                let pre = [
                    VkImageMemoryBarrier {
                        sType: VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
                        pNext: ptr::null(),
                        srcAccessMask: 0,
                        dstAccessMask: VK_ACCESS_TRANSFER_READ_BIT,
                        oldLayout: VK_IMAGE_LAYOUT_PRESENT_SRC_KHR,
                        newLayout: VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                        srcQueueFamilyIndex: VK_QUEUE_FAMILY_IGNORED,
                        dstQueueFamilyIndex: VK_QUEUE_FAMILY_IGNORED,
                        image: sc_img,
                        subresourceRange: color,
                    },
                    // Take the slot back from the daemon (it released it to EXTERNAL after
                    // reading). Its old contents are discarded (UNDEFINED): only ownership and
                    // the layout come back, the copy below overwrites every texel.
                    VkImageMemoryBarrier {
                        sType: VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
                        pNext: ptr::null(),
                        srcAccessMask: 0,
                        dstAccessMask: VK_ACCESS_TRANSFER_WRITE_BIT,
                        oldLayout: VK_IMAGE_LAYOUT_UNDEFINED,
                        newLayout: VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                        srcQueueFamilyIndex: VK_QUEUE_FAMILY_EXTERNAL,
                        dstQueueFamilyIndex: ring.queue_family,
                        image: ring.images[s],
                        subresourceRange: color,
                    },
                ];
                barrier(cb, VK_PIPELINE_STAGE_TRANSFER_BIT, VK_PIPELINE_STAGE_TRANSFER_BIT, 0, 0, ptr::null(), 0, ptr::null(), 2, pre.as_ptr());
                let region = VkImageCopy {
                    srcSubresource: layers,
                    srcOffset: VkOffset3D::default(),
                    dstSubresource: layers,
                    dstOffset: VkOffset3D::default(),
                    extent: VkExtent3D { width: ring.w, height: ring.h, depth: 1 },
                };
                copy(cb, sc_img, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL, ring.images[s], VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL, 1, &region);
                let post = [
                    // Release the slot to the daemon's queue (another process).
                    VkImageMemoryBarrier {
                        sType: VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
                        pNext: ptr::null(),
                        srcAccessMask: VK_ACCESS_TRANSFER_WRITE_BIT,
                        dstAccessMask: 0,
                        oldLayout: VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                        newLayout: VK_IMAGE_LAYOUT_GENERAL,
                        srcQueueFamilyIndex: ring.queue_family,
                        dstQueueFamilyIndex: VK_QUEUE_FAMILY_EXTERNAL,
                        image: ring.images[s],
                        subresourceRange: color,
                    },
                    VkImageMemoryBarrier {
                        sType: VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
                        pNext: ptr::null(),
                        srcAccessMask: 0,
                        dstAccessMask: 0,
                        oldLayout: VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                        newLayout: VK_IMAGE_LAYOUT_PRESENT_SRC_KHR,
                        srcQueueFamilyIndex: VK_QUEUE_FAMILY_IGNORED,
                        dstQueueFamilyIndex: VK_QUEUE_FAMILY_IGNORED,
                        image: sc_img,
                        subresourceRange: color,
                    },
                ];
                barrier(cb, VK_PIPELINE_STAGE_TRANSFER_BIT, VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT, 0, 0, ptr::null(), 0, ptr::null(), 2, post.as_ptr());
                if end(cb) != VK_SUCCESS {
                    return fail(ring, "record");
                }
            }
        }
        Ok((ring, RingFds(fds)))
    }

    /// Wait (CPU) until every copy this ring submitted is done, for at most `total_ns`.
    /// `false` = still running after that (or the driver keeps failing the wait). A wait that
    /// fails at once backs off instead of spinning.
    ///
    /// # Safety
    /// `h` must be the ring's device.
    pub unsafe fn wait_idle(&self, h: &DeviceHandle, total_ns: u64) -> bool {
        let used: Vec<VkFence> = match self.fence_sync.as_ref() {
            Some(fs) => fs.fences.iter().zip(self.fence_used.iter()).filter(|(_, &u)| u).map(|(&f, _)| f).collect(),
            None => Vec::new(),
        };
        if self.fence_sync.is_some() && used.is_empty() || self.fence_sync.is_none() && (self.tl_last == 0 || self.timeline == 0) {
            return true;
        }
        let step = WAIT_TIMEOUT_NS.min(total_ns.max(1));
        crate::overlay::wait_until(total_ns, || {
            if self.fence_sync.is_some() {
                let Some(wait) = h.vt.wait_for_fences else { return VK_ERROR_INITIALIZATION_FAILED };
                wait(h.dev, used.len() as u32, used.as_ptr(), VK_TRUE, step)
            } else {
                let Some(wait) = h.vt.wait_semaphores else { return VK_ERROR_INITIALIZATION_FAILED };
                let wi = VkSemaphoreWaitInfo {
                    sType: VK_STRUCTURE_TYPE_SEMAPHORE_WAIT_INFO,
                    pNext: ptr::null(),
                    flags: 0,
                    semaphoreCount: 1,
                    pSemaphores: &self.timeline,
                    pValues: &self.tl_last,
                };
                wait(h.dev, &wi, step)
            }
        })
    }

    /// Destroy everything (caller guarantees GPU completion). Exported memory stays alive in
    /// the daemon until it closes its import: freeing here is always safe for the daemon.
    ///
    /// # Safety
    /// `h` must be the ring's device and no submission of the ring may be pending.
    pub unsafe fn destroy_now(self, h: &DeviceHandle) {
        let vt = &h.vt;
        if self.pool != 0 {
            if !self.cmds.is_empty() {
                if let Some(f) = vt.free_cmd_bufs {
                    f(h.dev, self.pool, self.cmds.len() as u32, self.cmds.as_ptr());
                }
            }
            if let Some(f) = vt.destroy_cmd_pool {
                f(h.dev, self.pool, ptr::null());
            }
        }
        for s in self.present_sems.iter().copied().chain(std::iter::once(self.timeline)) {
            h.destroy_semaphore(s);
        }
        if let Some(fs) = self.fence_sync.as_ref() {
            fs.alive.store(false, Ordering::Release);
            if let Some(df) = vt.destroy_fence {
                for &f in &fs.fences {
                    df(h.dev, f, ptr::null());
                }
            }
        }
        for &img in &self.images {
            if let Some(f) = vt.destroy_image {
                f(h.dev, img, ptr::null());
            }
        }
        for &m in &self.mems {
            if let Some(f) = vt.free_memory {
                f(h.dev, m, ptr::null());
            }
        }
    }

    /// Retire: wait (up to `total_ns`) for our own copies, then free everything except the
    /// present semaphores, which are returned: the WSI may still wait on them after our copy
    /// completed (VUID-vkDestroySemaphore-semaphore-05149), so the caller retains them on the
    /// swapchain's surface until later presents prove them free. A ring still busy after the
    /// wait is left to the driver's device teardown (`None`), never freed under the GPU.
    ///
    /// # Safety
    /// As [`Self::destroy_now`], minus the completion guarantee. Call with the build lock held
    /// (the bg thread may be waiting on this ring's fences under it).
    pub unsafe fn retire(mut self, h: &DeviceHandle, total_ns: u64) -> Option<Vec<VkSemaphore>> {
        if !self.wait_idle(h, total_ns) {
            if let Some(fs) = self.fence_sync.as_ref() {
                // Never again touched by the bg thread (its fences outlive us in the driver).
                fs.alive.store(false, Ordering::Release);
            }
            eprintln!("nfua-hud: capture copies still running, ring left to device teardown");
            std::mem::forget(self);
            return None;
        }
        let sems = std::mem::take(&mut self.present_sems);
        self.destroy_now(h);
        Some(sems)
    }
}

/// Outcome of the capture step of one present.
pub struct Submitted {
    /// The present must wait on this instead of the game's semaphores.
    pub sem: VkSemaphore,
}

/// Present thread: copy this frame into a free slot. `due` comes from [`precheck`]. Never waits.
///
/// # Safety
/// Called from `vkQueuePresentKHR` with the game's queue (externally synchronised by the game)
/// and the device lock held.
#[allow(clippy::too_many_arguments)]
pub unsafe fn capture_before_present(
    h: &DeviceHandle,
    dc: &mut DeviceCapture,
    queue: VkQueue,
    queue_family: u32,
    pi: &VkPresentInfoKHR,
    due: Due,
    page: &CtlPage,
    now: u64,
) -> Option<Submitted> {
    if pi.swapchainCount != 1 || pi.pSwapchains.is_null() || pi.pImageIndices.is_null() {
        return None;
    }
    let sc = *pi.pSwapchains;
    let (pts, shot) = match due {
        Due::Observe => {
            note_present_family(sc, queue_family);
            return None;
        }
        Due::Frame { pts, shot } => (pts, shot),
    };
    let ring = dc.ring.as_mut()?;
    if sc != ring.swapchain {
        return None;
    }
    if queue_family != ring.queue_family {
        // The game presents from another family now: the bg thread rebuilds the ring for it.
        note_present_family(sc, queue_family);
        return None;
    }
    let img = *pi.pImageIndices as usize;
    if img >= ring.n_images {
        return None;
    }
    let gen = ring.gen;
    if RING_GEN.load(Ordering::Acquire) != gen {
        return None;
    }
    let Some(slot) = page.claim_free(gen, RING_SLOTS) else {
        page.stats.dropped_no_slot.fetch_add(1, Ordering::Relaxed);
        return None;
    };
    let submit = h.vt.queue_submit?;
    let v = ring.tl_last + 1;
    let wait_count = pi.waitSemaphoreCount as usize;
    let stages = [VK_PIPELINE_STAGE_TRANSFER_BIT; 16];
    if wait_count > stages.len() {
        page.abort(slot, gen);
        return None;
    }
    let fence_mode = ring.fence_sync.clone();
    let mut fence: VkFence = 0;
    if let Some(fs) = fence_mode.as_ref() {
        fence = fs.fences[slot];
        if ring.fence_used[slot] {
            // The slot is FREE again only after our bg thread saw this fence signalled.
            if let Some(reset) = h.vt.reset_fences {
                reset(h.dev, 1, &fence);
            }
        }
    }
    let signals = [ring.present_sems[img], ring.timeline];
    let values = [0u64, v];
    let tsi = VkTimelineSemaphoreSubmitInfo {
        sType: VK_STRUCTURE_TYPE_TIMELINE_SEMAPHORE_SUBMIT_INFO,
        pNext: ptr::null(),
        waitSemaphoreValueCount: 0,
        pWaitSemaphoreValues: ptr::null(),
        signalSemaphoreValueCount: 2,
        pSignalSemaphoreValues: values.as_ptr(),
    };
    let cb = ring.cmds[img * RING_SLOTS + slot];
    let timeline = fence_mode.is_none();
    let si = VkSubmitInfo {
        sType: VK_STRUCTURE_TYPE_SUBMIT_INFO,
        pNext: if timeline { &tsi as *const _ as *const c_void } else { ptr::null() },
        waitSemaphoreCount: pi.waitSemaphoreCount,
        pWaitSemaphores: if wait_count > 0 { pi.pWaitSemaphores } else { ptr::null() },
        pWaitDstStageMask: stages.as_ptr(),
        commandBufferCount: 1,
        pCommandBuffers: &cb,
        signalSemaphoreCount: if timeline { 2 } else { 1 },
        pSignalSemaphores: signals.as_ptr(),
    };
    if submit(queue, 1, &si, fence) != VK_SUCCESS {
        page.abort(slot, gen);
        page.stats.dropped_submit.fetch_add(1, Ordering::Relaxed);
        return None;
    }
    ring.tl_last = v;
    let mut flags = 0;
    if pts.is_some() {
        flags |= ctl::SLOT_FLAG_ENCODE;
    }
    if shot {
        flags |= ctl::SLOT_FLAG_SHOT;
        page.present_work.fetch_and(!ctl::WORK_SHOT, Ordering::AcqRel);
    }
    // `v` orders the frames in both sync modes (the daemon takes the lowest first).
    let desc = ReadySlot { tl_value: v, pts_ns: pts.unwrap_or(now), w: ring.w, h: ring.h, flags };
    page.stats.captured.fetch_add(1, Ordering::Relaxed);
    match fence_mode {
        None => {
            page.publish(slot, gen, &desc);
            ring_doorbell();
        }
        Some(fs) => {
            ring.fence_used[slot] = true;
            page.fill(slot, &desc);
            fs.pending.fetch_or(1 << slot, Ordering::AcqRel);
            crate::recorder::wake_bg();
        }
    }
    Some(Submitted { sem: ring.present_sems[img] })
}

/// bg thread: slots whose fences signalled become READY (layer-signalled rings only).
/// Returns `true` while some slot is still pending (poll again soon).
pub fn complete_fenced(fs: &FenceSync) -> bool {
    let Some(page) = ctl() else { return false };
    let Some(wait) = fs.dev.vt.wait_for_fences else { return false };
    let mut bits = fs.pending.load(Ordering::Acquire);
    while bits != 0 {
        let s = bits.trailing_zeros() as usize;
        bits &= bits - 1;
        if !fs.alive.load(Ordering::Acquire) {
            return false;
        }
        // Short waits: a fence that never signals must not park the bg thread (it is polled again).
        let r = unsafe { wait(fs.dev.dev, 1, &fs.fences[s], VK_TRUE, 2_000_000) };
        if r == VK_SUCCESS || r == VK_ERROR_DEVICE_LOST {
            fs.pending.fetch_and(!(1 << s), Ordering::AcqRel);
            page.mark_ready(s, fs.gen);
            ring_doorbell();
        }
    }
    fs.pending.load(Ordering::Acquire) != 0
}

/// Raw fd numbers of `fds` (sending borrows them).
pub fn raw_fds(fds: &RingFds) -> Vec<i32> {
    use std::os::fd::AsRawFd;
    fds.0.iter().map(|f| f.as_raw_fd()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vulkan12_prefix_matches_the_real_layout() {
        assert_eq!(std::mem::offset_of!(VkPhysicalDeviceVulkan12FeaturesHead, timelineSemaphore), 164);
        assert_eq!(std::mem::offset_of!(VkPhysicalDeviceTimelineSemaphoreFeatures, timelineSemaphore), 16);
        assert_eq!(std::mem::size_of::<VkPhysicalDeviceIDProperties>(), 64);
        assert_eq!(std::mem::size_of::<VkImageCopy>(), 68);
    }

    #[test]
    fn timeline_scan_reads_both_feature_structs() {
        let mut t = VkPhysicalDeviceTimelineSemaphoreFeatures { sType: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_TIMELINE_SEMAPHORE_FEATURES, pNext: ptr::null_mut(), timelineSemaphore: 1 };
        assert_eq!(unsafe { scan_timeline(&t as *const _ as *const c_void) }, TimelineInChain::Enabled);
        t.timelineSemaphore = 0;
        assert_eq!(unsafe { scan_timeline(&t as *const _ as *const c_void) }, TimelineInChain::Disabled);
        let v12 = VkPhysicalDeviceVulkan12FeaturesHead { sType: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_2_FEATURES, pNext: ptr::null_mut(), before: [0; 37], timelineSemaphore: 1 };
        let other = VkBaseInStructure { sType: 1_000_999_999, pNext: &v12 as *const _ as *const VkBaseInStructure };
        assert_eq!(unsafe { scan_timeline(&other as *const _ as *const c_void) }, TimelineInChain::Enabled);
        assert_eq!(unsafe { scan_timeline(ptr::null()) }, TimelineInChain::Absent);
    }

    #[test]
    fn only_missing_supported_extensions_are_added() {
        let sup = [c"VK_KHR_swapchain", c"VK_KHR_external_memory_fd", c"VK_KHR_external_semaphore_fd", c"VK_KHR_external_memory"];
        let en = [c"VK_KHR_swapchain", c"VK_KHR_external_memory"];
        let add = missing_exts(&en, &sup, &WANT_EXTS).unwrap();
        assert_eq!(add, vec![c"VK_KHR_external_memory_fd", c"VK_KHR_external_semaphore_fd"]);
        assert!(missing_exts(&en, &[c"VK_KHR_swapchain"], &WANT_EXTS).is_none(), "no fd export: capture off");
    }

    #[test]
    fn an_overlong_chain_is_unknown_never_absent() {
        // 129 foreign structs: past the walk limit, so the timeline struct could hide further down.
        let mut nodes: Vec<VkBaseInStructure> = (0..129).map(|_| VkBaseInStructure { sType: 1_000_999_999, pNext: ptr::null() }).collect();
        for i in 0..nodes.len() - 1 {
            nodes[i].pNext = &nodes[i + 1] as *const VkBaseInStructure;
        }
        assert_eq!(unsafe { scan_timeline(&nodes[0] as *const _ as *const c_void) }, TimelineInChain::Unknown);
        nodes[127].pNext = ptr::null();
        assert_eq!(unsafe { scan_timeline(&nodes[0] as *const _ as *const c_void) }, TimelineInChain::Absent, "128 is still walked");
    }

    #[test]
    fn present_precheck_takes_the_lock_only_when_there_is_work() {
        let cap = ctl::WORK_CAPTURE;
        let never = || -> Option<u64> { panic!("grid advanced for a foreign swapchain") };
        // Not the ring's swapchain, not the target: nothing, and the CFR grid is untouched.
        assert_eq!(decide_due(7, 5, 9, 0, cap, never), None);
        // The ring's swapchain between two grid ticks: no lock.
        assert_eq!(decide_due(5, 5, 5, 5, cap, || None), None);
        // On a tick: copy it.
        assert_eq!(decide_due(5, 5, 5, 5, cap, || Some(42)), Some(Due::Frame { pts: Some(42), shot: false }));
        // A screenshot is taken off the grid.
        assert_eq!(decide_due(5, 5, 5, 5, ctl::WORK_SHOT, never), Some(Due::Frame { pts: None, shot: true }));
        // The target before its family is known: observe once, then never again.
        assert_eq!(decide_due(9, 0, 9, 0, cap, never), Some(Due::Observe));
        assert_eq!(decide_due(9, 0, 9, 9, cap, never), None);
        assert_eq!(decide_due(0, 0, 0, 0, cap, never), None, "null swapchain");
    }

    #[test]
    fn srgb_slots_store_raw_bytes() {
        assert_eq!(unorm_of(50), 44);
        assert_eq!(unorm_of(43), 37);
        assert_eq!(unorm_of(64), 64);
    }
}
