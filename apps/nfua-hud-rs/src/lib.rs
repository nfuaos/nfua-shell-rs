//! NFUA OS Vulkan telemetry & 1-bit HUD layer (`VK_LAYER_NFUA_hud`).
//!
//! Architecture:
//! - Zero X11 / XNVCtrl / Wayland / FreeType runtime dependencies (`ldd` links ONLY `libc` + `libgcc_s`).
//! - Hidden HUD (default): the present hook takes no lock and does no GPU work; a few atomics
//!   per frame feed the lock-free frame rings ([`frames`]).
//! - Visible HUD: crisp 1-bit hard-pixel Liberation Sans Bold bitmap HUD with
//!   sharp 90° corners and live crisp zoom, rasterized on a background thread pinned off the
//!   game's CCD and handed to the GPU through mapped staging rings ([`upload`]): the present
//!   thread records one copy + one 4-vertex draw restricted to the HUD rectangle.
//! - Live VSync override (`auto|off|mailbox|on|adaptive`) applied at swapchain creation, with a
//!   single-shot `VK_ERROR_OUT_OF_DATE_KHR` only when the swapchain's mode would really change.

pub mod capture;
pub mod capture_client;
pub mod config;
pub mod font_atlas;
pub mod font_atlas_a8;
pub mod font_atlas_zoom;
pub mod frames;
pub mod hud_draw;
pub mod menu_draw;
pub mod ipc;
pub mod overlay;
pub mod recorder;
pub mod shaders;
pub mod telemetry;
pub mod upload;
pub mod vk_abi;

use std::collections::HashMap;
use std::ffi::CStr;
use std::os::raw::{c_char, c_void};
use std::ptr;
use std::sync::atomic::{AtomicPtr, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use overlay::{DeviceVTable, OverlayDevice};
use recorder::ApiKind;
use vk_abi::*;

/// `<crate version>-<git short sha>` of this build (set by `build.rs`, no paths).
pub const BUILD_ID: &str = env!("NFUA_HUD_BUILD");

/// Greppable marker so install scripts can verify the exact build inside the `.so`.
#[used]
static BUILD_MARK: &str = concat!("NFUA_HUD_BUILD=", env!("NFUA_HUD_BUILD"), "\0");

/// `NFUA_HUD_DEBUG=1`: log swapchain present-mode decisions to stderr (never on the present path).
/// In-game capture is on unless `NFUA_HUD_CAPTURE=0`.
fn capture_wanted() -> bool {
    std::env::var("NFUA_HUD_CAPTURE").map(|v| v.trim() != "0").unwrap_or(true)
}

pub(crate) fn debug_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("NFUA_HUD_DEBUG").ok().as_deref() == Some("1"))
}

/// Pick the present mode for a new swapchain: the override if the surface supports it,
/// otherwise the game's own choice.
pub fn choose_present_mode(app_mode: i32, want: Option<i32>, supported: &[i32]) -> i32 {
    match want {
        Some(m) if supported.contains(&m) => m,
        _ => app_mode,
    }
}

#[derive(Clone, Copy)]
struct InstanceDispatch {
    next_gipa: PFN_vkGetInstanceProcAddr,
    next_destroy_instance: Option<PFN_vkDestroyInstance>,
    get_phys_mem_props: Option<PFN_vkGetPhysicalDeviceMemoryProperties>,
    get_phys_qf_props: Option<PFN_vkGetPhysicalDeviceQueueFamilyProperties>,
    get_surface_present_modes: Option<PFN_vkGetPhysicalDeviceSurfacePresentModesKHR>,
    get_surface_caps: Option<PFN_vkGetPhysicalDeviceSurfaceCapabilitiesKHR>,
    enum_dev_exts: Option<PFN_vkEnumerateDeviceExtensionProperties>,
    get_props2: Option<PFN_vkGetPhysicalDeviceProperties2>,
    get_features2: Option<PFN_vkGetPhysicalDeviceFeatures2>,
    get_image_format2: Option<PFN_vkGetPhysicalDeviceImageFormatProperties2>,
    get_ext_semaphore: Option<PFN_vkGetPhysicalDeviceExternalSemaphoreProperties>,
    api: ApiKind,
}

#[derive(Clone, Copy)]
struct DeviceDispatch {
    next_gdpa: PFN_vkGetDeviceProcAddr,
    next_destroy_device: Option<PFN_vkDestroyDevice>,
    next_queue_present: Option<PFN_vkQueuePresentKHR>,
    next_get_device_queue: Option<PFN_vkGetDeviceQueue>,
    next_get_device_queue2: Option<PFN_vkGetDeviceQueue2>,
    next_create_swapchain: Option<PFN_vkCreateSwapchainKHR>,
    next_destroy_swapchain: Option<PFN_vkDestroySwapchainKHR>,
    /// `VkPhysicalDevice` as an address (raw pointers are not `Send`).
    physical_device: usize,
    get_surface_present_modes: Option<PFN_vkGetPhysicalDeviceSurfacePresentModesKHR>,
    get_surface_caps: Option<PFN_vkGetPhysicalDeviceSurfaceCapabilitiesKHR>,
    get_image_format2: Option<PFN_vkGetPhysicalDeviceImageFormatProperties2>,
    api: ApiKind,
}

/// Everything the layer keeps per `VkDevice`. Shared by `Arc`; the present path reaches it
/// through the lock-free fast table and locks only this device's own overlay mutex, and only
/// while the HUD is visible.
struct DeviceRec {
    disp: DeviceDispatch,
    overlay: Option<Mutex<OverlayDevice>>,
    /// Presents on this device (ages retained WSI semaphores).
    presents: AtomicU64,
}

const FAST_SLOTS: usize = 64;
static FAST_KEYS: [AtomicUsize; FAST_SLOTS] = [const { AtomicUsize::new(0) }; FAST_SLOTS];
static FAST_RECS: [AtomicPtr<DeviceRec>; FAST_SLOTS] = [const { AtomicPtr::new(ptr::null_mut()) }; FAST_SLOTS];

fn instance_map() -> &'static Mutex<HashMap<usize, InstanceDispatch>> {
    static MAP: OnceLock<Mutex<HashMap<usize, InstanceDispatch>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Owner of every `DeviceRec` (the fast table only borrows the pointers it holds).
fn device_map() -> &'static Mutex<HashMap<usize, Arc<DeviceRec>>> {
    static MAP: OnceLock<Mutex<HashMap<usize, Arc<DeviceRec>>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Run `f` on the overlay state of device `key` (bg thread: capture ring management).
pub(crate) fn with_overlay<R>(key: usize, f: impl FnOnce(&mut OverlayDevice) -> R) -> Option<R> {
    let rec = device_map().lock().ok()?.get(&key).cloned()?;
    let m = rec.overlay.as_ref()?;
    let mut ov = m.lock().ok()?;
    Some(f(&mut ov))
}

fn insert_device(key: usize, rec: Arc<DeviceRec>) {
    if key == 0 {
        return;
    }
    let raw = Arc::as_ptr(&rec) as *mut DeviceRec;
    if let Ok(mut m) = device_map().lock() {
        m.insert(key, rec);
    }
    for i in 0..FAST_SLOTS {
        if FAST_KEYS[i].load(Ordering::Acquire) == key {
            FAST_RECS[i].store(raw, Ordering::Release);
            return;
        }
    }
    for i in 0..FAST_SLOTS {
        if FAST_RECS[i]
            .compare_exchange(ptr::null_mut(), raw, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            FAST_KEYS[i].store(key, Ordering::Release);
            return;
        }
    }
}

fn remove_device(key: usize) -> Option<Arc<DeviceRec>> {
    for i in 0..FAST_SLOTS {
        if FAST_KEYS[i].load(Ordering::Acquire) == key {
            FAST_KEYS[i].store(0, Ordering::Release);
            FAST_RECS[i].store(ptr::null_mut(), Ordering::Release);
            break;
        }
    }
    device_map().lock().ok().and_then(|mut m| m.remove(&key))
}

/// Run `f` on the device record. Lock-free for the first 64 live devices; the record cannot
/// go away meanwhile because Vulkan forbids using a device concurrently with `vkDestroyDevice`.
#[inline]
fn with_device<R>(key: usize, f: impl FnOnce(&DeviceRec) -> R) -> Option<R> {
    if key == 0 {
        return None;
    }
    for i in 0..FAST_SLOTS {
        if FAST_KEYS[i].load(Ordering::Acquire) == key {
            let p = FAST_RECS[i].load(Ordering::Acquire);
            if !p.is_null() {
                return Some(f(unsafe { &*p }));
            }
        }
    }
    let rec = device_map().lock().ok()?.get(&key).cloned()?;
    Some(f(&rec))
}

unsafe fn find_instance_link_info(
    p_create_info: *const VkInstanceCreateInfo,
) -> *mut VkLayerInstanceCreateInfo {
    let mut cur = (*p_create_info).pNext as *mut VkLayerInstanceCreateInfo;
    while !cur.is_null() {
        if (*cur).sType == VK_STRUCTURE_TYPE_LOADER_INSTANCE_CREATE_INFO
            && (*cur).function == VK_LAYER_LINK_INFO
        {
            return cur;
        }
        cur = (*cur).pNext as *mut VkLayerInstanceCreateInfo;
    }
    ptr::null_mut()
}

unsafe fn find_device_chain_info(
    p_create_info: *const VkDeviceCreateInfo,
    func: u32,
) -> *mut VkLayerDeviceCreateInfo {
    let mut cur = (*p_create_info).pNext as *mut VkLayerDeviceCreateInfo;
    while !cur.is_null() {
        if (*cur).sType == VK_STRUCTURE_TYPE_LOADER_DEVICE_CREATE_INFO && (*cur).function == func {
            return cur;
        }
        cur = (*cur).pNext as *mut VkLayerDeviceCreateInfo;
    }
    ptr::null_mut()
}

/// `VkApplicationInfo.pEngineName` of an instance create info.
unsafe fn engine_name(ci: *const VkInstanceCreateInfo) -> Option<String> {
    let ai = (*ci).pApplicationInfo as *const VkApplicationInfo;
    if ai.is_null() || (*ai).sType != VK_STRUCTURE_TYPE_APPLICATION_INFO || (*ai).pEngineName.is_null() {
        return None;
    }
    Some(CStr::from_ptr((*ai).pEngineName).to_string_lossy().into_owned())
}

unsafe extern "C" fn hooked_create_instance(
    p_create_info: *const VkInstanceCreateInfo,
    p_allocator: *const c_void,
    p_instance: *mut VkInstance,
) -> VkResult {
    if p_create_info.is_null() || p_instance.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let chain_info = find_instance_link_info(p_create_info);
    if chain_info.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let layer_info = (*chain_info).u.pLayerInfo;
    if layer_info.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let Some(next_gipa) = (*layer_info).pfnNextGetInstanceProcAddr else {
        return VK_ERROR_INITIALIZATION_FAILED;
    };
    let next_link = (*layer_info).pNext;
    (*chain_info).u.pLayerInfo = next_link;

    let Some(create_fn) = next_gipa(ptr::null_mut(), c"vkCreateInstance".as_ptr()) else {
        return VK_ERROR_INITIALIZATION_FAILED;
    };
    let next_create: PFN_vkCreateInstance = std::mem::transmute(create_fn);
    let res = next_create(p_create_info, p_allocator, p_instance);
    if res != VK_SUCCESS {
        return res;
    }

    let inst = *p_instance;
    macro_rules! load {
        ($name:literal) => {
            next_gipa(inst, concat!($name, "\0").as_ptr() as *const c_char).map(|f| std::mem::transmute(f))
        };
    }
    let api = recorder::classify_engine(engine_name(p_create_info).as_deref());
    let disp = InstanceDispatch {
        next_gipa,
        next_destroy_instance: load!("vkDestroyInstance"),
        get_phys_mem_props: load!("vkGetPhysicalDeviceMemoryProperties"),
        get_phys_qf_props: load!("vkGetPhysicalDeviceQueueFamilyProperties"),
        // NULL when VK_KHR_surface is not enabled: the VSync override then simply stays off.
        get_surface_present_modes: load!("vkGetPhysicalDeviceSurfacePresentModesKHR"),
        get_surface_caps: load!("vkGetPhysicalDeviceSurfaceCapabilitiesKHR"),
        enum_dev_exts: load!("vkEnumerateDeviceExtensionProperties"),
        get_props2: load!("vkGetPhysicalDeviceProperties2").or(load!("vkGetPhysicalDeviceProperties2KHR")),
        get_features2: load!("vkGetPhysicalDeviceFeatures2").or(load!("vkGetPhysicalDeviceFeatures2KHR")),
        get_image_format2: load!("vkGetPhysicalDeviceImageFormatProperties2").or(load!("vkGetPhysicalDeviceImageFormatProperties2KHR")),
        get_ext_semaphore: load!("vkGetPhysicalDeviceExternalSemaphoreProperties").or(load!("vkGetPhysicalDeviceExternalSemaphorePropertiesKHR")),
        api,
    };
    if let Ok(mut map) = instance_map().lock() {
        map.insert(dispatch_key(inst), disp);
    }
    VK_SUCCESS
}

unsafe extern "C" fn hooked_destroy_instance(instance: VkInstance, p_allocator: *const c_void) {
    if instance.is_null() {
        return;
    }
    let key = dispatch_key(instance);
    let disp = instance_map().lock().ok().and_then(|mut m| m.remove(&key));
    if let Some(d) = disp {
        if let Some(destroy_fn) = d.next_destroy_instance {
            destroy_fn(instance, p_allocator);
        }
    }
}

unsafe extern "C" fn hooked_create_device(
    physical_device: VkPhysicalDevice,
    p_create_info: *const VkDeviceCreateInfo,
    p_allocator: *const c_void,
    p_device: *mut VkDevice,
) -> VkResult {
    if p_create_info.is_null() || p_device.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let chain_info = find_device_chain_info(p_create_info, VK_LAYER_LINK_INFO);
    if chain_info.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let layer_info = (*chain_info).u.pLayerInfo;
    if layer_info.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let Some(next_gipa) = (*layer_info).pfnNextGetInstanceProcAddr else {
        return VK_ERROR_INITIALIZATION_FAILED;
    };
    let Some(next_gdpa) = (*layer_info).pfnNextGetDeviceProcAddr else {
        return VK_ERROR_INITIALIZATION_FAILED;
    };

    // Loader dispatch-table initializer (required for layer-allocated VkCommandBuffers).
    let loader_cb_info = find_device_chain_info(p_create_info, VK_LOADER_DATA_CALLBACK);
    let set_loader_data: Option<PFN_vkSetDeviceLoaderData> = if !loader_cb_info.is_null() {
        (*loader_cb_info).u.pfnSetDeviceLoaderData
    } else {
        None
    };

    let next_link = (*layer_info).pNext;
    (*chain_info).u.pLayerInfo = next_link;

    let inst_disp = instance_map()
        .lock()
        .ok()
        .and_then(|m| m.get(&dispatch_key(physical_device)).copied());

    let create_fn = next_gipa(ptr::null_mut(), c"vkCreateDevice".as_ptr())
        .or_else(|| inst_disp.and_then(|d| (d.next_gipa)(ptr::null_mut(), c"vkCreateDevice".as_ptr())));
    let Some(create_fn) = create_fn else {
        return VK_ERROR_INITIALIZATION_FAILED;
    };
    let next_create: PFN_vkCreateDevice = std::mem::transmute(create_fn);
    // Capture needs exportable memory and timeline semaphores: ask for them on a COPY of the
    // create info. If the driver refuses, the game's own create info is used unchanged.
    let plan = match (capture_wanted(), inst_disp.and_then(|d| d.enum_dev_exts)) {
        (true, Some(enum_exts)) => capture::plan_device(&*p_create_info, physical_device, enum_exts, inst_disp.and_then(|d| d.get_features2)),
        _ => None,
    };
    let mut capture_on = plan.is_some();
    // The loader hands its own device object down through `*pDevice`: a failed attempt may have
    // written it, so the retry starts from exactly what we were given.
    let saved_device = *p_device;
    let mut res = match plan.as_ref() {
        Some(p) => next_create(physical_device, &p.ci, p_allocator, p_device),
        None => next_create(physical_device, p_create_info, p_allocator, p_device),
    };
    // Retry with the game's own create info only when the driver refused what capture added
    // (an extension or feature); any other error (out of memory, device lost) is the game's.
    let refused = matches!(res, VK_ERROR_EXTENSION_NOT_PRESENT | VK_ERROR_FEATURE_NOT_PRESENT | VK_ERROR_INITIALIZATION_FAILED);
    if refused && plan.is_some() {
        // Downstream layers advanced the shared link on the first call: rewind it.
        (*chain_info).u.pLayerInfo = next_link;
        *p_device = saved_device;
        capture_on = false;
        res = next_create(physical_device, p_create_info, p_allocator, p_device);
    }
    drop(plan);
    if res != VK_SUCCESS {
        return res;
    }
    let capture_ident = match (capture_on, inst_disp.and_then(|d| d.get_props2)) {
        (true, Some(p2)) => Some(capture::identity(physical_device, p2)),
        _ => None,
    };
    if debug_enabled() {
        eprintln!("nfua-hud: vkCreateDevice capture={}", capture_ident.is_some());
    }

    let dev = *p_device;
    macro_rules! load {
        ($name:literal) => {
            next_gdpa(dev, concat!($name, "\0").as_ptr() as *const c_char).map(|f| std::mem::transmute(f))
        };
    }
    let disp = DeviceDispatch {
        next_gdpa,
        next_destroy_device: load!("vkDestroyDevice"),
        next_queue_present: load!("vkQueuePresentKHR"),
        next_get_device_queue: load!("vkGetDeviceQueue"),
        next_get_device_queue2: load!("vkGetDeviceQueue2"),
        next_create_swapchain: load!("vkCreateSwapchainKHR"),
        next_destroy_swapchain: load!("vkDestroySwapchainKHR"),
        physical_device: physical_device as usize,
        get_surface_present_modes: inst_disp.and_then(|d| d.get_surface_present_modes),
        get_surface_caps: inst_disp.and_then(|d| d.get_surface_caps),
        get_image_format2: inst_disp.and_then(|d| d.get_image_format2),
        api: inst_disp.map(|d| d.api).unwrap_or(ApiKind::Vulkan),
    };

    let mut overlay = None;
    if disp.next_queue_present.is_some() {
        let mut mem_props = VkPhysicalDeviceMemoryProperties::default();
        let mut qf_flags: Vec<VkFlags> = Vec::new();
        if let Some(id) = inst_disp {
            if let Some(f) = id.get_phys_mem_props {
                f(physical_device, &mut mem_props);
            }
            if let Some(f) = id.get_phys_qf_props {
                let mut count: u32 = 0;
                f(physical_device, &mut count, ptr::null_mut());
                if count > 0 {
                    let mut props = vec![VkQueueFamilyProperties::default(); count as usize];
                    f(physical_device, &mut count, props.as_mut_ptr());
                    qf_flags = props.iter().map(|p| p.queueFlags).collect();
                }
            }
        }
        overlay = Some(Mutex::new(OverlayDevice {
            dev,
            vt: DeviceVTable::load(dev, next_gdpa),
            mem_props,
            queue_family_flags: qf_flags,
            set_loader_data,
            queue_families: HashMap::new(),
            swapchains: HashMap::new(),
            zombies: overlay::Zombies::default(),
            presents: 0,
            surfaces: HashMap::new(),
            capture: capture::DeviceCapture {
                enabled: capture_ident.is_some(),
                ident: capture_ident.unwrap_or_default(),
                queries: capture::CaptureQueries {
                    phys: physical_device as usize,
                    image_format2: inst_disp.and_then(|d| d.get_image_format2),
                    ext_semaphore: inst_disp.and_then(|d| d.get_ext_semaphore),
                },
                ring: None,
            },
        }));
    }
    let tracked = overlay.is_some();
    insert_device(
        dispatch_key(dev),
        Arc::new(DeviceRec {
            disp,
            overlay,
            presents: AtomicU64::new(0),
        }),
    );
    if tracked {
        recorder::device_created();
    }
    VK_SUCCESS
}

unsafe extern "C" fn hooked_destroy_device(device: VkDevice, p_allocator: *const c_void) {
    if device.is_null() {
        return;
    }
    let key = dispatch_key(device);
    // 1. Capture: no new ring can be built for this device, and a remaining one is retired
    //    (normally gone with its swapchain already). Build lock first, briefly.
    {
        let _build = capture_client::build_lock().lock();
        if capture::target().is_some_and(|t| t.device_key == key) {
            capture::set_target(None);
        }
        let ring = with_overlay(key, |ov| (ov.handle(), ov.capture.ring.take()));
        if let Some((h, Some(r))) = ring {
            capture_client::ring_retired(r.gen);
            if let Some(sems) = r.retire(&h, overlay::UNTIL_DONE) {
                // Every swapchain is gone at vkDestroyDevice: nothing can wait on them.
                for s in sems {
                    h.destroy_semaphore(s);
                }
            }
        }
    }
    let Some(rec) = remove_device(key) else {
        return;
    };
    // 2. The record is unreachable now. Stop the bg thread from starting any staging write.
    if let Some(ov_lock) = rec.overlay.as_ref() {
        let ov = match ov_lock.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        for &sc in ov.swapchains.keys() {
            frames::forget(sc);
        }
        ov.retire_all_rings();
    }
    // 3. Last device: stop and join the bg thread with NO lock held (it may need the build lock
    //    or this device's lock to reach its exit point).
    if rec.overlay.is_some() {
        recorder::device_destroyed();
    }
    // 4. Free our objects; a staging write still in flight is waited for inside.
    if let Some(ov_lock) = rec.overlay.as_ref() {
        let mut ov = match ov_lock.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        ov.destroy_all();
    }
    if let Some(destroy_fn) = rec.disp.next_destroy_device {
        destroy_fn(device, p_allocator);
    }
}

unsafe extern "C" fn hooked_get_device_queue(
    device: VkDevice,
    queue_family_index: u32,
    queue_index: u32,
    p_queue: *mut VkQueue,
) {
    let key = dispatch_key(device);
    with_device(key, |rec| {
        let Some(f) = rec.disp.next_get_device_queue else { return };
        f(device, queue_family_index, queue_index, p_queue);
        if !p_queue.is_null() && !(*p_queue).is_null() {
            if let Some(mut ov) = rec.overlay.as_ref().and_then(|m| m.lock().ok()) {
                ov.register_queue(*p_queue, queue_family_index);
            }
        }
    });
}

unsafe extern "C" fn hooked_get_device_queue2(
    device: VkDevice,
    p_queue_info: *const VkDeviceQueueInfo2,
    p_queue: *mut VkQueue,
) {
    let key = dispatch_key(device);
    with_device(key, |rec| {
        let Some(f) = rec.disp.next_get_device_queue2 else { return };
        f(device, p_queue_info, p_queue);
        if !p_queue.is_null() && !(*p_queue).is_null() && !p_queue_info.is_null() {
            if let Some(mut ov) = rec.overlay.as_ref().and_then(|m| m.lock().ok()) {
                ov.register_queue(*p_queue, (*p_queue_info).queueFamilyIndex);
            }
        }
    });
}

/// What the `pNext` chain of a `VkSwapchainCreateInfoKHR` allows us to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PNextScan {
    /// Every struct is on the allowlist (none can change usage or the meaning of `presentMode`).
    pub known: bool,
    /// `VkSwapchainPresentModesCreateInfoKHR` present: bitmask of the listed modes (0..=3).
    pub mode_list: Option<u32>,
}

/// Walk the create-info `pNext` chain.
///
/// # Safety
/// `p` must be NULL or a valid Vulkan `pNext` chain.
pub unsafe fn scan_swapchain_pnext(mut p: *const c_void) -> PNextScan {
    let mut scan = PNextScan { known: true, mode_list: None };
    let mut guard = 0;
    while !p.is_null() && guard < 64 {
        let base = p as *const VkBaseInStructure;
        match (*base).sType {
            VK_STRUCTURE_TYPE_SWAPCHAIN_PRESENT_MODES_CREATE_INFO_KHR => {
                let l = &*(p as *const VkSwapchainPresentModesCreateInfoKHR);
                let mut mask = 0u32;
                if !l.pPresentModes.is_null() {
                    for i in 0..l.presentModeCount as usize {
                        let m = *l.pPresentModes.add(i);
                        if (0..=3).contains(&m) {
                            mask |= 1 << m;
                        }
                    }
                }
                scan.mode_list = Some(mask);
            }
            VK_STRUCTURE_TYPE_IMAGE_FORMAT_LIST_CREATE_INFO
            | VK_STRUCTURE_TYPE_DEVICE_GROUP_SWAPCHAIN_CREATE_INFO_KHR
            | VK_STRUCTURE_TYPE_SWAPCHAIN_COUNTER_CREATE_INFO_EXT
            | VK_STRUCTURE_TYPE_SURFACE_FULL_SCREEN_EXCLUSIVE_INFO_EXT
            | VK_STRUCTURE_TYPE_SWAPCHAIN_PRESENT_BARRIER_CREATE_INFO_NV
            | VK_STRUCTURE_TYPE_IMAGE_COMPRESSION_CONTROL_EXT
            | VK_STRUCTURE_TYPE_SWAPCHAIN_PRESENT_SCALING_CREATE_INFO_KHR
            | VK_STRUCTURE_TYPE_SWAPCHAIN_LATENCY_CREATE_INFO_NV => {}
            _ => scan.known = false,
        }
        p = (*base).pNext as *const c_void;
        guard += 1;
    }
    if guard >= 64 {
        scan.known = false;
    }
    scan
}

/// Inputs of the swapchain decision (pure, unit-tested).
#[derive(Clone, Copy, Debug)]
pub struct SwapchainFacts {
    pub app_mode: i32,
    /// Configured override (`None` = keep the game's mode).
    pub want: Option<i32>,
    /// Surface-supported present modes, bit `m` for mode `m` (0..=3).
    pub supported_mask: u32,
    pub pnext: PNextScan,
    /// Single layer, not protected.
    pub overlay_shape_ok: bool,
    /// `VK_COLOR_SPACE_SRGB_NONLINEAR_KHR` (HDR PQ / scRGB are left alone until supported).
    pub color_space_ok: bool,
    /// Surface `supportedUsageFlags` contains `COLOR_ATTACHMENT`.
    pub usage_ok: bool,
}

/// The exact create info we will pass down, decided once, before the (single) call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SwapchainDecision {
    pub mode: i32,
    /// Add `COLOR_ATTACHMENT` usage and draw the HUD on this swapchain.
    pub overlay_ok: bool,
    /// A later live VSync change may force a recreate of this swapchain.
    pub override_ok: bool,
}

/// Single layer, not protected, and image memory bound at creation. Deferred-allocation
/// swapchains (`swapchain_maintenance1`) have no memory behind their images until the first
/// acquire, so views and framebuffers on them are invalid: those are presented untouched.
pub fn overlay_shape_ok(array_layers: u32, flags: VkFlags) -> bool {
    array_layers == 1
        && flags & (VK_SWAPCHAIN_CREATE_PROTECTED_BIT_KHR | VK_SWAPCHAIN_CREATE_DEFERRED_MEMORY_ALLOCATION_BIT_EXT) == 0
}

pub fn decide_swapchain(f: &SwapchainFacts) -> SwapchainDecision {
    let shared = matches!(
        f.app_mode,
        VK_PRESENT_MODE_SHARED_DEMAND_REFRESH_KHR | VK_PRESENT_MODE_SHARED_CONTINUOUS_REFRESH_KHR
    );
    // HDR swapchains (PQ / scRGB) are left entirely to the game: no present-mode rewrite at
    // creation and no forced recreate on a live VSync change.
    // Protected, deferred-memory and layered swapchains are special: never touched at all.
    let override_ok = f.pnext.known && f.pnext.mode_list.is_none() && !shared && f.color_space_ok && f.overlay_shape_ok;
    let mode = match f.want {
        Some(m) if override_ok && (0..=3).contains(&m) && f.supported_mask & (1 << m) != 0 => m,
        _ => f.app_mode,
    };
    SwapchainDecision {
        mode,
        overlay_ok: f.pnext.known && !shared && f.overlay_shape_ok && f.color_space_ok && f.usage_ok,
        override_ok,
    }
}

unsafe fn surface_modes(d: &DeviceDispatch, surface: VkSurfaceKHR) -> u32 {
    let (Some(query), true) = (d.get_surface_present_modes, d.physical_device != 0) else {
        return 0;
    };
    let phys = d.physical_device as VkPhysicalDevice;
    let mut count: u32 = 0;
    if query(phys, surface, &mut count, ptr::null_mut()) != VK_SUCCESS || count == 0 {
        return 0;
    }
    let mut modes = vec![0i32; count.min(64) as usize];
    let mut n = modes.len() as u32;
    let r = query(phys, surface, &mut n, modes.as_mut_ptr());
    if r != VK_SUCCESS && r != VK_INCOMPLETE {
        return 0;
    }
    modes[..n as usize].iter().filter(|m| (0..=3).contains(*m)).fold(0, |acc, &m| acc | (1 << m))
}

unsafe fn surface_has_color_attachment(d: &DeviceDispatch, surface: VkSurfaceKHR) -> bool {
    let (Some(caps_fn), true) = (d.get_surface_caps, d.physical_device != 0) else {
        // The spec requires COLOR_ATTACHMENT in supportedUsageFlags for every surface.
        return true;
    };
    let mut caps = VkSurfaceCapabilitiesKHR::default();
    if caps_fn(d.physical_device as VkPhysicalDevice, surface, &mut caps) != VK_SUCCESS {
        return true;
    }
    caps.supportedUsageFlags & VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT != 0
}

/// Image create flags a swapchain's images carry (for the format/usage preflight).
pub fn swapchain_image_flags(sc_flags: VkFlags) -> VkFlags {
    let mut f = 0;
    if sc_flags & VK_SWAPCHAIN_CREATE_SPLIT_INSTANCE_BIND_REGIONS_BIT_KHR != 0 {
        f |= VK_IMAGE_CREATE_SPLIT_INSTANCE_BIND_REGIONS_BIT;
    }
    if sc_flags & VK_SWAPCHAIN_CREATE_PROTECTED_BIT_KHR != 0 {
        f |= VK_IMAGE_CREATE_PROTECTED_BIT;
    }
    if sc_flags & VK_SWAPCHAIN_CREATE_MUTABLE_FORMAT_BIT_KHR != 0 {
        f |= VK_IMAGE_CREATE_MUTABLE_FORMAT_BIT | VK_IMAGE_CREATE_EXTENDED_USAGE_BIT;
    }
    f
}

/// The swapchain's image format supports `usage` as an optimal-tiling 2D image
/// (VUID-VkSwapchainCreateInfoKHR-imageFormat-01778): checked before we add any usage bit, so a
/// recreate with `oldSwapchain` (which cannot be retried) never fails because of us.
unsafe fn image_usage_ok(d: &DeviceDispatch, format: VkFormat, usage: VkFlags, flags: VkFlags) -> bool {
    let (Some(f), true) = (d.get_image_format2, d.physical_device != 0) else {
        return false;
    };
    let info = VkPhysicalDeviceImageFormatInfo2 {
        sType: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_IMAGE_FORMAT_INFO_2,
        pNext: ptr::null(),
        format,
        imageType: VK_IMAGE_TYPE_2D,
        tiling: VK_IMAGE_TILING_OPTIMAL,
        usage,
        flags,
    };
    let mut props = VkImageFormatProperties2 {
        sType: VK_STRUCTURE_TYPE_IMAGE_FORMAT_PROPERTIES_2,
        pNext: ptr::null_mut(),
        imageFormatProperties: VkImageFormatProperties::default(),
    };
    f(d.physical_device as VkPhysicalDevice, &info, &mut props) == VK_SUCCESS
}

unsafe fn surface_has_usage(d: &DeviceDispatch, surface: VkSurfaceKHR, usage: VkFlags) -> bool {
    let (Some(caps_fn), true) = (d.get_surface_caps, d.physical_device != 0) else {
        return false;
    };
    let mut caps = VkSurfaceCapabilitiesKHR::default();
    caps_fn(d.physical_device as VkPhysicalDevice, surface, &mut caps) == VK_SUCCESS && caps.supportedUsageFlags & usage == usage
}

unsafe extern "C" fn hooked_create_swapchain_khr(
    device: VkDevice,
    p_create_info: *const VkSwapchainCreateInfoKHR,
    p_allocator: *const c_void,
    p_swapchain: *mut VkSwapchainKHR,
) -> VkResult {
    if p_create_info.is_null() || p_swapchain.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let key = dispatch_key(device);
    let Some(rec_arc) = device_map().lock().ok().and_then(|m| m.get(&key).cloned()) else {
        return VK_ERROR_INITIALIZATION_FAILED;
    };
    let rec: &DeviceRec = &rec_arc;
    let Some(f) = rec.disp.next_create_swapchain else {
        return VK_ERROR_INITIALIZATION_FAILED;
    };
    let ci = &*p_create_info;

    // Generation BEFORE mode: a concurrent live change can only add one extra recreate.
    let vsync_gen = recorder::vsync_generation();
    let want = recorder::vsync_mode().present_mode();
    let supported_mask = surface_modes(&rec.disp, ci.surface);
    let facts = SwapchainFacts {
        app_mode: ci.presentMode,
        want,
        supported_mask,
        pnext: scan_swapchain_pnext(ci.pNext),
        overlay_shape_ok: overlay_shape_ok(ci.imageArrayLayers, ci.flags),
        color_space_ok: ci.imageColorSpace == VK_COLOR_SPACE_SRGB_NONLINEAR_KHR,
        usage_ok: rec.overlay.is_some() && surface_has_color_attachment(&rec.disp, ci.surface),
    };
    let mut d = decide_swapchain(&facts);
    let img_flags = swapchain_image_flags(ci.flags);
    if d.overlay_ok
        && ci.imageUsage & VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT == 0
        && !image_usage_ok(&rec.disp, ci.imageFormat, ci.imageUsage | VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT, img_flags)
    {
        d.overlay_ok = false;
    }
    let mut modified = *ci;
    modified.presentMode = d.mode;
    if d.overlay_ok {
        modified.imageUsage |= VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT;
    }
    // Capture copies out of the swapchain images: TRANSFER_SRC is a create-time property with no
    // per-frame cost (FLIP is unaffected), added so arming capture mid-game needs no recreate.
    // Shared-present swapchains (their images live in SHARED_PRESENT layout and have their own
    // usage limits) are never captured.
    let shared = matches!(ci.presentMode, VK_PRESENT_MODE_SHARED_DEMAND_REFRESH_KHR | VK_PRESENT_MODE_SHARED_CONTINUOUS_REFRESH_KHR);
    let capture_dev = rec.overlay.as_ref().and_then(|m| m.lock().ok().map(|ov| ov.capture.enabled)).unwrap_or(false);
    let want_src = capture_dev
        && !shared
        && facts.pnext.known
        && facts.overlay_shape_ok
        && facts.color_space_ok
        && surface_has_usage(&rec.disp, ci.surface, VK_IMAGE_USAGE_TRANSFER_SRC_BIT)
        && image_usage_ok(&rec.disp, ci.imageFormat, modified.imageUsage | VK_IMAGE_USAGE_TRANSFER_SRC_BIT, img_flags);
    if want_src {
        modified.imageUsage |= VK_IMAGE_USAGE_TRANSFER_SRC_BIT;
    }
    let changed = modified.presentMode != ci.presentMode || modified.imageUsage != ci.imageUsage;

    // ONE downstream call with the final create info. A failed call with a non-null
    // oldSwapchain has already retired it (VUID-VkSwapchainCreateInfoKHR-oldSwapchain-01933),
    // so the original error goes straight back to the application. Only a fresh swapchain may be
    // retried once with the application's own, untouched create info.
    let mut res = f(device, if changed { &modified } else { ci }, p_allocator, p_swapchain);
    let mut applied = if changed { Some(d) } else { None };
    if res != VK_SUCCESS && changed && ci.oldSwapchain == 0 {
        res = f(device, ci, p_allocator, p_swapchain);
        applied = None;
    }
    let used = applied.unwrap_or(SwapchainDecision {
        mode: ci.presentMode,
        overlay_ok: d.overlay_ok && !changed,
        override_ok: d.override_ok,
    });
    if debug_enabled() {
        eprintln!(
            "nfua-hud: vkCreateSwapchainKHR {}x{} presentMode app={} used={} overlay={} override={} vsync={} gen={} old={} -> {}",
            ci.imageExtent.width,
            ci.imageExtent.height,
            ci.presentMode,
            used.mode,
            used.overlay_ok,
            used.override_ok,
            recorder::vsync_mode().as_str(),
            vsync_gen,
            ci.oldSwapchain != 0,
            res
        );
    }
    if res != VK_SUCCESS {
        return res;
    }
    let sc = *p_swapchain;
    let has_src = if applied.is_some() { modified.imageUsage } else { ci.imageUsage } & VK_IMAGE_USAGE_TRANSFER_SRC_BIT != 0;
    let capture_ok = capture_dev && has_src && !shared && facts.color_space_ok && facts.overlay_shape_ok;
    frames::register(
        sc,
        frames::ScInfo {
            w: ci.imageExtent.width,
            h: ci.imageExtent.height,
            app_mode: ci.presentMode,
            active_mode: used.mode,
            supported_mask,
            override_ok: used.override_ok,
        },
        vsync_gen,
    );
    recorder::note_presenting_api(Some(rec.disp.api));
    if let Some(ov_lock) = rec.overlay.as_ref() {
        if let Ok(mut ov) = ov_lock.lock() {
            ov.presents = rec.presents.load(Ordering::Relaxed);
            ov.note_swapchain_surface(sc, ci.surface);
            ov.reap_zombies();
            if used.overlay_ok {
                ov.register_swapchain(sc, ci.surface, ci.imageFormat, ci.imageExtent);
            }
            if debug_enabled() {
                eprintln!("nfua-hud: swapchain capture={} src={}", capture_ok, has_src);
            }
            // The ring is built for the queue family this swapchain is actually presented from
            // (seen on its first presents), never a guess.
            if capture_ok {
                capture::set_target(Some(capture::Target {
                    device_key: key,
                    swapchain: sc,
                    format: ci.imageFormat,
                    extent: ci.imageExtent,
                    ident: ov.capture.ident,
                }));
            }
        }
    }
    res
}

unsafe extern "C" fn hooked_destroy_swapchain_khr(
    device: VkDevice,
    swapchain: VkSwapchainKHR,
    p_allocator: *const c_void,
) {
    let key = dispatch_key(device);
    let Some(rec_arc) = device_map().lock().ok().and_then(|m| m.get(&key).cloned()) else {
        return;
    };
    let rec: &DeviceRec = &rec_arc;
    // 0. A capture ring copying out of this swapchain: our copies finish before it goes, and
    //    its present semaphores are kept until the WSI provably let go of them.
    let mut capture_sems = Vec::new();
    if swapchain != 0 {
        let _build = capture_client::build_lock().lock();
        capture::drop_target_if(swapchain);
        let ring = rec.overlay.as_ref().and_then(|m| {
            let mut ov = m.lock().ok()?;
            let ours = ov.capture.ring.as_ref().is_some_and(|r| r.swapchain == swapchain);
            ours.then(|| (ov.handle(), ov.capture.ring.take())).and_then(|(h, r)| Some((h, r?)))
        });
        if let Some((h, r)) = ring {
            capture_client::ring_retired(r.gen);
            capture_sems = r.retire(&h, overlay::UNTIL_DONE).unwrap_or_default();
        }
    }
    // 1. Detach under the device lock (O(1)); its staging rings are retired at once.
    let mut surface = 0;
    let taken = match (swapchain != 0, rec.overlay.as_ref()) {
        (true, Some(m)) => m.lock().ok().and_then(|mut ov| {
            surface = ov.forget_swapchain_surface(swapchain);
            Some((ov.handle(), ov.take_swapchain(swapchain)?))
        }),
        _ => None,
    };
    frames::forget(swapchain);
    // 2. Our own draws into this swapchain's images complete BEFORE the swapchain goes
    //    (VUID-vkDestroySwapchainKHR-swapchain-01282), and before we return: the game may destroy
    //    the surface right after us (VUID-vkDestroySurfaceKHR-surface-01266). Own fences only, no
    //    lock held; a hung GPU ends in device loss, which counts as done.
    let mut gpu = None;
    let mut done = true;
    if let Some((h, mut st)) = taken {
        if let Some(mut g) = st.take_gpu() {
            done = h.wait_gpu_done(&mut g, overlay::UNTIL_DONE);
            gpu = Some((h, g));
        }
    }
    // 3. The swapchain itself, with the game's allocator.
    if let Some(f) = rec.disp.next_destroy_swapchain {
        f(device, swapchain, p_allocator);
    }
    // 4. Our views / framebuffers / pipeline / textures. Present semaphores (HUD and capture) may
    //    still be waited on by the WSI and are retained until later swapchains on the same
    //    surface presented enough frames (or `vkDestroyDevice`). If the driver could not even
    //    wait (not a timeout), the objects are retained and reaped once their fences signal.
    if let Some(m) = rec.overlay.as_ref() {
        if let Ok(mut ov) = m.lock() {
            if let Some((h, g)) = gpu {
                let mut sems = Vec::new();
                let result = if done { h.try_free_gpu(g, &mut sems) } else { Err(Box::new(g)) };
                if let Err(g) = result {
                    ov.retain_gpu(*g);
                }
                ov.retain_semaphores(surface, sems);
            }
            ov.retain_semaphores(surface, capture_sems);
            ov.presents = rec.presents.load(Ordering::Relaxed);
            ov.reap_zombies();
        } else if !capture_sems.is_empty() {
            // Poisoned lock: nothing can reap them, the driver's device teardown frees them.
        }
    }
}

/// Per-present mode switch of swapchain `i` (`VkSwapchainPresentModeInfoKHR`), if any.
unsafe fn per_present_mode(pi: &VkPresentInfoKHR, i: usize) -> Option<i32> {
    let mut p = pi.pNext;
    let mut guard = 0;
    while !p.is_null() && guard < 64 {
        let base = p as *const VkBaseInStructure;
        if (*base).sType == VK_STRUCTURE_TYPE_SWAPCHAIN_PRESENT_MODE_INFO_KHR {
            let m = &*(p as *const VkSwapchainPresentModeInfoKHR);
            if !m.pPresentModes.is_null() && i < m.swapchainCount as usize {
                return Some(*m.pPresentModes.add(i));
            }
            return None;
        }
        p = (*base).pNext as *const c_void;
        guard += 1;
    }
    None
}

unsafe extern "C" fn hooked_queue_present_khr(
    queue: VkQueue,
    p_present_info: *const VkPresentInfoKHR,
) -> VkResult {
    let key = dispatch_key(queue);
    let now = recorder::monotonic_ns();
    let res = with_device(key, |rec| {
        let Some(next_present) = rec.disp.next_queue_present else {
            // Unreachable: the hook is only handed out when the next layer has it.
            return VK_ERROR_OUT_OF_HOST_MEMORY;
        };
        rec.presents.fetch_add(1, Ordering::Relaxed);
        // Capture: one atomic load of the connection without a daemon; with one, the work bits
        // and a lock-free check decide whether this present needs the device lock at all.
        let mut capture_sem = None;
        if let (Some(page), false) = (capture::ctl(), p_present_info.is_null()) {
            let work = page.present_work.load(Ordering::Relaxed);
            if work & (nfua_capture_proto::ctl::WORK_CAPTURE | nfua_capture_proto::ctl::WORK_SHOT) != 0 {
                if let (Some(due), Some(m)) = (capture::precheck(page, &*p_present_info, work, now), rec.overlay.as_ref()) {
                    if let Ok(mut ov) = m.lock() {
                        if let Some(&qf) = ov.queue_families.get(&(queue as usize)) {
                            let h = ov.handle();
                            capture_sem = capture::capture_before_present(&h, &mut ov.capture, queue, qf, &*p_present_info, due, page, now).map(|s| s.sem);
                        }
                    }
                }
            }
            page.stats.last_present_ns.store(now, Ordering::Relaxed);
        }
        let mut chained = if p_present_info.is_null() { None } else { Some(*p_present_info) };
        if let (Some(ci), Some(sem)) = (chained.as_mut(), capture_sem.as_ref()) {
            ci.waitSemaphoreCount = 1;
            ci.pWaitSemaphores = sem;
        }
        // Hidden HUD and no menu/toast: no lock, no GPU work.
        let wants_overlay = recorder::hud_visible() || recorder::menu_visible();
        let overlay_sem = match (wants_overlay, chained.as_ref(), rec.overlay.as_ref()) {
            (true, Some(info), Some(m)) => m.lock().ok().and_then(|mut ov| {
                ov.presents = rec.presents.load(Ordering::Relaxed);
                ov.draw_before_present(queue, info, now)
            }),
            _ => None,
        };
        let res = if let Some(sem) = overlay_sem.or(capture_sem) {
            let mut modified = *p_present_info;
            modified.waitSemaphoreCount = 1;
            modified.pWaitSemaphores = &sem;
            let r = next_present(queue, &modified);
            if r == VK_ERROR_OUT_OF_HOST_MEMORY || r == VK_ERROR_OUT_OF_DEVICE_MEMORY {
                // Nothing was enqueued: give the app its consumed wait semaphores back.
                if let Some(ov) = rec.overlay.as_ref().and_then(|m| m.lock().ok()) {
                    ov.restore_wait_semaphores(queue, &*p_present_info, sem);
                }
            }
            r
        } else {
            next_present(queue, p_present_info)
        };
        if p_present_info.is_null() {
            return res;
        }
        let pi = &*p_present_info;
        if pi.pSwapchains.is_null() {
            return res;
        }
        let gen = recorder::vsync_generation();
        let want = recorder::vsync_mode().present_mode();
        let mut pace_slot = None;
        let mut forced = false;
        for i in 0..pi.swapchainCount as usize {
            let ok = if pi.pResults.is_null() { res >= 0 } else { *pi.pResults.add(i) >= 0 };
            if !ok {
                continue;
            }
            let Some(slot) = frames::lookup(*pi.pSwapchains.add(i)) else {
                recorder::on_present_untracked();
                continue;
            };
            if let Some(m) = per_present_mode(pi, i) {
                slot.set_active_mode(m);
            }
            recorder::on_present(slot, now);
            pace_slot.get_or_insert(slot);
            // Live VSync switch: the frame WAS presented; report OUT_OF_DATE once so the game
            // recreates its swapchain, and only if that recreate really changes the mode.
            if gen != 0 && frames::vsync_take_recreate(slot, gen, want) {
                if !pi.pResults.is_null() {
                    *pi.pResults.add(i) = VK_ERROR_OUT_OF_DATE_KHR;
                }
                forced = true;
            }
        }
        if let Some(slot) = pace_slot {
            recorder::pace(slot);
        }
        if forced && res >= 0 {
            VK_ERROR_OUT_OF_DATE_KHR
        } else {
            res
        }
    });
    res.unwrap_or(VK_ERROR_OUT_OF_HOST_MEMORY)
}

#[no_mangle]
/// # Safety
/// Vulkan loader entry point: `p_name` must be NULL or a valid NUL-terminated string and the
/// handle must be NULL or a live handle created through this layer chain.
pub unsafe extern "C" fn nfua_hud_GetDeviceProcAddr(
    device: VkDevice,
    p_name: *const c_char,
) -> Option<PFN_vkVoidFunction> {
    if p_name.is_null() {
        return None;
    }
    let name = CStr::from_ptr(p_name).to_bytes();
    match name {
        b"vkGetDeviceProcAddr" => {
            return Some(std::mem::transmute::<
                PFN_vkGetDeviceProcAddr,
                PFN_vkVoidFunction,
            >(nfua_hud_GetDeviceProcAddr));
        }
        b"vkDestroyDevice" => {
            return Some(std::mem::transmute::<
                PFN_vkDestroyDevice,
                PFN_vkVoidFunction,
            >(hooked_destroy_device));
        }
        b"vkGetDeviceQueue" => {
            return Some(std::mem::transmute::<
                PFN_vkGetDeviceQueue,
                PFN_vkVoidFunction,
            >(hooked_get_device_queue));
        }
        b"vkGetDeviceQueue2" => {
            if !device.is_null() {
                let has = with_device(dispatch_key(device), |r| r.disp.next_get_device_queue2.is_some()).unwrap_or(false);
                if has {
                    return Some(std::mem::transmute::<
                        PFN_vkGetDeviceQueue2,
                        PFN_vkVoidFunction,
                    >(hooked_get_device_queue2));
                }
            }
            return None;
        }
        b"vkCreateSwapchainKHR" => {
            if !device.is_null() {
                let has = with_device(dispatch_key(device), |r| r.disp.next_create_swapchain.is_some()).unwrap_or(false);
                if has {
                    return Some(std::mem::transmute::<
                        PFN_vkCreateSwapchainKHR,
                        PFN_vkVoidFunction,
                    >(hooked_create_swapchain_khr));
                }
            }
            return None;
        }
        b"vkDestroySwapchainKHR" => {
            if !device.is_null() {
                let has = with_device(dispatch_key(device), |r| r.disp.next_destroy_swapchain.is_some()).unwrap_or(false);
                if has {
                    return Some(std::mem::transmute::<
                        PFN_vkDestroySwapchainKHR,
                        PFN_vkVoidFunction,
                    >(hooked_destroy_swapchain_khr));
                }
            }
            return None;
        }
        b"vkQueuePresentKHR" => {
            if !device.is_null()
                && with_device(dispatch_key(device), |r| r.disp.next_queue_present.is_some()).unwrap_or(false)
            {
                return Some(std::mem::transmute::<PFN_vkQueuePresentKHR, PFN_vkVoidFunction>(
                    hooked_queue_present_khr,
                ));
            }
            return None;
        }
        _ => {}
    }

    if device.is_null() {
        return None;
    }
    let next_gdpa = with_device(dispatch_key(device), |r| r.disp.next_gdpa)?;
    next_gdpa(device, p_name)
}

#[no_mangle]
/// # Safety
/// Vulkan loader entry point: `p_name` must be NULL or a valid NUL-terminated string and the
/// handle must be NULL or a live handle created through this layer chain.
pub unsafe extern "C" fn nfua_hud_GetInstanceProcAddr(
    instance: VkInstance,
    p_name: *const c_char,
) -> Option<PFN_vkVoidFunction> {
    if p_name.is_null() {
        return None;
    }
    let name = CStr::from_ptr(p_name).to_bytes();
    match name {
        b"vkGetInstanceProcAddr" => {
            return Some(std::mem::transmute::<
                PFN_vkGetInstanceProcAddr,
                PFN_vkVoidFunction,
            >(nfua_hud_GetInstanceProcAddr));
        }
        b"vkCreateInstance" => {
            return Some(std::mem::transmute::<
                PFN_vkCreateInstance,
                PFN_vkVoidFunction,
            >(hooked_create_instance));
        }
        b"vkDestroyInstance" => {
            return Some(std::mem::transmute::<
                PFN_vkDestroyInstance,
                PFN_vkVoidFunction,
            >(hooked_destroy_instance));
        }
        b"vkCreateDevice" => {
            return Some(std::mem::transmute::<
                PFN_vkCreateDevice,
                PFN_vkVoidFunction,
            >(hooked_create_device));
        }
        b"vkGetDeviceProcAddr" => {
            return Some(std::mem::transmute::<
                PFN_vkGetDeviceProcAddr,
                PFN_vkVoidFunction,
            >(nfua_hud_GetDeviceProcAddr));
        }
        b"vkDestroyDevice" => {
            return Some(std::mem::transmute::<
                PFN_vkDestroyDevice,
                PFN_vkVoidFunction,
            >(hooked_destroy_device));
        }
        b"vkGetDeviceQueue" => {
            return Some(std::mem::transmute::<
                PFN_vkGetDeviceQueue,
                PFN_vkVoidFunction,
            >(hooked_get_device_queue));
        }
        _ => {}
    }

    if instance.is_null() {
        return None;
    }
    let key = dispatch_key(instance);
    let next_gipa = instance_map()
        .lock()
        .ok()
        .and_then(|m| m.get(&key).map(|d| d.next_gipa))?;

    match name {
        b"vkQueuePresentKHR" if next_gipa(instance, p_name).is_some() => {
            return Some(std::mem::transmute::<
                PFN_vkQueuePresentKHR,
                PFN_vkVoidFunction,
            >(hooked_queue_present_khr));
        }
        b"vkCreateSwapchainKHR" if next_gipa(instance, p_name).is_some() => {
            return Some(std::mem::transmute::<
                PFN_vkCreateSwapchainKHR,
                PFN_vkVoidFunction,
            >(hooked_create_swapchain_khr));
        }
        b"vkDestroySwapchainKHR" if next_gipa(instance, p_name).is_some() => {
            return Some(std::mem::transmute::<
                PFN_vkDestroySwapchainKHR,
                PFN_vkVoidFunction,
            >(hooked_destroy_swapchain_khr));
        }
        b"vkGetDeviceQueue2" if next_gipa(instance, p_name).is_some() => {
            return Some(std::mem::transmute::<
                PFN_vkGetDeviceQueue2,
                PFN_vkVoidFunction,
            >(hooked_get_device_queue2));
        }
        _ => {}
    }

    next_gipa(instance, p_name)
}

#[no_mangle]
/// # Safety
/// Called by the Vulkan loader; `p_version_struct` must be NULL or point to a valid,
/// writable `VkNegotiateLayerInterface`.
pub unsafe extern "C" fn nfua_hud_NegotiateLoaderLayerInterfaceVersion(
    p_version_struct: *mut VkNegotiateLayerInterface,
) -> VkResult {
    if p_version_struct.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    if (*p_version_struct).sType != LAYER_NEGOTIATE_INTERFACE_STRUCT {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    if (*p_version_struct).loaderLayerInterfaceVersion < 2 {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    if (*p_version_struct).loaderLayerInterfaceVersion > 2 {
        (*p_version_struct).loaderLayerInterfaceVersion = 2;
    }
    (*p_version_struct).pfnGetInstanceProcAddr = Some(nfua_hud_GetInstanceProcAddr);
    (*p_version_struct).pfnGetDeviceProcAddr = Some(nfua_hud_GetDeviceProcAddr);
    (*p_version_struct).pfnGetPhysicalDeviceProcAddr = None;
    VK_SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hud_draw::HudSnapshot;
    use crate::recorder::{compute_summary, write_mangohud_csv};
    use crate::telemetry::{HostMeta, TelemetrySnap};

    unsafe extern "C" fn dummy_gdpa(_d: VkDevice, _n: *const c_char) -> Option<PFN_vkVoidFunction> {
        None
    }

    fn dummy_rec() -> Arc<DeviceRec> {
        Arc::new(DeviceRec {
            disp: DeviceDispatch {
                next_gdpa: dummy_gdpa,
                next_destroy_device: None,
                next_queue_present: None,
                next_get_device_queue: None,
                next_get_device_queue2: None,
                next_create_swapchain: None,
                next_destroy_swapchain: None,
                physical_device: 0,
                get_surface_present_modes: None,
                get_surface_caps: None,
                get_image_format2: None,
                api: recorder::ApiKind::Vulkan,
            },
            overlay: None,
            presents: AtomicU64::new(0),
        })
    }

    #[test]
    fn device_table_is_lock_free_and_overflows_to_the_map() {
        let base: usize = 0xDEAD_0000;
        // More devices than fast slots: the rest is found through the locked map.
        for i in 0..(FAST_SLOTS + 5) {
            insert_device(base + i * 16, dummy_rec());
        }
        for i in 0..(FAST_SLOTS + 5) {
            assert!(with_device(base + i * 16, |_| ()).is_some(), "device {i}");
        }
        for i in 0..(FAST_SLOTS + 5) {
            assert!(remove_device(base + i * 16).is_some());
            assert!(with_device(base + i * 16, |_| ()).is_none());
        }
    }

    #[test]
    fn swapchain_pnext_allowlist_and_mode_list_rules() {
        let fmt_list = VkBaseInStructure { sType: VK_STRUCTURE_TYPE_IMAGE_FORMAT_LIST_CREATE_INFO, pNext: ptr::null() };
        assert_eq!(unsafe { scan_swapchain_pnext(&fmt_list as *const _ as *const c_void) }, PNextScan { known: true, mode_list: None });
        let modes = [VK_PRESENT_MODE_FIFO_KHR, VK_PRESENT_MODE_MAILBOX_KHR];
        let list = VkSwapchainPresentModesCreateInfoKHR {
            sType: VK_STRUCTURE_TYPE_SWAPCHAIN_PRESENT_MODES_CREATE_INFO_KHR,
            pNext: &fmt_list as *const _ as *const c_void,
            presentModeCount: 2,
            pPresentModes: modes.as_ptr(),
        };
        let scan = unsafe { scan_swapchain_pnext(&list as *const _ as *const c_void) };
        assert!(scan.known && scan.mode_list == Some(0b0110));
        // Any struct we do not know (e.g. a future usage-flags2 struct) => leave everything alone.
        let unknown = VkBaseInStructure { sType: 1_000_999_999, pNext: &fmt_list as *const _ };
        assert!(!unsafe { scan_swapchain_pnext(&unknown as *const _ as *const c_void) }.known);

        let d = decide_swapchain(&SwapchainFacts { app_mode: 2, want: Some(0), supported_mask: 0b1111, pnext: scan, overlay_shape_ok: true, color_space_ok: true, usage_ok: true });
        assert_eq!(d.mode, 2, "mode list pins the mode: no override");
        assert!(!d.override_ok && d.overlay_ok);
        let free = PNextScan { known: true, mode_list: None };
        let d = decide_swapchain(&SwapchainFacts { app_mode: 2, want: Some(0), supported_mask: 0b1111, pnext: free, overlay_shape_ok: true, color_space_ok: true, usage_ok: true });
        assert_eq!((d.mode, d.override_ok, d.overlay_ok), (0, true, true));
        let d = decide_swapchain(&SwapchainFacts { app_mode: 2, want: Some(1), supported_mask: 0b0101, pnext: free, overlay_shape_ok: true, color_space_ok: true, usage_ok: true });
        assert_eq!(d.mode, 2, "unsupported MAILBOX: keep FIFO");
        let d = decide_swapchain(&SwapchainFacts { app_mode: VK_PRESENT_MODE_SHARED_DEMAND_REFRESH_KHR, want: Some(0), supported_mask: 0b1111, pnext: free, overlay_shape_ok: true, color_space_ok: true, usage_ok: true });
        assert_eq!((d.mode, d.override_ok, d.overlay_ok), (VK_PRESENT_MODE_SHARED_DEMAND_REFRESH_KHR, false, false), "shared present: hands off");
        let d = decide_swapchain(&SwapchainFacts { app_mode: 0, want: None, supported_mask: 0b1111, pnext: free, overlay_shape_ok: true, color_space_ok: false, usage_ok: true });
        assert!(!d.overlay_ok && !d.override_ok, "HDR (PQ/scRGB): no drawing, no present-mode override");
        let d = decide_swapchain(&SwapchainFacts { app_mode: 2, want: Some(0), supported_mask: 0b1111, pnext: free, overlay_shape_ok: true, color_space_ok: false, usage_ok: true });
        assert_eq!(d.mode, 2, "HDR keeps the game's present mode");
        let d = decide_swapchain(&SwapchainFacts { app_mode: 0, want: None, supported_mask: 0b1111, pnext: free, overlay_shape_ok: true, color_space_ok: true, usage_ok: false });
        assert!(!d.overlay_ok, "surface without COLOR_ATTACHMENT usage: no drawing");
    }

    #[test]
    fn special_swapchains_never_get_a_present_mode_override() {
        let free = PNextScan { known: true, mode_list: None };
        let d = decide_swapchain(&SwapchainFacts { app_mode: 2, want: Some(0), supported_mask: 0b1111, pnext: free, overlay_shape_ok: false, color_space_ok: true, usage_ok: true });
        assert_eq!((d.mode, d.override_ok, d.overlay_ok), (2, false, false), "protected / deferred / layered: hands off");
        assert_eq!(swapchain_image_flags(VK_SWAPCHAIN_CREATE_MUTABLE_FORMAT_BIT_KHR), VK_IMAGE_CREATE_MUTABLE_FORMAT_BIT | VK_IMAGE_CREATE_EXTENDED_USAGE_BIT);
        assert_eq!(swapchain_image_flags(VK_SWAPCHAIN_CREATE_PROTECTED_BIT_KHR), VK_IMAGE_CREATE_PROTECTED_BIT);
        assert_eq!(swapchain_image_flags(0), 0);
    }

    #[test]
    fn deferred_and_protected_swapchains_are_never_drawn_on() {
        assert!(overlay_shape_ok(1, 0));
        assert!(overlay_shape_ok(1, 0x1), "split-instance bind regions alone are fine");
        assert!(!overlay_shape_ok(2, 0), "stereo");
        assert!(!overlay_shape_ok(1, VK_SWAPCHAIN_CREATE_PROTECTED_BIT_KHR));
        assert!(!overlay_shape_ok(1, VK_SWAPCHAIN_CREATE_DEFERRED_MEMORY_ALLOCATION_BIT_EXT));
        assert!(!overlay_shape_ok(1, 0x8 | 0x4));
    }

    #[test]
    fn present_mode_override_only_when_supported() {
        let fifo = VK_PRESENT_MODE_FIFO_KHR;
        let imm = VK_PRESENT_MODE_IMMEDIATE_KHR;
        let mbx = VK_PRESENT_MODE_MAILBOX_KHR;
        assert_eq!(choose_present_mode(fifo, None, &[fifo, imm]), fifo);
        assert_eq!(choose_present_mode(fifo, Some(imm), &[fifo, imm]), imm);
        // Surface lacks MAILBOX (e.g. some X11 paths): keep the game's mode.
        assert_eq!(choose_present_mode(imm, Some(mbx), &[fifo, imm]), imm);
        assert_eq!(choose_present_mode(imm, Some(fifo), &[]), imm);
        use crate::config::VsyncMode;
        assert_eq!(VsyncMode::Off.present_mode(), Some(imm));
        assert_eq!(VsyncMode::Mailbox.present_mode(), Some(mbx));
        assert_eq!(VsyncMode::On.present_mode(), Some(fifo));
        assert_eq!(VsyncMode::Adaptive.present_mode(), Some(VK_PRESENT_MODE_FIFO_RELAXED_KHR));
        assert_eq!(VsyncMode::Auto.present_mode(), None);
    }

    #[test]
    fn layer_function_enum_matches_vk_layer_h() {
        // typedef enum VkLayerFunction_ { LINK_INFO = 0, LOADER_DATA_CALLBACK = 1,
        //   LOADER_LAYER_CREATE_DEVICE_CALLBACK = 2, LOADER_FEATURES = 3 }
        assert_eq!(VK_LAYER_LINK_INFO, 0);
        assert_eq!(VK_LOADER_DATA_CALLBACK, 1, "2 is the create-device callback, not vkSetDeviceLoaderData");
        assert_eq!(VK_LOADER_LAYER_CREATE_DEVICE_CALLBACK, 2);
    }

    #[test]
    fn build_id_is_version_dash_sha_without_paths() {
        let (ver, sha) = BUILD_ID.rsplit_once('-').expect("ver-sha");
        assert_eq!(ver, env!("CARGO_PKG_VERSION"));
        assert!(!sha.is_empty() && !sha.contains('/'));
        assert!(BUILD_MARK.trim_end_matches('\0').ends_with(BUILD_ID));
        assert!(BUILD_MARK.starts_with("NFUA_HUD_BUILD=") && BUILD_MARK.ends_with('\0'));
    }

    #[test]
    fn negotiate_interface_sets_entrypoints() {
        let mut s = VkNegotiateLayerInterface {
            sType: LAYER_NEGOTIATE_INTERFACE_STRUCT,
            pNext: ptr::null_mut(),
            loaderLayerInterfaceVersion: 2,
            pfnGetInstanceProcAddr: None,
            pfnGetDeviceProcAddr: None,
            pfnGetPhysicalDeviceProcAddr: None,
        };
        let res = unsafe { nfua_hud_NegotiateLoaderLayerInterfaceVersion(&mut s) };
        assert_eq!(res, VK_SUCCESS);
        assert_eq!(s.loaderLayerInterfaceVersion, 2);
        assert!(s.pfnGetInstanceProcAddr.is_some());
        assert!(s.pfnGetDeviceProcAddr.is_some());
    }

    #[test]
    fn summary_matches_frametime_weighted_math() {
        let mut fts = vec![3.0f64; 990];
        fts.extend(std::iter::repeat_n(6.0, 9));
        fts.push(10.0);
        let sum = compute_summary(&fts);
        assert_eq!(sum.frames, 1000);
        let total = 990.0 * 3.0 + 9.0 * 6.0 + 10.0;
        assert!((sum.avg_fps - (1000.0 * 1000.0 / total)).abs() < 1e-6);
        assert!((sum.low_1_fps - 156.25).abs() < 1e-6);
        assert!((sum.low_01_fps - 100.0).abs() < 1e-6);
        assert_eq!(sum.h8, 1);
        assert_eq!(sum.h10, 0);
        assert_eq!(sum.h16, 0);
        assert!((sum.max_ms - 10.0).abs() < 1e-9);
    }

    #[test]
    fn hud_rasterizer_renders_all_presets_1x_and_2x_cleanly() {
        use crate::config::{HudConfig, HudPreset, HudTheme};
        use crate::hud_draw::{measure_hud_size, render_hud_with_config};

        let mut snap = HudSnapshot {
            fps: 350.2,
            avg_fps: 342.0,
            ft_ms: 2.86,
            min_ft_ms: 2.1,
            max_ft_ms: 13.5,
            low_1_fps: 168.4,
            low_01_fps: 138.4,
            api_name: "VULKAN".into(),
            gpu_temp: 53,
            gpu_load: 92,
            gpu_mhz: 2794,
            gpu_mem_mhz: 10501,
            gpu_watts: 127.0,
            gpu_vram_gib: 4.1,
            gpu_vram_total_gib: 12.0,
            gpu_fan_pct: 48,
            cpu_temp: 67,
            cpu_load: 42,
            cpu_mhz: 4684,
            cpu_watts: 112.0,
            ram_used_gib: 14.2,
            ram_total_gib: 64.0,
            scheduler: "nfua-sched".into(),
            resolution: "3840x2160".into(),
            clock_hm: "08:30".into(),
            recording: true,
            rec_elapsed_s: 12,
            rec_total_s: 60,
            toast_text: "AVG 340  1% 168  0.1% 138  MAX 8.7ms".into(),
            graph_ms: [2.8; 120],
        };
        snap.graph_ms[100] = 9.2;
        snap.graph_ms[110] = 13.5;

        for preset in HudPreset::ALL {
            let mut cfg = HudConfig::default();
            cfg.apply_preset(preset);
            cfg.theme = HudTheme::ObsidianCyan;
            cfg.fps_limit = 144;
            for scale2 in [false, true] {
                let (w, h) = measure_hud_size(&cfg, &snap, scale2);
                let mut buf = vec![0u8; (w * h * 4) as usize];
                render_hud_with_config(&mut buf, scale2, &snap, &cfg);
                assert!(buf.iter().any(|&b| b > 200), "preset {:?} scale2={}", preset, scale2);
            }
        }
    }

    #[test]
    fn minimalist_preset_floating_outlined_and_config_roundtrip() {
        use crate::config::{HudConfig, HudPreset};
        use crate::hud_draw::{measure_hud_size, render_hud_with_config};

        let mut cfg = HudConfig::default();
        cfg.apply_preset(HudPreset::Minimalist);
        assert_eq!(cfg.preset, HudPreset::Minimalist);
        assert_eq!(cfg.opacity, 0);
        assert!(!cfg.show_rail);
        assert!(!cfg.show_border);
        assert!(!cfg.show_brand);
        assert!(cfg.show_gpu_vram && cfg.show_ram && cfg.show_lows);

        // Roundtrip with default 0% opacity and with custom opacity override
        let parsed = HudConfig::parse(&cfg.to_conf_string());
        assert_eq!(parsed, cfg);
        let mut custom = cfg.clone();
        custom.opacity = 35;
        custom.show_graph = true;
        assert_eq!(HudConfig::parse(&custom.to_conf_string()), custom);

        // Switching away from Minimalist restores card chrome & default opacity
        let mut back = cfg.clone();
        back.apply_preset(HudPreset::Esports);
        assert_eq!(back.opacity, 82);
        assert!(back.show_rail && back.show_border && back.show_brand);

        let snap = HudSnapshot {
            fps: 60.0,
            avg_fps: 58.0,
            ft_ms: 16.7,
            min_ft_ms: 4.2,
            max_ft_ms: 25.1,
            low_1_fps: 43.0,
            low_01_fps: 3.0,
            api_name: "VKD3D".into(),
            gpu_temp: 48,
            gpu_load: 31,
            gpu_mhz: 210,
            gpu_watts: 0.0,
            gpu_vram_gib: 2.2,
            cpu_temp: 53,
            cpu_load: 3,
            cpu_mhz: 4574,
            ram_used_gib: 21.4,
            graph_ms: [16.7; 120],
            ..HudSnapshot::default()
        };

        // The classic multi-colour labels (Classic Multi theme, Sharp text).
        let mut cfg = cfg.clone();
        cfg.theme = crate::config::HudTheme::ClassicMulti;
        cfg.text_smooth = false;
        for scale2 in [false, true] {
            let (w, h) = measure_hud_size(&cfg, &snap, scale2);
            let mut buf = vec![0u8; (w * h * 4) as usize];
            render_hud_with_config(&mut buf, scale2, &snap, &cfg);

            // Corner pixel must be fully transparent (floating style, zero opaque box)
            assert_eq!(&buf[0..4], &[0, 0, 0, 0]);
            // Must contain crisp black outline pixels and all 5 iconic label colors
            let mut has_outline = false;
            let mut has_gpu = false;
            let mut has_cpu = false;
            let mut has_vram = false;
            let mut has_ram = false;
            let mut has_amber = false;
            for px in buf.as_chunks::<4>().0 {
                if px == &[0, 0, 0, 255] {
                    has_outline = true;
                } else if px == &[46, 230, 107, 255] {
                    has_gpu = true;
                } else if px == &[56, 182, 255, 255] {
                    has_cpu = true;
                } else if px == &[155, 123, 255, 255] {
                    has_vram = true;
                } else if px == &[232, 93, 156, 255] {
                    has_ram = true;
                } else if px == &[245, 166, 35, 255] {
                    has_amber = true;
                }
            }
            assert!(has_outline && has_gpu && has_cpu && has_vram && has_ram && has_amber);
        }
    }

    #[test]
    fn config_roundtrip_preserves_all_fields() {
        use crate::config::{GraphMode, GraphScale, HudConfig, HudPosition, HudPreset, HudTheme, ScaleMode};

        let mut cfg = HudConfig::default();
        cfg.apply_preset(HudPreset::Full);
        cfg.position = HudPosition::BottomRight;
        cfg.theme = HudTheme::EsportsMint;
        cfg.opacity = 65;
        cfg.scale_mode = ScaleMode::X2;
        cfg.offset_x = 24;
        cfg.offset_y = 18;
        cfg.refresh_hz = 8;
        cfg.graph_mode = GraphMode::Bar;
        cfg.graph_scale = GraphScale::Ms16;
        cfg.fps_limit = 156;
        cfg.bench_duration_s = 30;
        cfg.show_gpu_fan = false;
        cfg.hud_visible = true;
        cfg.vsync = crate::config::VsyncMode::Mailbox;
        cfg.desktop_scale = 200;

        let serialized = cfg.to_conf_string();
        let parsed = HudConfig::parse(&serialized);
        assert_eq!(parsed, cfg);
    }

    #[test]
    fn csv_writer_emits_valid_mangohud_format() {
        let dir = std::env::temp_dir().join(format!("nfua-hud-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let meta = HostMeta {
            os_name: "NFUA OS".into(),
            cpu_name: "Test CPU".into(),
            gpu_name: "Test GPU".into(),
            ram_kib: 65536000,
            kernel: "7.0.14-nfua2".into(),
            driver: "NVIDIA 595.0".into(),
            governor: "performance".into(),
        };
        let frames: Vec<(u64, u64)> = (0..200)
            .map(|i| (3_000_000u64, (i as u64) * 3_000_000u64))
            .collect();
        let snaps = vec![(
            0u64,
            TelemetrySnap {
                cpu_load: 42.5,
                cpu_temp: 64.0,
                cpu_mhz: 4600,
                cpu_power_w: 98.5,
                gpu_load: 85,
                gpu_temp: 61,
                gpu_core_clock: 2805,
                gpu_mem_clock: 10501,
                gpu_vram_gib: 4.25,
                gpu_vram_total_gib: 12.0,
                gpu_power_w: 245.5,
                gpu_fan_pct: 45,
                ram_used_gib: 12.3,
                ram_total_gib: 64.0,
            },
        )];
        let (csv_path, sum) = write_mangohud_csv(&dir, "unit", &meta, &frames, &snaps).unwrap();
        assert_eq!(sum.frames, 200);
        let text = std::fs::read_to_string(&csv_path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "os,cpu,gpu,ram,kernel,driver,cpuscheduler");
        assert!(lines[1].contains("7.0.14-nfua2"));
        assert!(lines[2].starts_with("fps,frametime,cpu_load,"));
        assert_eq!(lines.len(), 203);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
