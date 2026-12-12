//! Vulkan swapchain overlay renderer for `nfua-hud`.
//!
//! Draws the 1-bit hard-pixel HUD texture onto the swapchain image right before
//! `vkQueuePresentKHR` with ONE quad draw call (4 vertices, nearest filter) restricted to the HUD
//! rectangle. New HUD pixels arrive through an [`UploadRing`]: the background thread already
//! wrote them into mapped staging memory, so the present thread only records a GPU copy (no
//! CPU copy, no lock, never waits on the background thread).
//!
//! GPU objects:
//! - [`SwapchainGpu`]: render pass, framebuffers, pipeline, command slots. Created when the
//!   swapchain is created (not on the first visible frame, so showing the HUD never compiles a
//!   pipeline mid-game).
//! - [`HudTexture`]: image + its staging ring, capacity rounded up with headroom. On growth the
//!   new texture is filled first while the old one keeps being drawn (no blink); the old one is
//!   freed once the overlay's own submissions that read it are complete.
//! - Objects that cannot be freed yet (fence timeout, a bg write in progress, WSI-owned present
//!   semaphores of a destroyed swapchain) are retained in [`Zombies`] and freed later, at the
//!   latest in `vkDestroyDevice`, never leaked.

use std::collections::HashMap;
use std::os::raw::{c_char, c_void};
use std::ptr;
use std::sync::Arc;

use crate::config::HudPosition;
use crate::shaders::{FRAG_SPV, VERT_SPV};
use crate::upload::{self, unpack_layout, HudLayoutInfo, UploadRing, REGIONS};
use crate::vk_abi::*;

const FRAME_SLOTS: usize = 4;
/// Descriptor sets in the per-swapchain pool: live + next + retired textures in flight.
const MAX_TEX_SETS: u32 = 8;
/// Present semaphores of a destroyed swapchain are destroyed once later swapchains on the SAME
/// surface completed this many successful presents (the presentation engine works through a
/// surface's queue in order, and its depth is bounded by the image count), or in
/// `vkDestroyDevice`. Presents on other surfaces never count: without maintenance1 present
/// fences there is no other completion signal.
const SEM_RETIRE_SURFACE_PRESENTS: u64 = 256;
/// Our own GPU work on a swapchain's images (HUD draws, capture copies) is waited for to the
/// end before the swapchain is destroyed: returning with it still pending would either destroy
/// the swapchain under it (VUID-vkDestroySwapchainKHR-swapchain-01282) or leave a live swapchain
/// behind that the game's `vkDestroySurfaceKHR` would then violate (VUID-...-surface-01266).
/// A hung GPU ends in device loss, which counts as done. After this long a line is logged.
pub const SLOW_WAIT_NS: u64 = 10_000_000_000;
/// Wait with no time limit (see [`wait_until`]).
pub const UNTIL_DONE: u64 = u64::MAX;
/// Retry a failed GPU init after this long instead of giving up for the process lifetime.
const INIT_RETRY_NS: u64 = 5_000_000_000;
const FENCE_TIMEOUT_NS: u64 = 2_000_000_000;
/// A bg-thread staging copy still running at `vkDestroyDevice` is logged after this long.
const STAGING_SLOW_NS: u64 = 5_000_000_000;

/// Repeat one GPU wait (`wait_once`, itself bounded) until it succeeds or the device is lost,
/// for at most `total_ns` ([`UNTIL_DONE`] = no limit). Timeouts simply loop; any other error
/// backs off 10 ms and after 50 in a row gives up (the driver cannot wait at all), so a wait
/// that fails at once never spins a core. `false` = not proven done.
pub fn wait_until(total_ns: u64, mut wait_once: impl FnMut() -> VkResult) -> bool {
    let t0 = crate::recorder::monotonic_ns();
    let mut errors = 0;
    let mut warned = false;
    loop {
        match wait_once() {
            VK_SUCCESS | VK_ERROR_DEVICE_LOST => return true,
            VK_TIMEOUT => errors = 0,
            _ => {
                errors += 1;
                if errors >= 50 {
                    return false;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        let el = crate::recorder::monotonic_ns().saturating_sub(t0);
        if el >= total_ns {
            return false;
        }
        if !warned && el >= SLOW_WAIT_NS {
            eprintln!("nfua-hud: still waiting for the GPU to finish the layer's work");
            warned = true;
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct PushConst {
    rect_ndc: [f32; 4],
    is_srgb: u32,
}

#[derive(Clone, Copy)]
pub struct DeviceVTable {
    pub get_swapchain_images: Option<PFN_vkGetSwapchainImagesKHR>,
    pub destroy_swapchain: Option<PFN_vkDestroySwapchainKHR>,
    pub queue_submit: Option<PFN_vkQueueSubmit>,
    pub create_image_view: Option<PFN_vkCreateImageView>,
    pub destroy_image_view: Option<PFN_vkDestroyImageView>,
    pub create_image: Option<PFN_vkCreateImage>,
    pub destroy_image: Option<PFN_vkDestroyImage>,
    pub get_image_mem_req: Option<PFN_vkGetImageMemoryRequirements>,
    pub bind_image_mem: Option<PFN_vkBindImageMemory>,
    pub create_buffer: Option<PFN_vkCreateBuffer>,
    pub destroy_buffer: Option<PFN_vkDestroyBuffer>,
    pub get_buffer_mem_req: Option<PFN_vkGetBufferMemoryRequirements>,
    pub bind_buffer_mem: Option<PFN_vkBindBufferMemory>,
    pub allocate_memory: Option<PFN_vkAllocateMemory>,
    pub free_memory: Option<PFN_vkFreeMemory>,
    pub map_memory: Option<PFN_vkMapMemory>,
    pub unmap_memory: Option<PFN_vkUnmapMemory>,
    pub create_sampler: Option<PFN_vkCreateSampler>,
    pub destroy_sampler: Option<PFN_vkDestroySampler>,
    pub create_render_pass: Option<PFN_vkCreateRenderPass>,
    pub destroy_render_pass: Option<PFN_vkDestroyRenderPass>,
    pub create_framebuffer: Option<PFN_vkCreateFramebuffer>,
    pub destroy_framebuffer: Option<PFN_vkDestroyFramebuffer>,
    pub create_shader_module: Option<PFN_vkCreateShaderModule>,
    pub destroy_shader_module: Option<PFN_vkDestroyShaderModule>,
    pub create_desc_set_layout: Option<PFN_vkCreateDescriptorSetLayout>,
    pub destroy_desc_set_layout: Option<PFN_vkDestroyDescriptorSetLayout>,
    pub create_desc_pool: Option<PFN_vkCreateDescriptorPool>,
    pub destroy_desc_pool: Option<PFN_vkDestroyDescriptorPool>,
    pub alloc_desc_sets: Option<PFN_vkAllocateDescriptorSets>,
    pub free_desc_sets: Option<PFN_vkFreeDescriptorSets>,
    pub update_desc_sets: Option<PFN_vkUpdateDescriptorSets>,
    pub create_pipeline_layout: Option<PFN_vkCreatePipelineLayout>,
    pub destroy_pipeline_layout: Option<PFN_vkDestroyPipelineLayout>,
    pub create_graphics_pipelines: Option<PFN_vkCreateGraphicsPipelines>,
    pub destroy_pipeline: Option<PFN_vkDestroyPipeline>,
    pub create_cmd_pool: Option<PFN_vkCreateCommandPool>,
    pub destroy_cmd_pool: Option<PFN_vkDestroyCommandPool>,
    pub alloc_cmd_bufs: Option<PFN_vkAllocateCommandBuffers>,
    pub reset_cmd_buf: Option<PFN_vkResetCommandBuffer>,
    pub begin_cmd_buf: Option<PFN_vkBeginCommandBuffer>,
    pub end_cmd_buf: Option<PFN_vkEndCommandBuffer>,
    pub create_fence: Option<PFN_vkCreateFence>,
    pub destroy_fence: Option<PFN_vkDestroyFence>,
    pub wait_for_fences: Option<PFN_vkWaitForFences>,
    pub reset_fences: Option<PFN_vkResetFences>,
    pub create_semaphore: Option<PFN_vkCreateSemaphore>,
    pub destroy_semaphore: Option<PFN_vkDestroySemaphore>,
    pub cmd_pipeline_barrier: Option<PFN_vkCmdPipelineBarrier>,
    pub cmd_copy_buf_to_img: Option<PFN_vkCmdCopyBufferToImage>,
    pub cmd_begin_render_pass: Option<PFN_vkCmdBeginRenderPass>,
    pub cmd_end_render_pass: Option<PFN_vkCmdEndRenderPass>,
    pub cmd_bind_pipeline: Option<PFN_vkCmdBindPipeline>,
    pub cmd_bind_desc_sets: Option<PFN_vkCmdBindDescriptorSets>,
    pub cmd_set_viewport: Option<PFN_vkCmdSetViewport>,
    pub cmd_set_scissor: Option<PFN_vkCmdSetScissor>,
    pub cmd_push_constants: Option<PFN_vkCmdPushConstants>,
    pub cmd_draw: Option<PFN_vkCmdDraw>,
    pub cmd_copy_image: Option<PFN_vkCmdCopyImage>,
    pub free_cmd_bufs: Option<PFN_vkFreeCommandBuffers>,
    pub get_memory_fd: Option<PFN_vkGetMemoryFdKHR>,
    pub get_semaphore_fd: Option<PFN_vkGetSemaphoreFdKHR>,
    pub wait_semaphores: Option<PFN_vkWaitSemaphores>,
}

impl DeviceVTable {
    /// # Safety
    /// `dev` must be a live device and `gdpa` the next layer's `vkGetDeviceProcAddr` for it.
    pub unsafe fn load(dev: VkDevice, gdpa: PFN_vkGetDeviceProcAddr) -> Self {
        macro_rules! load {
            ($name:literal) => {
                gdpa(dev, concat!($name, "\0").as_ptr() as *const c_char)
                    .map(|f| std::mem::transmute(f))
            };
        }
        Self {
            get_swapchain_images: load!("vkGetSwapchainImagesKHR"),
            destroy_swapchain: load!("vkDestroySwapchainKHR"),
            queue_submit: load!("vkQueueSubmit"),
            create_image_view: load!("vkCreateImageView"),
            destroy_image_view: load!("vkDestroyImageView"),
            create_image: load!("vkCreateImage"),
            destroy_image: load!("vkDestroyImage"),
            get_image_mem_req: load!("vkGetImageMemoryRequirements"),
            bind_image_mem: load!("vkBindImageMemory"),
            create_buffer: load!("vkCreateBuffer"),
            destroy_buffer: load!("vkDestroyBuffer"),
            get_buffer_mem_req: load!("vkGetBufferMemoryRequirements"),
            bind_buffer_mem: load!("vkBindBufferMemory"),
            allocate_memory: load!("vkAllocateMemory"),
            free_memory: load!("vkFreeMemory"),
            map_memory: load!("vkMapMemory"),
            unmap_memory: load!("vkUnmapMemory"),
            create_sampler: load!("vkCreateSampler"),
            destroy_sampler: load!("vkDestroySampler"),
            create_render_pass: load!("vkCreateRenderPass"),
            destroy_render_pass: load!("vkDestroyRenderPass"),
            create_framebuffer: load!("vkCreateFramebuffer"),
            destroy_framebuffer: load!("vkDestroyFramebuffer"),
            create_shader_module: load!("vkCreateShaderModule"),
            destroy_shader_module: load!("vkDestroyShaderModule"),
            create_desc_set_layout: load!("vkCreateDescriptorSetLayout"),
            destroy_desc_set_layout: load!("vkDestroyDescriptorSetLayout"),
            create_desc_pool: load!("vkCreateDescriptorPool"),
            destroy_desc_pool: load!("vkDestroyDescriptorPool"),
            alloc_desc_sets: load!("vkAllocateDescriptorSets"),
            free_desc_sets: load!("vkFreeDescriptorSets"),
            update_desc_sets: load!("vkUpdateDescriptorSets"),
            create_pipeline_layout: load!("vkCreatePipelineLayout"),
            destroy_pipeline_layout: load!("vkDestroyPipelineLayout"),
            create_graphics_pipelines: load!("vkCreateGraphicsPipelines"),
            destroy_pipeline: load!("vkDestroyPipeline"),
            create_cmd_pool: load!("vkCreateCommandPool"),
            destroy_cmd_pool: load!("vkDestroyCommandPool"),
            alloc_cmd_bufs: load!("vkAllocateCommandBuffers"),
            reset_cmd_buf: load!("vkResetCommandBuffer"),
            begin_cmd_buf: load!("vkBeginCommandBuffer"),
            end_cmd_buf: load!("vkEndCommandBuffer"),
            create_fence: load!("vkCreateFence"),
            destroy_fence: load!("vkDestroyFence"),
            wait_for_fences: load!("vkWaitForFences"),
            reset_fences: load!("vkResetFences"),
            create_semaphore: load!("vkCreateSemaphore"),
            destroy_semaphore: load!("vkDestroySemaphore"),
            cmd_pipeline_barrier: load!("vkCmdPipelineBarrier"),
            cmd_copy_image: load!("vkCmdCopyImage"),
            free_cmd_bufs: load!("vkFreeCommandBuffers"),
            get_memory_fd: load!("vkGetMemoryFdKHR"),
            get_semaphore_fd: load!("vkGetSemaphoreFdKHR"),
            wait_semaphores: load!("vkWaitSemaphores").or(load!("vkWaitSemaphoresKHR")),
            cmd_copy_buf_to_img: load!("vkCmdCopyBufferToImage"),
            cmd_begin_render_pass: load!("vkCmdBeginRenderPass"),
            cmd_end_render_pass: load!("vkCmdEndRenderPass"),
            cmd_bind_pipeline: load!("vkCmdBindPipeline"),
            cmd_bind_desc_sets: load!("vkCmdBindDescriptorSets"),
            cmd_set_viewport: load!("vkCmdSetViewport"),
            cmd_set_scissor: load!("vkCmdSetScissor"),
            cmd_push_constants: load!("vkCmdPushConstants"),
            cmd_draw: load!("vkCmdDraw"),
        }
    }
}

struct FrameSlot {
    cmd: VkCommandBuffer,
    fence: VkFence,
    /// Serial of the submission still possibly in flight on this slot (0 = none / known complete).
    pending_serial: u64,
    /// Staging region the in-flight submission copies from (released when the fence is seen).
    region: Option<(Arc<UploadRing>, usize)>,
}

/// HUD texture + the staging ring the background thread writes into.
struct HudTexture {
    cap_w: u32,
    cap_h: u32,
    img: VkImage,
    mem: VkDeviceMemory,
    view: VkImageView,
    desc_set: VkDescriptorSet,
    staging_buf: VkBuffer,
    staging_mem: VkDeviceMemory,
    staging_ptr: *mut u8,
    ring: Option<Arc<UploadRing>>,
    registered: bool,
    /// Image is in `SHADER_READ_ONLY_OPTIMAL` with valid content.
    initialized: bool,
    last_gen: u64,
    /// Exactly what the texture holds (quad geometry comes from here).
    layout: Option<HudLayoutInfo>,
}

/// Capacity and the last rejected frame size of a texture's staging ring.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TexFit {
    cap_w: u32,
    cap_h: u32,
    region_bytes: usize,
    need: Option<(u32, u32)>,
}

impl TexFit {
    fn of(t: &HudTexture) -> Self {
        Self {
            cap_w: t.cap_w,
            cap_h: t.cap_h,
            region_bytes: t.ring.as_ref().map(|r| r.region_bytes).unwrap_or(0),
            need: t.ring.as_ref().and_then(|r| r.needed()),
        }
    }

    fn fits(&self, w: u32, h: u32) -> bool {
        w <= self.cap_w && h <= self.cap_h && (w as usize * h as usize * 4) <= self.region_bytes
    }

    /// A frame this texture rejected and still cannot hold.
    fn outgrown(&self) -> Option<(u32, u32)> {
        self.need.filter(|&(w, h)| !self.fits(w, h))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GrowAction {
    None,
    CreateNext(u32, u32),
    ReplaceNext(u32, u32),
}

/// Decide whether a bigger pending texture is needed (pure, unit-tested).
fn grow_action(live: Option<TexFit>, pending: Option<TexFit>) -> GrowAction {
    let want = [live.and_then(|t| t.outgrown()), pending.and_then(|t| t.outgrown())]
        .into_iter()
        .flatten()
        .reduce(|a, b| (a.0.max(b.0), a.1.max(b.1)));
    let Some((w, h)) = want else {
        return GrowAction::None;
    };
    match pending {
        None => GrowAction::CreateNext(w, h),
        Some(p) if p.fits(w, h) => GrowAction::None,
        Some(_) => GrowAction::ReplaceNext(w, h),
    }
}

/// A replaced texture, kept until every slot submission that could still read it
/// (`waits[i]` = that slot's pending serial at retirement) completed and no bg write is active.
struct RetiredTexture {
    tex: HudTexture,
    waits: [u64; FRAME_SLOTS],
}

pub struct SwapchainGpu {
    pinned_queue: VkQueue,
    pinned_qf: u32,
    render_pass: VkRenderPass,
    image_views: Vec<VkImageView>,
    framebuffers: Vec<VkFramebuffer>,
    present_sems: Vec<VkSemaphore>,
    desc_layout: VkDescriptorSetLayout,
    desc_pool: VkDescriptorPool,
    pipe_layout: VkPipelineLayout,
    pipeline: VkPipeline,
    sampler: VkSampler,
    cmd_pool: VkCommandPool,
    slots: Vec<FrameSlot>,
    slot_idx: usize,
    next_serial: u64,
    tex: Option<HudTexture>,
    /// Bigger texture being filled; drawn (and `tex` retired) once it has content.
    next_tex: Option<HudTexture>,
    retired: Vec<RetiredTexture>,
    /// Surface of the swapchain (ages its present semaphores after destruction).
    surface: VkSurfaceKHR,
}

unsafe impl Send for SwapchainGpu {}

impl SwapchainGpu {
    pub fn surface(&self) -> VkSurfaceKHR {
        self.surface
    }
}

pub struct SwapchainState {
    pub surface: VkSurfaceKHR,
    pub format: VkFormat,
    pub extent: VkExtent2D,
    pub images: Vec<VkImage>,
    gpu: Option<SwapchainGpu>,
    /// Monotonic ns before which a failed init is not retried (0 = may init).
    init_retry_at: u64,
}

unsafe impl Send for SwapchainState {}

impl SwapchainState {
    /// Detach the GPU state (teardown runs with no lock held).
    pub fn take_gpu(&mut self) -> Option<SwapchainGpu> {
        self.gpu.take()
    }
}

/// A present semaphore of a destroyed swapchain, waiting for proof that the WSI let go of it.
pub struct RetiredSem {
    sem: VkSemaphore,
    surface: VkSurfaceKHR,
    /// Successful-present counts of the surface's live swapchains at retirement.
    baseline: Vec<(VkSwapchainKHR, u64)>,
}

/// Objects that could not be freed at the moment they were released.
#[derive(Default)]
pub struct Zombies {
    gpus: Vec<SwapchainGpu>,
    sems: Vec<RetiredSem>,
}

unsafe impl Send for Zombies {}

impl Zombies {
    pub fn is_empty(&self) -> bool {
        self.gpus.is_empty() && self.sems.is_empty()
    }
}

/// Copyable device handle + dispatch table, so teardown can run with no lock held.
#[derive(Clone, Copy)]
pub struct DeviceHandle {
    pub dev: VkDevice,
    pub vt: DeviceVTable,
}

unsafe impl Send for DeviceHandle {}

pub struct OverlayDevice {
    pub dev: VkDevice,
    pub vt: DeviceVTable,
    pub mem_props: VkPhysicalDeviceMemoryProperties,
    pub queue_family_flags: Vec<VkFlags>,
    pub set_loader_data: Option<PFN_vkSetDeviceLoaderData>,
    pub queue_families: HashMap<usize, u32>,
    pub swapchains: HashMap<VkSwapchainKHR, SwapchainState>,
    pub zombies: Zombies,
    /// Presents seen on this device.
    pub presents: u64,
    /// Every live swapchain of this device (drawn on or not) and its surface.
    pub surfaces: HashMap<VkSwapchainKHR, VkSurfaceKHR>,
    /// In-game capture (ring exported to the capture daemon).
    pub capture: crate::capture::DeviceCapture,
}

/// Successful presents counted for `sc` (live swapchains only).
fn sc_presents(sc: VkSwapchainKHR) -> u64 {
    crate::frames::lookup(sc).map(|s| s.presents.load(std::sync::atomic::Ordering::Relaxed)).unwrap_or(0)
}

/// Presents completed on `surface` since `baseline` was taken (pure, unit-tested).
/// Swapchains created after the baseline count from 0; swapchains gone meanwhile count nothing.
fn surface_progress(
    live: &HashMap<VkSwapchainKHR, VkSurfaceKHR>,
    surface: VkSurfaceKHR,
    baseline: &[(VkSwapchainKHR, u64)],
    count: impl Fn(VkSwapchainKHR) -> u64,
) -> u64 {
    live.iter()
        .filter(|(_, &s)| s == surface)
        .map(|(&sc, _)| {
            let base = baseline.iter().find(|(b, _)| *b == sc).map(|(_, n)| *n).unwrap_or(0);
            count(sc).saturating_sub(base)
        })
        .sum()
}

unsafe impl Send for OverlayDevice {}

fn is_srgb_format(fmt: VkFormat) -> bool {
    matches!(
        fmt,
        VK_FORMAT_R8G8B8A8_SRGB | VK_FORMAT_B8G8R8A8_SRGB | VK_FORMAT_A8B8G8R8_SRGB_PACK32
    )
}

fn find_memory_type(
    props: &VkPhysicalDeviceMemoryProperties,
    type_bits: u32,
    required: VkFlags,
) -> Option<u32> {
    let n = (props.memoryTypeCount as usize).min(32);
    props.memoryTypes[..n]
        .iter()
        .enumerate()
        .find(|(i, t)| (type_bits & (1u32 << i)) != 0 && (t.propertyFlags & required) == required)
        .map(|(i, _)| i as u32)
}

/// Staging memory for the bg-written ring: host-visible + coherent, preferring plain system
/// RAM (not device-local BAR, where CPU writes are slow) with write-back caching.
fn find_staging_type(props: &VkPhysicalDeviceMemoryProperties, type_bits: u32) -> Option<u32> {
    const CACHED: VkFlags = 0x8;
    let req = VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT;
    let n = (props.memoryTypeCount as usize).min(32);
    let ok = |i: usize| type_bits & (1u32 << i) != 0 && props.memoryTypes[i].propertyFlags & req == req;
    let local = |i: usize| props.memoryTypes[i].propertyFlags & VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT != 0;
    let cached = |i: usize| props.memoryTypes[i].propertyFlags & CACHED != 0;
    (0..n)
        .find(|&i| ok(i) && !local(i) && cached(i))
        .or_else(|| (0..n).find(|&i| ok(i) && !local(i)))
        .or_else(|| (0..n).find(|&i| ok(i)))
        .map(|i| i as u32)
}

/// Texture capacity for content `w`x`h`: 25% headroom, rounded up to 64x32, so digit-count
/// changes and most zoom steps never reallocate.
pub fn texture_capacity(w: u32, h: u32) -> (u32, u32) {
    let w = w.max(1);
    let h = h.max(1);
    ((w + w / 4 + 63) & !63, (h + h / 4 + 31) & !31)
}

/// On-screen HUD rectangle `(x, y, w, h)` on a `sw`x`sh` swapchain (content size x `rep`,
/// anchored with the already-scaled offsets). Integer math only: quad edges land on whole
/// pixels, so nearest sampling never duplicates or skips a texel column.
pub fn hud_rect_px(sw: u32, sh: u32, l: &HudLayoutInfo) -> (u32, u32, u32, u32) {
    let rep = l.rep.max(1);
    let cw = l.w.saturating_mul(rep);
    let ch = l.h.saturating_mul(rep);
    let mx = l.off_x_px.max(0) as u32;
    let my = l.off_y_px.max(0) as u32;
    let free_x = sw.saturating_sub(cw);
    let free_y = sh.saturating_sub(ch);
    let x = match l.position {
        HudPosition::TopLeft | HudPosition::BottomLeft => mx.min(free_x),
        HudPosition::TopCenter | HudPosition::BottomCenter => free_x / 2,
        HudPosition::TopRight | HudPosition::BottomRight => free_x.saturating_sub(mx),
    };
    let y = match l.position {
        HudPosition::TopLeft | HudPosition::TopCenter | HudPosition::TopRight => my.min(free_y),
        HudPosition::BottomLeft | HudPosition::BottomCenter | HudPosition::BottomRight => {
            free_y.saturating_sub(my)
        }
    };
    (x, y, cw.min(sw - x.min(sw)), ch.min(sh - y.min(sh)))
}

impl DeviceHandle {
    /// One wait (up to `timeout_ns`) on the given fences only.
    unsafe fn wait_own_fences_once(&self, fences: &[VkFence], timeout_ns: u64) -> VkResult {
        if fences.is_empty() {
            return VK_SUCCESS;
        }
        let Some(wait) = self.vt.wait_for_fences else {
            return VK_ERROR_INITIALIZATION_FAILED;
        };
        wait(self.dev, fences.len() as u32, fences.as_ptr(), VK_TRUE, timeout_ns)
    }

    /// Wait (bounded) on the given fences only. `true` if all signaled (or the device is lost).
    unsafe fn wait_own_fences(&self, fences: &[VkFence]) -> bool {
        matches!(self.wait_own_fences_once(fences, FENCE_TIMEOUT_NS), VK_SUCCESS | VK_ERROR_DEVICE_LOST)
    }

    unsafe fn destroy_texture(&self, desc_pool: VkDescriptorPool, tex: HudTexture) {
        let vt = &self.vt;
        if tex.desc_set != 0 && desc_pool != 0 {
            if let Some(f) = vt.free_desc_sets {
                f(self.dev, desc_pool, 1, &tex.desc_set);
            }
        }
        if !tex.staging_ptr.is_null() && tex.staging_mem != 0 {
            if let Some(f) = vt.unmap_memory {
                f(self.dev, tex.staging_mem);
            }
        }
        if tex.staging_buf != 0 {
            if let Some(f) = vt.destroy_buffer {
                f(self.dev, tex.staging_buf, ptr::null());
            }
        }
        if tex.staging_mem != 0 {
            if let Some(f) = vt.free_memory {
                f(self.dev, tex.staging_mem, ptr::null());
            }
        }
        if tex.view != 0 {
            if let Some(f) = vt.destroy_image_view {
                f(self.dev, tex.view, ptr::null());
            }
        }
        if tex.img != 0 {
            if let Some(f) = vt.destroy_image {
                f(self.dev, tex.img, ptr::null());
            }
        }
        if tex.mem != 0 {
            if let Some(f) = vt.free_memory {
                f(self.dev, tex.mem, ptr::null());
            }
        }
    }

    /// # Safety
    /// `sem` must belong to this device and no pending operation may still use it.
    pub unsafe fn destroy_semaphore(&self, sem: VkSemaphore) {
        if sem != 0 {
            if let Some(f) = self.vt.destroy_semaphore {
                f(self.dev, sem, ptr::null());
            }
        }
    }

    /// Destroy everything of `gpu` right now except the present semaphores, which are returned
    /// (the WSI may still wait on them). Caller guarantees GPU completion and no bg writes.
    unsafe fn destroy_gpu_objects(&self, mut gpu: SwapchainGpu) -> Vec<VkSemaphore> {
        let vt = &self.vt;
        for s in gpu.slots.iter_mut() {
            if let Some((ring, r)) = s.region.take() {
                ring.release(r);
            }
        }
        for t in [gpu.tex.take(), gpu.next_tex.take()].into_iter().flatten() {
            self.destroy_texture(gpu.desc_pool, t);
        }
        for r in gpu.retired.drain(..) {
            self.destroy_texture(gpu.desc_pool, r.tex);
        }
        for s in &gpu.slots {
            if s.fence != 0 {
                if let Some(f) = vt.destroy_fence {
                    f(self.dev, s.fence, ptr::null());
                }
            }
        }
        if gpu.cmd_pool != 0 {
            if let Some(f) = vt.destroy_cmd_pool {
                f(self.dev, gpu.cmd_pool, ptr::null());
            }
        }
        if gpu.sampler != 0 {
            if let Some(f) = vt.destroy_sampler {
                f(self.dev, gpu.sampler, ptr::null());
            }
        }
        if gpu.pipeline != 0 {
            if let Some(f) = vt.destroy_pipeline {
                f(self.dev, gpu.pipeline, ptr::null());
            }
        }
        if gpu.pipe_layout != 0 {
            if let Some(f) = vt.destroy_pipeline_layout {
                f(self.dev, gpu.pipe_layout, ptr::null());
            }
        }
        if gpu.desc_pool != 0 {
            if let Some(f) = vt.destroy_desc_pool {
                f(self.dev, gpu.desc_pool, ptr::null());
            }
        }
        if gpu.desc_layout != 0 {
            if let Some(f) = vt.destroy_desc_set_layout {
                f(self.dev, gpu.desc_layout, ptr::null());
            }
        }
        for &fb in &gpu.framebuffers {
            if let Some(f) = vt.destroy_framebuffer {
                f(self.dev, fb, ptr::null());
            }
        }
        for &iv in &gpu.image_views {
            if let Some(f) = vt.destroy_image_view {
                f(self.dev, iv, ptr::null());
            }
        }
        if gpu.render_pass != 0 {
            if let Some(f) = vt.destroy_render_pass {
                f(self.dev, gpu.render_pass, ptr::null());
            }
        }
        std::mem::take(&mut gpu.present_sems)
    }

    /// Init-failure path: nothing was ever submitted, destroy all (semaphores included).
    unsafe fn destroy_gpu_now(&self, gpu: SwapchainGpu) {
        for sem in self.destroy_gpu_objects(gpu) {
            self.destroy_semaphore(sem);
        }
    }

    /// Stop the bg thread from writing into any staging ring of `gpu` (cheap, never blocks).
    pub fn retire_rings(gpu: &SwapchainGpu) {
        for t in [gpu.tex.as_ref(), gpu.next_tex.as_ref()].into_iter().flatten() {
            if let Some(r) = &t.ring {
                r.retire();
            }
        }
        for r in &gpu.retired {
            if let Some(ring) = &r.tex.ring {
                ring.retire();
            }
        }
    }

    /// Some staging ring of `gpu` is being written by the bg thread at this instant.
    fn rings_writing(gpu: &SwapchainGpu) -> bool {
        let w = |t: &HudTexture| t.ring.as_ref().is_some_and(|r| r.writing());
        [gpu.tex.as_ref(), gpu.next_tex.as_ref()].into_iter().flatten().any(w) || gpu.retired.iter().any(|r| w(&r.tex))
    }

    fn rings_reapable(gpu: &SwapchainGpu) -> bool {
        let tex_ok = |t: &HudTexture| t.ring.as_ref().is_none_or(|r| r.reapable());
        [gpu.tex.as_ref(), gpu.next_tex.as_ref()].into_iter().flatten().all(tex_ok)
            && gpu.retired.iter().all(|r| tex_ok(&r.tex))
    }

    /// Wait for this overlay's own submissions on `gpu` (never `vkDeviceWaitIdle`, which would
    /// race the game's submit threads) for at most `total_ns` ([`UNTIL_DONE`] = to the end).
    /// Device loss counts as done; `false` = not proven done.
    ///
    /// # Safety
    /// `gpu` must belong to this device.
    pub unsafe fn wait_gpu_done(&self, gpu: &mut SwapchainGpu, total_ns: u64) -> bool {
        let pending: Vec<VkFence> = gpu.slots.iter().filter(|s| s.pending_serial != 0 && s.fence != 0).map(|s| s.fence).collect();
        if !wait_until(total_ns, || self.wait_own_fences_once(&pending, FENCE_TIMEOUT_NS)) {
            return false;
        }
        for s in gpu.slots.iter_mut() {
            s.pending_serial = 0;
            if let Some((ring, r)) = s.region.take() {
                ring.release(r);
            }
        }
        true
    }

    /// # Safety
    /// `gpu` must belong to this device.
    pub unsafe fn wait_gpu_idle(&self, gpu: &mut SwapchainGpu) -> bool {
        let pending: Vec<VkFence> = gpu
            .slots
            .iter()
            .filter(|s| s.pending_serial != 0 && s.fence != 0)
            .map(|s| s.fence)
            .collect();
        if !self.wait_own_fences(&pending) {
            return false;
        }
        for s in gpu.slots.iter_mut() {
            s.pending_serial = 0;
            if let Some((ring, r)) = s.region.take() {
                ring.release(r);
            }
        }
        true
    }

    /// Free `gpu` if its submissions are complete and no bg write is in progress; otherwise
    /// hand it back so the caller retains it (`Zombies`). Present semaphores go to `sems_out`.
    ///
    /// # Safety
    /// `gpu` must belong to this device and be detached from every map.
    pub unsafe fn try_free_gpu(&self, mut gpu: SwapchainGpu, sems_out: &mut Vec<VkSemaphore>) -> Result<(), Box<SwapchainGpu>> {
        Self::retire_rings(&gpu);
        if !self.wait_gpu_idle(&mut gpu) || !Self::rings_reapable(&gpu) {
            return Err(Box::new(gpu));
        }
        sems_out.extend(self.destroy_gpu_objects(gpu));
        Ok(())
    }
}

impl OverlayDevice {
    pub fn handle(&self) -> DeviceHandle {
        DeviceHandle {
            dev: self.dev,
            vt: self.vt,
        }
    }

    pub fn register_queue(&mut self, queue: VkQueue, family: u32) {
        if !queue.is_null() {
            self.queue_families.insert(queue as usize, family);
        }
    }

    fn is_gfx_family(&self, qf: u32) -> bool {
        self.queue_family_flags
            .get(qf as usize)
            .is_some_and(|&fl| fl & VK_QUEUE_GRAPHICS_BIT != 0)
    }

    /// First graphics queue the application retrieved (lowest family, then lowest handle).
    fn guess_present_queue(&self) -> Option<(VkQueue, u32)> {
        self.queue_families
            .iter()
            .filter(|(_, &qf)| self.is_gfx_family(qf))
            .min_by_key(|(&q, &qf)| (qf, q))
            .map(|(&q, &qf)| (q as VkQueue, qf))
    }

    /// Record a new overlay-eligible swapchain and build its pipeline/framebuffers right away,
    /// so the first visible frame (possibly much later, mid-match) does no heavy work.
    ///
    /// # Safety
    /// `swapchain` must be a live swapchain created on this device.
    pub unsafe fn register_swapchain(
        &mut self,
        swapchain: VkSwapchainKHR,
        surface: VkSurfaceKHR,
        format: VkFormat,
        extent: VkExtent2D,
    ) {
        let Some(get_imgs) = self.vt.get_swapchain_images else {
            return;
        };
        let mut count: u32 = 0;
        if get_imgs(self.dev, swapchain, &mut count, ptr::null_mut()) != VK_SUCCESS || count == 0 {
            return;
        }
        let mut images = vec![0u64; count as usize];
        if get_imgs(self.dev, swapchain, &mut count, images.as_mut_ptr()) != VK_SUCCESS {
            return;
        }
        images.truncate(count as usize);
        let mut st = SwapchainState {
            surface,
            format,
            extent,
            images,
            gpu: None,
            init_retry_at: 0,
        };
        if let Some((q, qf)) = self.guess_present_queue() {
            st.gpu = self.init_swapchain_gpu(&st, q, qf);
            if let Some(gpu) = st.gpu.as_mut() {
                // Size the first texture for what the bg thread last published (if anything).
                let hint = unpack_layout(crate::recorder::hud_layout_bits())
                    .map(|l| (l.w, l.h))
                    .unwrap_or((512, 384));
                gpu.tex = self.create_texture(gpu, hint.0, hint.1);
            }
        }
        self.swapchains.insert(swapchain, st);
    }

    /// Detach a swapchain's state (cheap, under the device lock). Its staging rings are retired
    /// at once so the bg thread stops writing into them.
    pub fn take_swapchain(&mut self, swapchain: VkSwapchainKHR) -> Option<SwapchainState> {
        let st = self.swapchains.remove(&swapchain)?;
        if let Some(g) = st.gpu.as_ref() {
            DeviceHandle::retire_rings(g);
        }
        Some(st)
    }

    /// Free retained objects that became free. Never blocks (fence waits use timeout 0 here).
    ///
    /// # Safety
    /// Device lock held; device alive.
    pub unsafe fn reap_zombies(&mut self) {
        if self.zombies.is_empty() {
            return;
        }
        let h = self.handle();
        let surfaces = &self.surfaces;
        let (aged, keep): (Vec<_>, Vec<_>) = std::mem::take(&mut self.zombies.sems).into_iter().partition(|r| {
            surface_progress(surfaces, r.surface, &r.baseline, sc_presents) >= SEM_RETIRE_SURFACE_PRESENTS
        });
        self.zombies.sems = keep;
        for r in aged {
            h.destroy_semaphore(r.sem);
        }
        let mut still = Vec::new();
        for mut gpu in std::mem::take(&mut self.zombies.gpus) {
            let surface = gpu.surface;
            let done = gpu
                .slots
                .iter()
                .all(|s| s.pending_serial == 0 || h.fence_signaled(s.fence));
            if done {
                for s in gpu.slots.iter_mut() {
                    s.pending_serial = 0;
                }
            }
            if done && DeviceHandle::rings_reapable(&gpu) {
                let mut sems = Vec::new();
                match h.try_free_gpu(gpu, &mut sems) {
                    Ok(()) => self.retain_semaphores(surface, sems),
                    Err(g) => still.push(*g),
                }
            } else {
                still.push(gpu);
            }
        }
        self.zombies.gpus = still;
    }

    /// Stop the bg thread from starting any write into this device's staging rings.
    pub fn retire_all_rings(&self) {
        for st in self.swapchains.values() {
            if let Some(g) = st.gpu.as_ref() {
                DeviceHandle::retire_rings(g);
            }
        }
        for g in &self.zombies.gpus {
            DeviceHandle::retire_rings(g);
        }
    }

    /// Retain a swapchain's GPU state that could not be freed yet.
    pub fn retain_gpu(&mut self, gpu: SwapchainGpu) {
        self.zombies.gpus.push(gpu);
    }

    /// Retain present semaphores of a destroyed swapchain that presented to `surface`.
    pub fn retain_semaphores(&mut self, surface: VkSurfaceKHR, sems: Vec<VkSemaphore>) {
        if sems.is_empty() {
            return;
        }
        let baseline: Vec<(VkSwapchainKHR, u64)> = self
            .surfaces
            .iter()
            .filter(|(_, &s)| s == surface)
            .map(|(&sc, _)| (sc, sc_presents(sc)))
            .collect();
        self.zombies.sems.extend(sems.into_iter().map(|sem| RetiredSem {
            sem,
            surface,
            baseline: baseline.clone(),
        }));
    }

    /// Retain the present semaphores of a capture ring copying out of `sc` (they may still be
    /// waited on by the WSI: freed once later presents on the same surface prove them free).
    pub fn retain_capture_semaphores(&mut self, sc: VkSwapchainKHR, sems: Vec<VkSemaphore>) {
        let surface = self.surfaces.get(&sc).copied().unwrap_or(0);
        self.retain_semaphores(surface, sems);
    }

    /// A swapchain was created (any swapchain of this device, drawn on or not).
    pub fn note_swapchain_surface(&mut self, sc: VkSwapchainKHR, surface: VkSurfaceKHR) {
        self.surfaces.insert(sc, surface);
    }

    /// A swapchain is going away: returns the surface it presented to.
    pub fn forget_swapchain_surface(&mut self, sc: VkSwapchainKHR) -> VkSurfaceKHR {
        self.surfaces.remove(&sc).unwrap_or(0)
    }

    /// `vkDestroyDevice`: the application has idled the device. Free everything we own; staging
    /// rings still being written by the bg thread are waited for (bounded), never unmapped
    /// under it.
    ///
    /// # Safety
    /// Must only be called from `vkDestroyDevice` before the next layer destroys the device.
    pub unsafe fn destroy_all(&mut self) {
        let h = self.handle();
        // Normally gone already (every swapchain is destroyed before the device).
        if let Some(r) = self.capture.ring.take() {
            crate::capture_client::ring_retired(r.gen);
            if let Some(sems) = r.retire(&h, UNTIL_DONE) {
                for s in sems {
                    h.destroy_semaphore(s);
                }
            }
        }
        let mut gpus: Vec<SwapchainGpu> = self.swapchains.drain().filter_map(|(_, mut st)| st.gpu.take()).collect();
        gpus.append(&mut self.zombies.gpus);
        self.surfaces.clear();
        for g in &gpus {
            DeviceHandle::retire_rings(g);
        }
        // Every swapchain of the device is destroyed at this point, which ends its presentation
        // queue: the retained present semaphores can go.
        let mut sems: Vec<VkSemaphore> = self.zombies.sems.drain(..).map(|r| r.sem).collect();
        for mut gpu in gpus {
            let _ = h.wait_gpu_idle(&mut gpu);
            for s in gpu.slots.iter_mut() {
                s.pending_serial = 0;
            }
            // The driver unmaps and frees every allocation of the device right after this
            // returns, so a bg memcpy into a mapped staging region must be finished first. Its
            // rings are retired, so no new copy can start; one already running is a finite
            // memcpy with no lock inside, so this wait always ends (the bg thread was given a
            // normal CPU share for it).
            let t0 = crate::recorder::monotonic_ns();
            let mut warned = false;
            while DeviceHandle::rings_writing(&gpu) {
                if !warned && crate::recorder::monotonic_ns().saturating_sub(t0) > STAGING_SLOW_NS {
                    eprintln!("nfua-hud: waiting for a staging write to finish before vkDestroyDevice");
                    warned = true;
                }
                std::thread::sleep(std::time::Duration::from_micros(200));
            }
            if DeviceHandle::rings_reapable(&gpu) {
                sems.extend(h.destroy_gpu_objects(gpu));
            } else {
                // Regions still marked in flight on the GPU (the app idled the device, but our
                // fence wait timed out). No CPU access remains; the driver's device teardown
                // frees their memory.
                std::mem::forget(gpu);
            }
        }
        for s in sems {
            h.destroy_semaphore(s);
        }
    }

    unsafe fn init_swapchain_gpu(
        &self,
        sc: &SwapchainState,
        queue: VkQueue,
        queue_family: u32,
    ) -> Option<SwapchainGpu> {
        let vt = &self.vt;
        let create_rp = vt.create_render_pass?;
        let create_iv = vt.create_image_view?;
        let create_fb = vt.create_framebuffer?;
        let create_smp = vt.create_sampler?;
        let create_sm = vt.create_shader_module?;
        let destroy_sm = vt.destroy_shader_module?;
        let create_dsl = vt.create_desc_set_layout?;
        let create_dp = vt.create_desc_pool?;
        let create_pl = vt.create_pipeline_layout?;
        let create_gp = vt.create_graphics_pipelines?;
        let create_cp = vt.create_cmd_pool?;
        let alloc_cb = vt.alloc_cmd_bufs?;
        let create_fence = vt.create_fence?;
        let create_sem = vt.create_semaphore?;
        // Layer-allocated command buffers MUST get the loader's dispatch pointer, or every layer
        // below us that maps dispatchable handles to its device data (validation, capture
        // layers) cannot find them. Without the callback: no overlay drawing at all.
        let set_loader_data = self.set_loader_data?;
        // Required later for texture work; fail early rather than mid-game.
        vt.free_desc_sets?;
        vt.alloc_desc_sets?;
        vt.update_desc_sets?;

        let mut res = SwapchainGpu {
            pinned_queue: queue,
            pinned_qf: queue_family,
            render_pass: 0,
            image_views: Vec::new(),
            framebuffers: Vec::new(),
            present_sems: Vec::new(),
            desc_layout: 0,
            desc_pool: 0,
            pipe_layout: 0,
            pipeline: 0,
            sampler: 0,
            cmd_pool: 0,
            slots: Vec::new(),
            slot_idx: 0,
            next_serial: 1,
            tex: None,
            next_tex: None,
            retired: Vec::new(),
            surface: sc.surface,
        };

        macro_rules! check {
            ($expr:expr) => {
                if $expr != VK_SUCCESS {
                    self.handle().destroy_gpu_now(res);
                    return None;
                }
            };
        }

        // 1. RenderPass: LOAD existing swapchain color, blend HUD, keep PRESENT_SRC_KHR
        let att = VkAttachmentDescription {
            flags: 0,
            format: sc.format,
            samples: 1,
            loadOp: VK_ATTACHMENT_LOAD_OP_LOAD,
            storeOp: VK_ATTACHMENT_STORE_OP_STORE,
            stencilLoadOp: VK_ATTACHMENT_LOAD_OP_DONT_CARE,
            stencilStoreOp: VK_ATTACHMENT_STORE_OP_DONT_CARE,
            initialLayout: VK_IMAGE_LAYOUT_PRESENT_SRC_KHR,
            finalLayout: VK_IMAGE_LAYOUT_PRESENT_SRC_KHR,
        };
        let color_ref = VkAttachmentReference {
            attachment: 0,
            layout: VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL,
        };
        let subpass = VkSubpassDescription {
            flags: 0,
            pipelineBindPoint: VK_PIPELINE_BIND_POINT_GRAPHICS,
            inputAttachmentCount: 0,
            pInputAttachments: ptr::null(),
            colorAttachmentCount: 1,
            pColorAttachments: &color_ref,
            pResolveAttachments: ptr::null(),
            pDepthStencilAttachment: ptr::null(),
            preserveAttachmentCount: 0,
            pPreserveAttachments: ptr::null(),
        };
        let dep = VkSubpassDependency {
            srcSubpass: VK_SUBPASS_EXTERNAL,
            dstSubpass: 0,
            // Whatever the game did to this image last (render, compute, copy, possibly with no
            // wait semaphore on the same queue) is complete and visible before we load it.
            srcStageMask: VK_PIPELINE_STAGE_ALL_COMMANDS_BIT,
            dstStageMask: VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT,
            srcAccessMask: VK_ACCESS_MEMORY_WRITE_BIT,
            dstAccessMask: VK_ACCESS_COLOR_ATTACHMENT_READ_BIT
                | VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT,
            dependencyFlags: 0,
        };
        let rp_ci = VkRenderPassCreateInfo {
            sType: VK_STRUCTURE_TYPE_RENDER_PASS_CREATE_INFO,
            pNext: ptr::null(),
            flags: 0,
            attachmentCount: 1,
            pAttachments: &att,
            subpassCount: 1,
            pSubpasses: &subpass,
            dependencyCount: 1,
            pDependencies: &dep,
        };
        check!(create_rp(self.dev, &rp_ci, ptr::null(), &mut res.render_pass));

        // 2. Per-swapchain-image ImageView + Framebuffer
        for &img in &sc.images {
            let iv_ci = VkImageViewCreateInfo {
                sType: VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO,
                pNext: ptr::null(),
                flags: 0,
                image: img,
                viewType: VK_IMAGE_VIEW_TYPE_2D,
                format: sc.format,
                components: VkComponentMapping {
                    r: VK_COMPONENT_SWIZZLE_IDENTITY,
                    g: VK_COMPONENT_SWIZZLE_IDENTITY,
                    b: VK_COMPONENT_SWIZZLE_IDENTITY,
                    a: VK_COMPONENT_SWIZZLE_IDENTITY,
                },
                subresourceRange: VkImageSubresourceRange {
                    aspectMask: VK_IMAGE_ASPECT_COLOR_BIT,
                    baseMipLevel: 0,
                    levelCount: 1,
                    baseArrayLayer: 0,
                    layerCount: 1,
                },
            };
            let mut iv: VkImageView = 0;
            check!(create_iv(self.dev, &iv_ci, ptr::null(), &mut iv));
            res.image_views.push(iv);

            let fb_ci = VkFramebufferCreateInfo {
                sType: VK_STRUCTURE_TYPE_FRAMEBUFFER_CREATE_INFO,
                pNext: ptr::null(),
                flags: 0,
                renderPass: res.render_pass,
                attachmentCount: 1,
                pAttachments: &iv,
                width: sc.extent.width,
                height: sc.extent.height,
                layers: 1,
            };
            let mut fb: VkFramebuffer = 0;
            check!(create_fb(self.dev, &fb_ci, ptr::null(), &mut fb));
            res.framebuffers.push(fb);
        }

        // 3. Nearest Sampler (strict 1:1 hard pixels!)
        let smp_ci = VkSamplerCreateInfo {
            sType: VK_STRUCTURE_TYPE_SAMPLER_CREATE_INFO,
            pNext: ptr::null(),
            flags: 0,
            magFilter: VK_FILTER_NEAREST,
            minFilter: VK_FILTER_NEAREST,
            mipmapMode: VK_SAMPLER_MIPMAP_MODE_NEAREST,
            addressModeU: VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE,
            addressModeV: VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE,
            addressModeW: VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE,
            mipLodBias: 0.0,
            anisotropyEnable: VK_FALSE,
            maxAnisotropy: 1.0,
            compareEnable: VK_FALSE,
            compareOp: 0,
            minLod: 0.0,
            maxLod: 0.0,
            borderColor: 0,
            unnormalizedCoordinates: VK_FALSE,
        };
        check!(create_smp(self.dev, &smp_ci, ptr::null(), &mut res.sampler));

        // 6. Descriptor Set Layout + Pool (one set per HUD texture, freed individually)
        let binding = VkDescriptorSetLayoutBinding {
            binding: 0,
            descriptorType: VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER,
            descriptorCount: 1,
            stageFlags: VK_SHADER_STAGE_FRAGMENT_BIT,
            pImmutableSamplers: ptr::null(),
        };
        let dsl_ci = VkDescriptorSetLayoutCreateInfo {
            sType: VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO,
            pNext: ptr::null(),
            flags: 0,
            bindingCount: 1,
            pBindings: &binding,
        };
        check!(create_dsl(self.dev, &dsl_ci, ptr::null(), &mut res.desc_layout));

        let pool_size = VkDescriptorPoolSize {
            ty: VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER,
            descriptorCount: MAX_TEX_SETS,
        };
        let dp_ci = VkDescriptorPoolCreateInfo {
            sType: VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO,
            pNext: ptr::null(),
            flags: VK_DESCRIPTOR_POOL_CREATE_FREE_DESCRIPTOR_SET_BIT,
            maxSets: MAX_TEX_SETS,
            poolSizeCount: 1,
            pPoolSizes: &pool_size,
        };
        check!(create_dp(self.dev, &dp_ci, ptr::null(), &mut res.desc_pool));

        // 7. Pipeline Layout + Graphics Pipeline
        let pc_range = VkPushConstantRange {
            stageFlags: VK_SHADER_STAGE_VERTEX_BIT | VK_SHADER_STAGE_FRAGMENT_BIT,
            offset: 0,
            size: std::mem::size_of::<PushConst>() as u32,
        };
        let pl_ci = VkPipelineLayoutCreateInfo {
            sType: VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO,
            pNext: ptr::null(),
            flags: 0,
            setLayoutCount: 1,
            pSetLayouts: &res.desc_layout,
            pushConstantRangeCount: 1,
            pPushConstantRanges: &pc_range,
        };
        check!(create_pl(self.dev, &pl_ci, ptr::null(), &mut res.pipe_layout));

        let mut vert_mod: VkShaderModule = 0;
        let mut frag_mod: VkShaderModule = 0;
        let v_ci = VkShaderModuleCreateInfo {
            sType: VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO,
            pNext: ptr::null(),
            flags: 0,
            codeSize: VERT_SPV.len() * 4,
            pCode: VERT_SPV.as_ptr(),
        };
        let f_ci = VkShaderModuleCreateInfo {
            sType: VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO,
            pNext: ptr::null(),
            flags: 0,
            codeSize: FRAG_SPV.len() * 4,
            pCode: FRAG_SPV.as_ptr(),
        };
        if create_sm(self.dev, &v_ci, ptr::null(), &mut vert_mod) != VK_SUCCESS
            || create_sm(self.dev, &f_ci, ptr::null(), &mut frag_mod) != VK_SUCCESS
        {
            if vert_mod != 0 {
                destroy_sm(self.dev, vert_mod, ptr::null());
            }
            if frag_mod != 0 {
                destroy_sm(self.dev, frag_mod, ptr::null());
            }
            self.handle().destroy_gpu_now(res);
            return None;
        }

        let stages = [
            VkPipelineShaderStageCreateInfo {
                sType: VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO,
                pNext: ptr::null(),
                flags: 0,
                stage: VK_SHADER_STAGE_VERTEX_BIT,
                module: vert_mod,
                pName: c"main".as_ptr(),
                pSpecializationInfo: ptr::null(),
            },
            VkPipelineShaderStageCreateInfo {
                sType: VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO,
                pNext: ptr::null(),
                flags: 0,
                stage: VK_SHADER_STAGE_FRAGMENT_BIT,
                module: frag_mod,
                pName: c"main".as_ptr(),
                pSpecializationInfo: ptr::null(),
            },
        ];
        let vtx_in = VkPipelineVertexInputStateCreateInfo {
            sType: VK_STRUCTURE_TYPE_PIPELINE_VERTEX_INPUT_STATE_CREATE_INFO,
            pNext: ptr::null(),
            flags: 0,
            vertexBindingDescriptionCount: 0,
            pVertexBindingDescriptions: ptr::null(),
            vertexAttributeDescriptionCount: 0,
            pVertexAttributeDescriptions: ptr::null(),
        };
        let ia = VkPipelineInputAssemblyStateCreateInfo {
            sType: VK_STRUCTURE_TYPE_PIPELINE_INPUT_ASSEMBLY_STATE_CREATE_INFO,
            pNext: ptr::null(),
            flags: 0,
            topology: VK_PRIMITIVE_TOPOLOGY_TRIANGLE_STRIP,
            primitiveRestartEnable: VK_FALSE,
        };
        let vp = VkPipelineViewportStateCreateInfo {
            sType: VK_STRUCTURE_TYPE_PIPELINE_VIEWPORT_STATE_CREATE_INFO,
            pNext: ptr::null(),
            flags: 0,
            viewportCount: 1,
            pViewports: ptr::null(),
            scissorCount: 1,
            pScissors: ptr::null(),
        };
        let rast = VkPipelineRasterizationStateCreateInfo {
            sType: VK_STRUCTURE_TYPE_PIPELINE_RASTERIZATION_STATE_CREATE_INFO,
            pNext: ptr::null(),
            flags: 0,
            depthClampEnable: VK_FALSE,
            rasterizerDiscardEnable: VK_FALSE,
            polygonMode: VK_POLYGON_MODE_FILL,
            cullMode: VK_CULL_MODE_NONE,
            frontFace: VK_FRONT_FACE_COUNTER_CLOCKWISE,
            depthBiasEnable: VK_FALSE,
            depthBiasConstantFactor: 0.0,
            depthBiasClamp: 0.0,
            depthBiasSlopeFactor: 0.0,
            lineWidth: 1.0,
        };
        let msaa = VkPipelineMultisampleStateCreateInfo {
            sType: VK_STRUCTURE_TYPE_PIPELINE_MULTISAMPLE_STATE_CREATE_INFO,
            pNext: ptr::null(),
            flags: 0,
            rasterizationSamples: 1,
            sampleShadingEnable: VK_FALSE,
            minSampleShading: 1.0,
            pSampleMask: ptr::null(),
            alphaToCoverageEnable: VK_FALSE,
            alphaToOneEnable: VK_FALSE,
        };
        let blend_att = VkPipelineColorBlendAttachmentState {
            blendEnable: VK_TRUE,
            srcColorBlendFactor: VK_BLEND_FACTOR_SRC_ALPHA,
            dstColorBlendFactor: VK_BLEND_FACTOR_ONE_MINUS_SRC_ALPHA,
            colorBlendOp: VK_BLEND_OP_ADD,
            srcAlphaBlendFactor: VK_BLEND_FACTOR_ONE,
            dstAlphaBlendFactor: VK_BLEND_FACTOR_ONE_MINUS_SRC_ALPHA,
            alphaBlendOp: VK_BLEND_OP_ADD,
            colorWriteMask: VK_COLOR_COMPONENT_RGBA_BITS,
        };
        let blend = VkPipelineColorBlendStateCreateInfo {
            sType: VK_STRUCTURE_TYPE_PIPELINE_COLOR_BLEND_STATE_CREATE_INFO,
            pNext: ptr::null(),
            flags: 0,
            logicOpEnable: VK_FALSE,
            logicOp: 0,
            attachmentCount: 1,
            pAttachments: &blend_att,
            blendConstants: [0.0; 4],
        };
        let dyn_states = [VK_DYNAMIC_STATE_VIEWPORT, VK_DYNAMIC_STATE_SCISSOR];
        let dyn_st = VkPipelineDynamicStateCreateInfo {
            sType: VK_STRUCTURE_TYPE_PIPELINE_DYNAMIC_STATE_CREATE_INFO,
            pNext: ptr::null(),
            flags: 0,
            dynamicStateCount: 2,
            pDynamicStates: dyn_states.as_ptr(),
        };
        let gp_ci = VkGraphicsPipelineCreateInfo {
            sType: VK_STRUCTURE_TYPE_GRAPHICS_PIPELINE_CREATE_INFO,
            pNext: ptr::null(),
            flags: 0,
            stageCount: 2,
            pStages: stages.as_ptr(),
            pVertexInputState: &vtx_in,
            pInputAssemblyState: &ia,
            pTessellationState: ptr::null(),
            pViewportState: &vp,
            pRasterizationState: &rast,
            pMultisampleState: &msaa,
            pDepthStencilState: ptr::null(),
            pColorBlendState: &blend,
            pDynamicState: &dyn_st,
            layout: res.pipe_layout,
            renderPass: res.render_pass,
            subpass: 0,
            basePipelineHandle: 0,
            basePipelineIndex: -1,
        };
        let pipe_res = create_gp(self.dev, 0, 1, &gp_ci, ptr::null(), &mut res.pipeline);
        destroy_sm(self.dev, vert_mod, ptr::null());
        destroy_sm(self.dev, frag_mod, ptr::null());
        check!(pipe_res);

        // 8. Command Pool + 4 Frame Slots (CmdBuf, Fence) + 1 present semaphore per image
        let cp_ci = VkCommandPoolCreateInfo {
            sType: VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO,
            pNext: ptr::null(),
            flags: VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT,
            queueFamilyIndex: queue_family,
        };
        check!(create_cp(self.dev, &cp_ci, ptr::null(), &mut res.cmd_pool));

        let mut cmds = [ptr::null_mut(); FRAME_SLOTS];
        let cb_ai = VkCommandBufferAllocateInfo {
            sType: VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO,
            pNext: ptr::null(),
            commandPool: res.cmd_pool,
            level: VK_COMMAND_BUFFER_LEVEL_PRIMARY,
            commandBufferCount: FRAME_SLOTS as u32,
        };
        check!(alloc_cb(self.dev, &cb_ai, cmds.as_mut_ptr()));

        let fence_ci = VkFenceCreateInfo {
            sType: VK_STRUCTURE_TYPE_FENCE_CREATE_INFO,
            pNext: ptr::null(),
            flags: VK_FENCE_CREATE_SIGNALED_BIT,
        };
        let sem_ci = VkSemaphoreCreateInfo {
            sType: VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO,
            pNext: ptr::null(),
            flags: 0,
        };

        for _ in 0..sc.images.len() {
            let mut sem: VkSemaphore = 0;
            check!(create_sem(self.dev, &sem_ci, ptr::null(), &mut sem));
            res.present_sems.push(sem);
        }

        for cmd in cmds {
            // Required by the loader spec for layer-allocated dispatchable handles.
            if set_loader_data(self.dev, cmd) != VK_SUCCESS {
                self.handle().destroy_gpu_now(res);
                return None;
            }
            let mut fence: VkFence = 0;
            check!(create_fence(self.dev, &fence_ci, ptr::null(), &mut fence));
            res.slots.push(FrameSlot {
                cmd,
                fence,
                pending_serial: 0,
                region: None,
            });
        }

        Some(res)
    }

    /// Create a HUD texture for content up to `w`x`h` (with headroom) plus its staging ring.
    unsafe fn create_texture(&self, gpu: &SwapchainGpu, w: u32, h: u32) -> Option<HudTexture> {
        let vt = &self.vt;
        let create_img = vt.create_image?;
        let get_img_req = vt.get_image_mem_req?;
        let bind_img_mem = vt.bind_image_mem?;
        let create_buf = vt.create_buffer?;
        let get_buf_req = vt.get_buffer_mem_req?;
        let bind_buf_mem = vt.bind_buffer_mem?;
        let alloc_mem = vt.allocate_memory?;
        let map_mem = vt.map_memory?;
        let create_iv = vt.create_image_view?;
        let alloc_ds = vt.alloc_desc_sets?;
        let update_ds = vt.update_desc_sets?;

        let (cap_w, cap_h) = texture_capacity(w, h);
        let region_bytes = ((cap_w as usize) * (cap_h as usize) * 4 + 255) & !255;
        let mut tex = HudTexture {
            cap_w,
            cap_h,
            img: 0,
            mem: 0,
            view: 0,
            desc_set: 0,
            staging_buf: 0,
            staging_mem: 0,
            staging_ptr: ptr::null_mut(),
            ring: None,
            registered: false,
            initialized: false,
            last_gen: 0,
            layout: None,
        };
        let h = self.handle();
        let pool = gpu.desc_pool;
        macro_rules! check {
            ($expr:expr) => {
                if $expr != VK_SUCCESS {
                    h.destroy_texture(pool, tex);
                    return None;
                }
            };
        }

        let img_ci = VkImageCreateInfo {
            sType: VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO,
            pNext: ptr::null(),
            flags: 0,
            imageType: VK_IMAGE_TYPE_2D,
            format: VK_FORMAT_R8G8B8A8_UNORM,
            extent: VkExtent3D {
                width: cap_w,
                height: cap_h,
                depth: 1,
            },
            mipLevels: 1,
            arrayLayers: 1,
            samples: 1,
            tiling: VK_IMAGE_TILING_OPTIMAL,
            usage: VK_IMAGE_USAGE_TRANSFER_DST_BIT | VK_IMAGE_USAGE_SAMPLED_BIT,
            sharingMode: VK_SHARING_MODE_EXCLUSIVE,
            queueFamilyIndexCount: 0,
            pQueueFamilyIndices: ptr::null(),
            initialLayout: VK_IMAGE_LAYOUT_UNDEFINED,
        };
        check!(create_img(self.dev, &img_ci, ptr::null(), &mut tex.img));

        let mut img_req = VkMemoryRequirements::default();
        get_img_req(self.dev, tex.img, &mut img_req);
        let Some(img_mem_idx) =
            find_memory_type(&self.mem_props, img_req.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT)
                .or_else(|| find_memory_type(&self.mem_props, img_req.memoryTypeBits, 0))
        else {
            h.destroy_texture(pool, tex);
            return None;
        };
        let img_alloc = VkMemoryAllocateInfo {
            sType: VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
            pNext: ptr::null(),
            allocationSize: img_req.size,
            memoryTypeIndex: img_mem_idx,
        };
        check!(alloc_mem(self.dev, &img_alloc, ptr::null(), &mut tex.mem));
        check!(bind_img_mem(self.dev, tex.img, tex.mem, 0));

        let tex_iv_ci = VkImageViewCreateInfo {
            sType: VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO,
            pNext: ptr::null(),
            flags: 0,
            image: tex.img,
            viewType: VK_IMAGE_VIEW_TYPE_2D,
            format: VK_FORMAT_R8G8B8A8_UNORM,
            components: VkComponentMapping::default(),
            subresourceRange: VkImageSubresourceRange {
                aspectMask: VK_IMAGE_ASPECT_COLOR_BIT,
                baseMipLevel: 0,
                levelCount: 1,
                baseArrayLayer: 0,
                layerCount: 1,
            },
        };
        check!(create_iv(self.dev, &tex_iv_ci, ptr::null(), &mut tex.view));

        // Persistently mapped staging: REGIONS ranges the bg thread writes finished frames into.
        let buf_bytes = (region_bytes * REGIONS) as u64;
        let buf_ci = VkBufferCreateInfo {
            sType: VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO,
            pNext: ptr::null(),
            flags: 0,
            size: buf_bytes,
            usage: VK_BUFFER_USAGE_TRANSFER_SRC_BIT,
            sharingMode: VK_SHARING_MODE_EXCLUSIVE,
            queueFamilyIndexCount: 0,
            pQueueFamilyIndices: ptr::null(),
        };
        check!(create_buf(self.dev, &buf_ci, ptr::null(), &mut tex.staging_buf));

        let mut buf_req = VkMemoryRequirements::default();
        get_buf_req(self.dev, tex.staging_buf, &mut buf_req);
        let Some(stg_mem_idx) = find_staging_type(&self.mem_props, buf_req.memoryTypeBits) else {
            h.destroy_texture(pool, tex);
            return None;
        };
        let stg_alloc = VkMemoryAllocateInfo {
            sType: VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
            pNext: ptr::null(),
            allocationSize: buf_req.size,
            memoryTypeIndex: stg_mem_idx,
        };
        check!(alloc_mem(self.dev, &stg_alloc, ptr::null(), &mut tex.staging_mem));
        check!(bind_buf_mem(self.dev, tex.staging_buf, tex.staging_mem, 0));

        let mut mapped: *mut c_void = ptr::null_mut();
        check!(map_mem(self.dev, tex.staging_mem, 0, buf_bytes, 0, &mut mapped));
        if mapped.is_null() {
            h.destroy_texture(pool, tex);
            return None;
        }
        tex.staging_ptr = mapped as *mut u8;
        tex.ring = Some(UploadRing::new(tex.staging_ptr, region_bytes));

        let ds_ai = VkDescriptorSetAllocateInfo {
            sType: VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO,
            pNext: ptr::null(),
            descriptorPool: gpu.desc_pool,
            descriptorSetCount: 1,
            pSetLayouts: &gpu.desc_layout,
        };
        check!(alloc_ds(self.dev, &ds_ai, &mut tex.desc_set));
        let img_info = VkDescriptorImageInfo {
            sampler: gpu.sampler,
            imageView: tex.view,
            imageLayout: VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,
        };
        let write_ds = VkWriteDescriptorSet {
            sType: VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET,
            pNext: ptr::null(),
            dstSet: tex.desc_set,
            dstBinding: 0,
            dstArrayElement: 0,
            descriptorCount: 1,
            descriptorType: VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER,
            pImageInfo: &img_info,
            pBufferInfo: ptr::null(),
            pTexelBufferView: ptr::null(),
        };
        update_ds(self.dev, 1, &write_ds, 0, ptr::null());
        Some(tex)
    }

    /// Free retired textures whose last possible readers have completed and whose staging ring
    /// is no longer written.
    unsafe fn collect_retired(&self, gpu: &mut SwapchainGpu) {
        if gpu.retired.is_empty() {
            return;
        }
        let h = self.handle();
        let mut i = 0;
        while i < gpu.retired.len() {
            let r = &gpu.retired[i];
            let gpu_done = r
                .waits
                .iter()
                .zip(gpu.slots.iter())
                .all(|(&w, s)| w == 0 || s.pending_serial != w);
            let ring_done = r.tex.ring.as_ref().is_none_or(|x| x.reapable());
            if gpu_done && ring_done {
                let r = gpu.retired.swap_remove(i);
                h.destroy_texture(gpu.desc_pool, r.tex);
            } else {
                i += 1;
            }
        }
    }

    fn retire_texture(gpu: &mut SwapchainGpu, tex: HudTexture) {
        if let Some(r) = &tex.ring {
            r.retire();
        }
        let mut waits = [0u64; FRAME_SLOTS];
        for (w, s) in waits.iter_mut().zip(gpu.slots.iter()) {
            *w = s.pending_serial;
        }
        gpu.retired.push(RetiredTexture { tex, waits });
    }

    /// Make sure the bg thread can feed `tex` (registration never blocks: retried next frame).
    fn ensure_registered(tex: &mut HudTexture) {
        if !tex.registered {
            if let Some(r) = &tex.ring {
                if upload::try_register(r) {
                    tex.registered = true;
                    crate::recorder::wake_bg();
                }
            }
        }
    }

    /// Render the HUD onto the swapchain image and return the overlay signal semaphore to pass
    /// into the next layer's `vkQueuePresentKHR`. `None` = present the application's frame
    /// untouched (nothing published yet, unsupported queue/swapchain, or a transient failure).
    ///
    /// # Safety
    /// Called from `vkQueuePresentKHR` with the app's `queue` (externally synchronized by the
    /// app) and a valid `present_info`, device lock held.
    pub unsafe fn draw_before_present(
        &mut self,
        queue: VkQueue,
        present_info: &VkPresentInfoKHR,
        now_ns: u64,
    ) -> Option<VkSemaphore> {
        if present_info.swapchainCount != 1
            || present_info.pSwapchains.is_null()
            || present_info.pImageIndices.is_null()
        {
            return None;
        }
        let &qf = self.queue_families.get(&(queue as usize))?;
        if !self.is_gfx_family(qf) {
            return None;
        }
        let sc_handle = *present_info.pSwapchains;
        let img_idx = *present_info.pImageIndices as usize;

        // Take the GPU state out of the map for the duration of the draw (so `self` stays usable).
        let (sw, sh, srgb, mut gpu) = {
            let st = self.swapchains.get_mut(&sc_handle)?;
            let gpu = match st.gpu.take() {
                Some(g) => Some(g),
                None if now_ns < st.init_retry_at => return None,
                None => None,
            };
            (st.extent.width, st.extent.height, is_srgb_format(st.format), gpu)
        };
        let h = self.handle();
        // Presenting on a different queue than the one we built for: re-pin after our own work
        // there is done (same family), or rebuild for the new family. Never a silent dead HUD.
        if let Some(g) = gpu.as_mut() {
            if g.pinned_queue != queue {
                if g.pinned_qf == qf && h.wait_gpu_idle(g) {
                    g.pinned_queue = queue;
                } else {
                    let surface = g.surface;
                    let mut sems = Vec::new();
                    if let Some(g) = gpu.take() {
                        if let Err(old) = h.try_free_gpu(g, &mut sems) {
                            self.retain_gpu(*old);
                        }
                    }
                    self.retain_semaphores(surface, sems);
                }
            }
        }
        if gpu.is_none() {
            let created = self.swapchains.get(&sc_handle).and_then(|st| self.init_swapchain_gpu(st, queue, qf));
            match created {
                Some(g) => gpu = Some(g),
                None => {
                    if let Some(st) = self.swapchains.get_mut(&sc_handle) {
                        st.init_retry_at = now_ns.saturating_add(INIT_RETRY_NS);
                    }
                    return None;
                }
            }
        }
        let mut gpu = gpu?;
        let out = self.record_and_submit(&mut gpu, queue, present_info, img_idx, sw, sh, srgb);
        if let Some(st) = self.swapchains.get_mut(&sc_handle) {
            st.gpu = Some(gpu);
            st.init_retry_at = 0;
        }
        out
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn record_and_submit(
        &self,
        gpu: &mut SwapchainGpu,
        queue: VkQueue,
        present_info: &VkPresentInfoKHR,
        img_idx: usize,
        sw: u32,
        sh: u32,
        srgb: bool,
    ) -> Option<VkSemaphore> {
        if sw == 0 || sh == 0 {
            return None;
        }
        if img_idx >= gpu.framebuffers.len() || img_idx >= gpu.present_sems.len() || gpu.slots.is_empty() {
            return None;
        }
        let vt = self.vt;
        let dev = self.dev;
        let wait_fences = vt.wait_for_fences?;
        let reset_fences = vt.reset_fences?;
        let reset_cb = vt.reset_cmd_buf?;
        let begin_cb = vt.begin_cmd_buf?;
        let end_cb = vt.end_cmd_buf?;
        let queue_submit = vt.queue_submit?;

        let slot_i = gpu.slot_idx;
        let cmd = gpu.slots[slot_i].cmd;
        let fence = gpu.slots[slot_i].fence;
        let sem = gpu.present_sems[img_idx];

        // This slot's previous submission (FRAME_SLOTS frames ago) must be done before its
        // command buffer is reused. Own fence only; normally already signaled.
        if gpu.slots[slot_i].pending_serial != 0 {
            if wait_fences(dev, 1, &fence, VK_TRUE, FENCE_TIMEOUT_NS) != VK_SUCCESS {
                return None;
            }
            gpu.slots[slot_i].pending_serial = 0;
        }
        if let Some((ring, r)) = gpu.slots[slot_i].region.take() {
            ring.release(r);
        }
        gpu.slot_idx = (slot_i + 1) % gpu.slots.len();
        self.collect_retired(gpu);

        // Texture management: first texture, or a bigger one when the bg thread reported that
        // the HUD no longer fits (zoom / preset change). Never blocks on the bg thread.
        if gpu.tex.is_none() {
            let (w, hh) = unpack_layout(crate::recorder::hud_layout_bits()).map(|l| (l.w, l.h)).unwrap_or((512, 384));
            gpu.tex = self.create_texture(gpu, w, hh);
        }
        // Rapid zoom (key repeat) can outgrow a pending `next_tex` before it ever received a
        // frame: then it is replaced by one sized for the largest request seen so far, and the
        // undersized one is retired through the normal deferred reap. The old pending texture
        // is only dropped once its replacement exists, so a failed allocation changes nothing.
        let live = gpu.tex.as_ref().map(TexFit::of);
        let pending = gpu.next_tex.as_ref().map(TexFit::of);
        match grow_action(live, pending) {
            GrowAction::None => {}
            GrowAction::CreateNext(nw, nh) => {
                gpu.next_tex = self.create_texture(gpu, nw, nh);
            }
            GrowAction::ReplaceNext(nw, nh) => {
                if let Some(nt) = self.create_texture(gpu, nw, nh) {
                    if let Some(old) = gpu.next_tex.replace(nt) {
                        Self::retire_texture(gpu, old);
                    }
                }
            }
        }
        for t in [gpu.tex.as_mut(), gpu.next_tex.as_mut()].into_iter().flatten() {
            Self::ensure_registered(t);
        }

        // Pick the texture to update/draw: the bigger `next_tex` as soon as it has content.
        let mut upload: Option<(usize, u64, HudLayoutInfo, Arc<UploadRing>)> = None;
        let mut use_next = false;
        if let Some(nt) = gpu.next_tex.as_ref() {
            if let Some(ring) = nt.ring.as_ref() {
                if let Some((r, g, bits)) = ring.take_latest(nt.last_gen) {
                    match unpack_layout(bits) {
                        Some(l) if l.w <= nt.cap_w && l.h <= nt.cap_h => {
                            upload = Some((r, g, l, ring.clone()));
                            use_next = true;
                        }
                        _ => ring.release(r),
                    }
                }
            }
        }
        if use_next {
            let nt = gpu.next_tex.take().unwrap();
            if let Some(old) = gpu.tex.replace(nt) {
                Self::retire_texture(gpu, old);
            }
        } else if let Some(t) = gpu.tex.as_ref() {
            if let Some(ring) = t.ring.as_ref() {
                if let Some((r, g, bits)) = ring.take_latest(t.last_gen) {
                    match unpack_layout(bits) {
                        Some(l) if l.w <= t.cap_w && l.h <= t.cap_h => upload = Some((r, g, l, ring.clone())),
                        _ => ring.release(r),
                    }
                }
            }
        }
        let tex = gpu.tex.as_ref()?;
        let release_upload = |u: &Option<(usize, u64, HudLayoutInfo, Arc<UploadRing>)>| {
            if let Some((r, _, _, ring)) = u {
                ring.release(*r);
            }
        };
        if upload.is_none() && !tex.initialized {
            return None;
        }
        // Geometry always matches the pixels in the texture: the new upload, else the previous.
        let Some(draw_layout) = upload.as_ref().map(|u| u.2).or(tex.layout) else {
            release_upload(&upload);
            return None;
        };
        let (rx, ry, rw, rh) = hud_rect_px(sw, sh, &draw_layout);
        if rw == 0 || rh == 0 {
            release_upload(&upload);
            return None;
        }

        if reset_cb(cmd, 0) != VK_SUCCESS {
            release_upload(&upload);
            return None;
        }
        let begin_info = VkCommandBufferBeginInfo {
            sType: VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
            pNext: ptr::null(),
            flags: VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT,
            pInheritanceInfo: ptr::null(),
        };
        if begin_cb(cmd, &begin_info) != VK_SUCCESS {
            release_upload(&upload);
            return None;
        }

        let color_range = VkImageSubresourceRange {
            aspectMask: VK_IMAGE_ASPECT_COLOR_BIT,
            baseMipLevel: 0,
            levelCount: 1,
            baseArrayLayer: 0,
            layerCount: 1,
        };
        if let Some((region, _, l, ring)) = upload.as_ref() {
            let (Some(barrier_fn), Some(copy_fn)) = (vt.cmd_pipeline_barrier, vt.cmd_copy_buf_to_img) else {
                release_upload(&upload);
                return None;
            };
            let (old_layout, src_stage, src_access) = if tex.initialized {
                (
                    VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,
                    VK_PIPELINE_STAGE_FRAGMENT_SHADER_BIT,
                    VK_ACCESS_SHADER_READ_BIT,
                )
            } else {
                (VK_IMAGE_LAYOUT_UNDEFINED, VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT, 0)
            };
            let to_dst = VkImageMemoryBarrier {
                sType: VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
                pNext: ptr::null(),
                srcAccessMask: src_access,
                dstAccessMask: VK_ACCESS_TRANSFER_WRITE_BIT,
                oldLayout: old_layout,
                newLayout: VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                srcQueueFamilyIndex: VK_QUEUE_FAMILY_IGNORED,
                dstQueueFamilyIndex: VK_QUEUE_FAMILY_IGNORED,
                image: tex.img,
                subresourceRange: color_range,
            };
            barrier_fn(cmd, src_stage, VK_PIPELINE_STAGE_TRANSFER_BIT, 0, 0, ptr::null(), 0, ptr::null(), 1, &to_dst);
            // Packed content only (`bufferRowLength = w`). Texels outside it are never sampled
            // into the swapchain: the render area/scissor stops exactly at the content edge.
            let copy = VkBufferImageCopy {
                bufferOffset: ring.region_offset(*region),
                bufferRowLength: l.w,
                bufferImageHeight: l.h,
                imageSubresource: VkImageSubresourceLayers {
                    aspectMask: VK_IMAGE_ASPECT_COLOR_BIT,
                    mipLevel: 0,
                    baseArrayLayer: 0,
                    layerCount: 1,
                },
                imageOffset: VkOffset3D::default(),
                imageExtent: VkExtent3D {
                    width: l.w,
                    height: l.h,
                    depth: 1,
                },
            };
            copy_fn(cmd, tex.staging_buf, tex.img, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL, 1, &copy);
            let to_read = VkImageMemoryBarrier {
                sType: VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
                pNext: ptr::null(),
                srcAccessMask: VK_ACCESS_TRANSFER_WRITE_BIT,
                dstAccessMask: VK_ACCESS_SHADER_READ_BIT,
                oldLayout: VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                newLayout: VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,
                srcQueueFamilyIndex: VK_QUEUE_FAMILY_IGNORED,
                dstQueueFamilyIndex: VK_QUEUE_FAMILY_IGNORED,
                image: tex.img,
                subresourceRange: color_range,
            };
            barrier_fn(
                cmd,
                VK_PIPELINE_STAGE_TRANSFER_BIT,
                VK_PIPELINE_STAGE_FRAGMENT_SHADER_BIT,
                0,
                0,
                ptr::null(),
                0,
                ptr::null(),
                1,
                &to_read,
            );
        }

        // Render area = the HUD rectangle only: the rest of the game's image is neither loaded
        // nor stored by our pass.
        let area = VkRect2D {
            offset: VkOffset2D {
                x: rx as i32,
                y: ry as i32,
            },
            extent: VkExtent2D { width: rw, height: rh },
        };
        let rp_begin = VkRenderPassBeginInfo {
            sType: VK_STRUCTURE_TYPE_RENDER_PASS_BEGIN_INFO,
            pNext: ptr::null(),
            renderPass: gpu.render_pass,
            framebuffer: gpu.framebuffers[img_idx],
            renderArea: area,
            clearValueCount: 0,
            pClearValues: ptr::null(),
        };
        let (Some(begin_rp), Some(bind_pipe), Some(bind_ds), Some(set_vp), Some(set_sc), Some(push), Some(draw), Some(end_rp)) = (
            vt.cmd_begin_render_pass,
            vt.cmd_bind_pipeline,
            vt.cmd_bind_desc_sets,
            vt.cmd_set_viewport,
            vt.cmd_set_scissor,
            vt.cmd_push_constants,
            vt.cmd_draw,
            vt.cmd_end_render_pass,
        ) else {
            release_upload(&upload);
            return None;
        };
        begin_rp(cmd, &rp_begin, VK_SUBPASS_CONTENTS_INLINE);
        bind_pipe(cmd, VK_PIPELINE_BIND_POINT_GRAPHICS, gpu.pipeline);
        bind_ds(cmd, VK_PIPELINE_BIND_POINT_GRAPHICS, gpu.pipe_layout, 0, 1, &tex.desc_set, 0, ptr::null());
        let viewport = VkViewport {
            x: 0.0,
            y: 0.0,
            width: sw as f32,
            height: sh as f32,
            minDepth: 0.0,
            maxDepth: 1.0,
        };
        set_vp(cmd, 0, 1, &viewport);
        set_sc(cmd, 0, 1, &area);

        // The quad spans the whole texture x rep, anchored at the content origin: texel (i, j)
        // covers exactly pixels [x + i*rep, x + (i+1)*rep). The scissor cuts it at the content.
        let rep = draw_layout.rep.max(1);
        let qx1 = rx + tex.cap_w * rep;
        let qy1 = ry + tex.cap_h * rep;
        let swf = sw as f32;
        let shf = sh as f32;
        let pc = PushConst {
            rect_ndc: [
                -1.0 + 2.0 * (rx as f32) / swf,
                -1.0 + 2.0 * (ry as f32) / shf,
                -1.0 + 2.0 * (qx1 as f32) / swf,
                -1.0 + 2.0 * (qy1 as f32) / shf,
            ],
            is_srgb: u32::from(srgb),
        };
        push(
            cmd,
            gpu.pipe_layout,
            VK_SHADER_STAGE_VERTEX_BIT | VK_SHADER_STAGE_FRAGMENT_BIT,
            0,
            std::mem::size_of::<PushConst>() as u32,
            &pc as *const PushConst as *const c_void,
        );
        draw(cmd, 4, 1, 0, 0);
        end_rp(cmd);

        if end_cb(cmd) != VK_SUCCESS {
            release_upload(&upload);
            return None;
        }

        let wait_count = present_info.waitSemaphoreCount as usize;
        let stages_stack = [VK_PIPELINE_STAGE_ALL_COMMANDS_BIT; 16];
        let stages_vec: Vec<VkFlags>;
        let stages_ptr = if wait_count == 0 {
            ptr::null()
        } else if wait_count <= stages_stack.len() {
            stages_stack.as_ptr()
        } else {
            stages_vec = vec![VK_PIPELINE_STAGE_ALL_COMMANDS_BIT; wait_count];
            stages_vec.as_ptr()
        };
        let submit = VkSubmitInfo {
            sType: VK_STRUCTURE_TYPE_SUBMIT_INFO,
            pNext: ptr::null(),
            waitSemaphoreCount: present_info.waitSemaphoreCount,
            pWaitSemaphores: if wait_count > 0 {
                present_info.pWaitSemaphores
            } else {
                ptr::null()
            },
            pWaitDstStageMask: stages_ptr,
            commandBufferCount: 1,
            pCommandBuffers: &cmd,
            signalSemaphoreCount: 1,
            pSignalSemaphores: &sem,
        };
        // Reset the fence right before the submit so a recording error never poisons it.
        if reset_fences(dev, 1, &fence) != VK_SUCCESS {
            release_upload(&upload);
            return None;
        }
        if queue_submit(queue, 1, &submit, fence) != VK_SUCCESS {
            // Nothing pending on this slot (`pending_serial` stays 0), so it is never waited on.
            release_upload(&upload);
            return None;
        }
        let serial = gpu.next_serial;
        gpu.next_serial = gpu.next_serial.wrapping_add(1).max(1);
        gpu.slots[slot_i].pending_serial = serial;
        if let Some((r, g, l, ring)) = upload {
            gpu.slots[slot_i].region = Some((ring, r));
            if let Some(t) = gpu.tex.as_mut() {
                t.initialized = true;
                t.last_gen = g;
                t.layout = Some(l);
            }
        }
        Some(sem)
    }

    /// The downstream present failed to enqueue (`OUT_OF_HOST/DEVICE_MEMORY`): per spec the
    /// application's wait semaphores must look untouched, but our submit already consumed them.
    /// Re-signal them from our (pending) overlay semaphore so an application retry is valid.
    ///
    /// # Safety
    /// `queue`/`present_info` are the arguments of the failed present; `sem` is what we
    /// substituted.
    pub unsafe fn restore_wait_semaphores(&self, queue: VkQueue, present_info: &VkPresentInfoKHR, sem: VkSemaphore) -> bool {
        let Some(queue_submit) = self.vt.queue_submit else {
            return false;
        };
        let stage = VK_PIPELINE_STAGE_ALL_COMMANDS_BIT;
        let submit = VkSubmitInfo {
            sType: VK_STRUCTURE_TYPE_SUBMIT_INFO,
            pNext: ptr::null(),
            waitSemaphoreCount: 1,
            pWaitSemaphores: &sem,
            pWaitDstStageMask: &stage,
            commandBufferCount: 0,
            pCommandBuffers: ptr::null(),
            signalSemaphoreCount: present_info.waitSemaphoreCount,
            pSignalSemaphores: present_info.pWaitSemaphores,
        };
        queue_submit(queue, 1, &submit, 0) == VK_SUCCESS
    }
}

impl DeviceHandle {
    unsafe fn fence_signaled(&self, fence: VkFence) -> bool {
        match self.vt.wait_for_fences {
            Some(w) => {
                let r = w(self.dev, 1, &fence, VK_TRUE, 0);
                r == VK_SUCCESS || r == VK_ERROR_DEVICE_LOST
            }
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(w: u32, h: u32, pos: HudPosition, rep: u32) -> HudLayoutInfo {
        HudLayoutInfo {
            w,
            h,
            rep,
            position: pos,
            off_x_px: 12,
            off_y_px: 12,
        }
    }

    #[test]
    fn centering_is_integer_and_rect_is_content_times_rep() {
        // sw - w odd: 1920 - 297 = 1623 -> x = 811 (never 811.5).
        let (x0, y0, w, h) = hud_rect_px(1920, 1080, &layout(297, 40, HudPosition::TopCenter, 1));
        assert_eq!((x0, y0, w, h), (811, 12, 297, 40));
        let (x0, y0, w, h) = hud_rect_px(3840, 2160, &layout(298, 40, HudPosition::BottomCenter, 2));
        assert_eq!((x0, w, h), ((3840 - 596) / 2, 596, 80));
        assert_eq!(y0, 2160 - 80 - 12);
    }

    #[test]
    fn right_and_bottom_anchor_use_real_size_not_capacity() {
        let (x0, y0, w, h) = hud_rect_px(1920, 1080, &layout(300, 100, HudPosition::BottomRight, 1));
        assert_eq!(x0 + w, 1920 - 12);
        assert_eq!(y0 + h, 1080 - 12);
    }

    #[test]
    fn tiny_swapchain_never_underflows_or_overflows() {
        let (x0, y0, w, h) = hud_rect_px(320, 200, &layout(500, 300, HudPosition::TopRight, 2));
        assert_eq!((x0, y0), (0, 0));
        assert!(x0 + w <= 320 && y0 + h <= 200, "render area stays inside the swapchain");
    }

    #[test]
    fn present_semaphores_age_only_on_their_own_surface() {
        let mut live = HashMap::new();
        live.insert(10u64, 1u64); // swapchain 10 on surface 1 (successor)
        live.insert(20u64, 2u64); // swapchain 20 on another surface
        let counts = |sc: u64| match sc {
            10 => 300,
            20 => 1_000_000,
            30 => 7,
            _ => 0,
        };
        // Retired while 10 had presented 100 times: 200 later presents on surface 1 count.
        assert_eq!(surface_progress(&live, 1, &[(10, 100)], counts), 200);
        // A busy other surface never ages surface 1's semaphores.
        assert_eq!(surface_progress(&live, 1, &[(10, 300)], counts), 0);
        // Created after the retirement: counts from zero.
        live.insert(30, 1);
        assert_eq!(surface_progress(&live, 1, &[(10, 300)], counts), 7);
        // Surface with no live swapchain: never ages (freed at vkDestroyDevice).
        assert_eq!(surface_progress(&live, 3, &[], counts), 0);
    }

    fn fit(cap: u32, need: Option<(u32, u32)>) -> TexFit {
        TexFit { cap_w: cap, cap_h: cap, region_bytes: cap as usize * cap as usize * 4, need }
    }

    #[test]
    fn rapid_zoom_replaces_an_undersized_pending_texture() {
        // Live fits: nothing to do.
        assert_eq!(grow_action(Some(fit(512, None)), None), GrowAction::None);
        // Stale `need` that the texture can already hold is ignored.
        assert_eq!(grow_action(Some(fit(512, Some((300, 300)))), None), GrowAction::None);
        // 100 -> 150 %: live outgrown, no pending yet.
        assert_eq!(grow_action(Some(fit(512, Some((700, 600)))), None), GrowAction::CreateNext(700, 600));
        // Pending is big enough for the request: wait for its first frame.
        assert_eq!(grow_action(Some(fit(512, Some((700, 600)))), Some(fit(800, None))), GrowAction::None);
        // 150 -> 200 % before the pending texture got a frame: replace it with the larger size.
        assert_eq!(
            grow_action(Some(fit(512, Some((700, 600)))), Some(fit(800, Some((1000, 900))))),
            GrowAction::ReplaceNext(1000, 900)
        );
        // Width and height maxima may come from different requests.
        assert_eq!(
            grow_action(Some(fit(512, Some((1200, 600)))), Some(fit(800, Some((700, 1100))))),
            GrowAction::ReplaceNext(1200, 1100)
        );
        // The region size counts, not only the capacity.
        let tight = TexFit { cap_w: 900, cap_h: 900, region_bytes: 16, need: Some((900, 900)) };
        assert_eq!(grow_action(Some(fit(512, None)), Some(tight)), GrowAction::ReplaceNext(900, 900));
    }

    #[test]
    fn capacity_has_headroom_for_digit_and_zoom_changes() {
        assert_eq!(texture_capacity(1, 1), (64, 32));
        let (cw, ch) = texture_capacity(300, 160);
        assert!(cw >= 375 && ch >= 200 && cw % 64 == 0 && ch % 32 == 0);
        // One zoom step (125%) of a 300x160 HUD still fits without reallocation.
        assert!(375 <= cw && 200 <= ch);
    }
}
