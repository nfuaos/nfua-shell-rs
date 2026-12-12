//! Frames shared by the game's layer: the ring's images (rebuilt bit-identically on our device
//! and bound to the imported `OPAQUE_FD` memory) and the timeline semaphore that tells when the
//! copy into a slot is complete.
//!
//! Ownership round trip of a slot (the layer and we are different devices, so every hand-over
//! goes through `VK_QUEUE_FAMILY_EXTERNAL`):
//!
//! ```text
//! layer copy -> release(layer family -> EXTERNAL, TRANSFER_DST -> GENERAL)
//!   daemon: acquire(EXTERNAL -> compute, same layouts) ; screenshot / RGB->NV12 ; release(compute -> EXTERNAL)
//! layer reuse -> acquire(EXTERNAL -> layer family, contents discarded)
//! ```
//!
//! The acquire and release are tiny pre-recorded command buffers per slot, submitted around the
//! slot's work on our compute queue, so a slot is acquired exactly once and released exactly once
//! per use no matter whether it was screenshotted, encoded or both.

use std::os::fd::{IntoRawFd, OwnedFd};

use ash::vk;
use nfua_capture_proto::msg::RingInfo;

use super::{Buffer, Gpu};

pub struct Slot {
    pub image: vk::Image,
    pub view: vk::ImageView,
    pub mem: vk::DeviceMemory,
}

pub struct ImportedRing {
    pub gen: u32,
    pub w: u32,
    pub h: u32,
    pub format: vk::Format,
    pub slots: Vec<Slot>,
    pub timeline: vk::Semaphore,
    pool: vk::CommandPool,
    acquire_cbs: Vec<vk::CommandBuffer>,
    release_cbs: Vec<vk::CommandBuffer>,
    /// Signalled by a slot's release submit.
    fences: Vec<vk::Fence>,
    /// Something was submitted (teardown must drain the queue first).
    used: bool,
}

/// State of the game's copy into a slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyState {
    Done,
    /// Not signalled within the wait: the slot is not touched yet.
    Pending,
    /// The device is lost.
    Lost,
}

/// Import memory from `fd` (the fd is consumed by a successful import, closed otherwise).
unsafe fn import_memory(gpu: &Gpu, fd: OwnedFd, size: u64, ty: u32, image: vk::Image) -> Result<vk::DeviceMemory, String> {
    let raw = fd.into_raw_fd();
    let mut ded = vk::MemoryDedicatedAllocateInfo::default().image(image);
    let mut imp = vk::ImportMemoryFdInfoKHR::default().handle_type(vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD).fd(raw);
    let ai = vk::MemoryAllocateInfo::default().allocation_size(size).memory_type_index(ty).push_next(&mut imp).push_next(&mut ded);
    match gpu.device.allocate_memory(&ai, None) {
        Ok(m) => Ok(m),
        Err(e) => {
            libc::close(raw);
            Err(format!("import memory: {e}"))
        }
    }
}

fn color() -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange::default().aspect_mask(vk::ImageAspectFlags::COLOR).level_count(1).layer_count(1)
}

impl ImportedRing {
    /// `fds`: one memory fd per slot followed by the timeline semaphore fd. Every descriptor is
    /// checked first; anything created before a failure is destroyed again.
    pub fn import(gpu: &Gpu, info: &RingInfo, mut fds: Vec<OwnedFd>) -> Result<ImportedRing, String> {
        info.check(gpu.mem_props.memory_type_count).map_err(str::to_string)?;
        let timeline = info.sync == nfua_capture_proto::msg::SYNC_TIMELINE;
        if fds.len() != info.n_slots as usize + timeline as usize {
            return Err("ring fd count mismatch".into());
        }
        let sem_fd = if timeline { fds.pop() } else { None };
        let format = vk::Format::from_raw(info.vk_format as i32);
        let usage = vk::ImageUsageFlags::from_raw(info.usage);
        let mut ring = ImportedRing {
            gen: info.gen,
            w: info.w,
            h: info.h,
            format,
            slots: Vec::new(),
            timeline: vk::Semaphore::null(),
            pool: vk::CommandPool::null(),
            acquire_cbs: Vec::new(),
            release_cbs: Vec::new(),
            fences: Vec::new(),
            used: false,
        };
        match unsafe { ring.build(gpu, info, fds, sem_fd, usage) } {
            Ok(()) => Ok(ring),
            Err(e) => {
                ring.destroy(gpu);
                Err(e)
            }
        }
    }

    /// Fill `self` step by step; on error the caller destroys whatever was made.
    unsafe fn build(&mut self, gpu: &Gpu, info: &RingInfo, fds: Vec<OwnedFd>, sem_fd: Option<OwnedFd>, usage: vk::ImageUsageFlags) -> Result<(), String> {
        let d = &gpu.device;
        for (i, fd) in fds.into_iter().enumerate() {
            let mut ext = vk::ExternalMemoryImageCreateInfo::default().handle_types(vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD);
            let image = d
                .create_image(
                    &vk::ImageCreateInfo::default()
                        .image_type(vk::ImageType::TYPE_2D)
                        .format(self.format)
                        .extent(vk::Extent3D { width: info.w, height: info.h, depth: 1 })
                        .mip_levels(1)
                        .array_layers(1)
                        .samples(vk::SampleCountFlags::TYPE_1)
                        .tiling(vk::ImageTiling::OPTIMAL)
                        .usage(usage)
                        .initial_layout(vk::ImageLayout::UNDEFINED)
                        .push_next(&mut ext),
                    None,
                )
                .map_err(|e| format!("slot image: {e}"))?;
            // The image is tracked at once (memory and view null) so a later failure frees it.
            self.slots.push(Slot { image, view: vk::ImageView::null(), mem: vk::DeviceMemory::null() });
            let mem = import_memory(gpu, fd, info.mem_size[i], info.mem_type[i], image)?;
            self.slots[i].mem = mem;
            d.bind_image_memory(image, mem, 0).map_err(|e| format!("bind slot: {e}"))?;
            self.slots[i].view = d
                .create_image_view(
                    &vk::ImageViewCreateInfo::default().image(image).view_type(vk::ImageViewType::TYPE_2D).format(self.format).subresource_range(color()),
                    None,
                )
                .map_err(|e| format!("slot view: {e}"))?;
        }
        // Layer-signalled rings have no semaphore: READY already means "copy complete".
        if let Some(sem_fd) = sem_fd {
            let mut ty = vk::SemaphoreTypeCreateInfo::default().semaphore_type(vk::SemaphoreType::TIMELINE);
            self.timeline = d.create_semaphore(&vk::SemaphoreCreateInfo::default().push_next(&mut ty), None).map_err(|e| e.to_string())?;
            let raw = sem_fd.into_raw_fd();
            let imp = vk::ImportSemaphoreFdInfoKHR::default().semaphore(self.timeline).handle_type(vk::ExternalSemaphoreHandleTypeFlags::OPAQUE_FD).fd(raw);
            if let Err(e) = gpu.ext_sem_fd.import_semaphore_fd(&imp) {
                libc::close(raw);
                return Err(format!("import timeline: {e}"));
            }
        }
        // Ownership hand-over command buffers, recorded once.
        let n = self.slots.len();
        self.pool = d
            .create_command_pool(&vk::CommandPoolCreateInfo::default().queue_family_index(gpu.compute_qf), None)
            .map_err(|e| format!("command pool: {e}"))?;
        let cbs = d
            .allocate_command_buffers(&vk::CommandBufferAllocateInfo::default().command_pool(self.pool).command_buffer_count(2 * n as u32))
            .map_err(|e| format!("command buffers: {e}"))?;
        self.acquire_cbs = cbs[..n].to_vec();
        self.release_cbs = cbs[n..].to_vec();
        for i in 0..n {
            let img = self.slots[i].image;
            // Matches the layer's release (TRANSFER_DST -> GENERAL to EXTERNAL); the slot is only
            // read here, by sampling and by transfer.
            let acquire = vk::ImageMemoryBarrier2::default()
                .src_stage_mask(vk::PipelineStageFlags2::NONE)
                .dst_stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)
                .dst_access_mask(vk::AccessFlags2::SHADER_SAMPLED_READ | vk::AccessFlags2::TRANSFER_READ)
                .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .new_layout(vk::ImageLayout::GENERAL)
                .src_queue_family_index(vk::QUEUE_FAMILY_EXTERNAL)
                .dst_queue_family_index(gpu.compute_qf)
                .image(img)
                .subresource_range(color());
            // After every read of this use: back to the layer.
            let release = vk::ImageMemoryBarrier2::default()
                .src_stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)
                .dst_stage_mask(vk::PipelineStageFlags2::NONE)
                .old_layout(vk::ImageLayout::GENERAL)
                .new_layout(vk::ImageLayout::GENERAL)
                .src_queue_family_index(gpu.compute_qf)
                .dst_queue_family_index(vk::QUEUE_FAMILY_EXTERNAL)
                .image(img)
                .subresource_range(color());
            for (cb, b) in [(self.acquire_cbs[i], acquire), (self.release_cbs[i], release)] {
                d.begin_command_buffer(cb, &vk::CommandBufferBeginInfo::default()).map_err(|e| e.to_string())?;
                d.cmd_pipeline_barrier2(cb, &vk::DependencyInfo::default().image_memory_barriers(&[b]));
                d.end_command_buffer(cb).map_err(|e| e.to_string())?;
            }
            self.fences.push(d.create_fence(&vk::FenceCreateInfo::default(), None).map_err(|e| e.to_string())?);
        }
        Ok(())
    }

    /// CPU wait (bounded) for the game's copy of timeline value `v`. Never a GPU wait: a dead or
    /// hung game cannot wedge our queues.
    pub fn copy_state(&self, gpu: &Gpu, v: u64, timeout_ns: u64) -> CopyState {
        if self.timeline == vk::Semaphore::null() {
            return CopyState::Done;
        }
        let sems = [self.timeline];
        let vals = [v];
        match unsafe { gpu.device.wait_semaphores(&vk::SemaphoreWaitInfo::default().semaphores(&sems).values(&vals), timeout_ns) } {
            Ok(()) => CopyState::Done,
            Err(e) if gpu.note(e) == vk::Result::ERROR_DEVICE_LOST => CopyState::Lost,
            Err(_) => CopyState::Pending,
        }
    }

    fn submit(&self, gpu: &Gpu, cb: vk::CommandBuffer, fence: vk::Fence) -> Result<(), vk::Result> {
        let cbs = [vk::CommandBufferSubmitInfo::default().command_buffer(cb)];
        unsafe { gpu.device.queue_submit2(gpu.compute_q, &[vk::SubmitInfo2::default().command_buffer_infos(&cbs)], fence) }.map_err(|e| gpu.note(e))
    }

    /// Take slot `s` over from the game (before any read of it on our compute queue).
    pub fn acquire(&mut self, gpu: &Gpu, s: usize) -> Result<(), vk::Result> {
        self.used = true;
        self.submit(gpu, self.acquire_cbs[s], vk::Fence::null())
    }

    /// Hand slot `s` back to the game after every read of this use was submitted.
    pub fn release(&mut self, gpu: &Gpu, s: usize) -> Result<(), vk::Result> {
        self.used = true;
        self.submit(gpu, self.release_cbs[s], self.fences[s])
    }

    /// Wait (bounded) for the release of `s`: `Ok(true)` = done (the fence is reset for the next
    /// use and the slot may go back to the game), `Ok(false)` = still on the GPU (the slot stays
    /// ours), `Err` = device lost. A fence is only ever reset after it signalled.
    pub fn release_done(&self, gpu: &Gpu, s: usize, timeout_ns: u64) -> Result<bool, vk::Result> {
        let f = [self.fences[s]];
        match unsafe { gpu.device.wait_for_fences(&f, true, timeout_ns) } {
            Ok(()) => unsafe { gpu.device.reset_fences(&f) }.map(|_| true).map_err(|e| gpu.note(e)),
            Err(vk::Result::TIMEOUT) => Ok(false),
            Err(e) => Err(gpu.note(e)),
        }
    }

    /// Free everything (null handles are skipped). Waits for our queue first if anything of this
    /// ring was ever submitted, so nothing is freed under the GPU.
    pub fn destroy(&mut self, gpu: &Gpu) {
        let d = &gpu.device;
        unsafe {
            if self.used {
                let _ = d.queue_wait_idle(gpu.compute_q).map_err(|e| gpu.note(e));
                self.used = false;
            }
            for f in self.fences.drain(..) {
                d.destroy_fence(f, None);
            }
            if self.pool != vk::CommandPool::null() {
                d.destroy_command_pool(self.pool, None);
                self.pool = vk::CommandPool::null();
            }
            self.acquire_cbs.clear();
            self.release_cbs.clear();
            for s in self.slots.drain(..) {
                if s.view != vk::ImageView::null() {
                    d.destroy_image_view(s.view, None);
                }
                d.destroy_image(s.image, None);
                if s.mem != vk::DeviceMemory::null() {
                    d.free_memory(s.mem, None);
                }
            }
            if self.timeline != vk::Semaphore::null() {
                d.destroy_semaphore(self.timeline, None);
                self.timeline = vk::Semaphore::null();
            }
        }
    }
}

/// Read an image (in GENERAL, already visible to our compute queue) back to the CPU as tightly
/// packed 4-byte pixels (lossless screenshots).
pub fn read_back(gpu: &Gpu, image: vk::Image, w: u32, h: u32) -> Result<Vec<u8>, String> {
    let d = &gpu.device;
    let size = w as u64 * h as u64 * 4;
    let mut buf: Buffer = gpu.buffer(size, vk::BufferUsageFlags::TRANSFER_DST, true, None)?;
    let mut pool = vk::CommandPool::null();
    let mut fence = vk::Fence::null();
    let mut submitted = false;
    let out = unsafe { read_back_inner(gpu, image, w, h, &buf, &mut pool, &mut fence, &mut submitted) };
    unsafe {
        // A submission that did not complete (timeout) may still write the buffer: drain the
        // queue before anything is freed (device loss ends the wait too).
        if out.is_err() && submitted {
            let _ = d.queue_wait_idle(gpu.compute_q).map_err(|e| gpu.note(e));
        }
        if fence != vk::Fence::null() {
            d.destroy_fence(fence, None);
        }
        if pool != vk::CommandPool::null() {
            d.destroy_command_pool(pool, None);
        }
    }
    gpu.destroy_buffer(&mut buf);
    out
}

#[allow(clippy::too_many_arguments)]
unsafe fn read_back_inner(
    gpu: &Gpu,
    image: vk::Image,
    w: u32,
    h: u32,
    buf: &Buffer,
    pool: &mut vk::CommandPool,
    fence: &mut vk::Fence,
    submitted: &mut bool,
) -> Result<Vec<u8>, String> {
    let d = &gpu.device;
    *pool = d.create_command_pool(&vk::CommandPoolCreateInfo::default().queue_family_index(gpu.compute_qf), None).map_err(|e| e.to_string())?;
    let cb = d.allocate_command_buffers(&vk::CommandBufferAllocateInfo::default().command_pool(*pool).command_buffer_count(1)).map_err(|e| e.to_string())?[0];
    d.begin_command_buffer(cb, &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT)).map_err(|e| e.to_string())?;
    let region = vk::BufferImageCopy::default()
        .image_subresource(vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1))
        .image_extent(vk::Extent3D { width: w, height: h, depth: 1 });
    d.cmd_copy_image_to_buffer(cb, image, vk::ImageLayout::GENERAL, buf.buf, &[region]);
    let hb = vk::BufferMemoryBarrier2::default()
        .src_stage_mask(vk::PipelineStageFlags2::COPY)
        .src_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
        .dst_stage_mask(vk::PipelineStageFlags2::HOST)
        .dst_access_mask(vk::AccessFlags2::HOST_READ)
        .buffer(buf.buf)
        .size(vk::WHOLE_SIZE);
    d.cmd_pipeline_barrier2(cb, &vk::DependencyInfo::default().buffer_memory_barriers(&[hb]));
    d.end_command_buffer(cb).map_err(|e| e.to_string())?;
    *fence = d.create_fence(&vk::FenceCreateInfo::default(), None).map_err(|e| e.to_string())?;
    let cbs = [vk::CommandBufferSubmitInfo::default().command_buffer(cb)];
    d.queue_submit2(gpu.compute_q, &[vk::SubmitInfo2::default().command_buffer_infos(&cbs)], *fence)
        .map_err(|e| format!("read back: {}", gpu.note(e)))?;
    *submitted = true;
    d.wait_for_fences(&[*fence], true, 2_000_000_000).map_err(|e| format!("read back: {}", gpu.note(e)))?;
    Ok(std::slice::from_raw_parts(buf.ptr, w as usize * h as usize * 4).to_vec())
}

/// An image of our own filled from the CPU (self-check and tests).
pub struct OwnImage {
    pub image: vk::Image,
    pub view: vk::ImageView,
    mem: vk::DeviceMemory,
    staging: Buffer,
    pool: vk::CommandPool,
    cb: vk::CommandBuffer,
    fence: vk::Fence,
    pub w: u32,
    pub h: u32,
}

impl OwnImage {
    pub fn new(gpu: &Gpu, w: u32, h: u32) -> Result<OwnImage, String> {
        let mut o = OwnImage {
            image: vk::Image::null(),
            view: vk::ImageView::null(),
            mem: vk::DeviceMemory::null(),
            staging: Buffer::default(),
            pool: vk::CommandPool::null(),
            cb: vk::CommandBuffer::null(),
            fence: vk::Fence::null(),
            w,
            h,
        };
        match unsafe { o.build(gpu) } {
            Ok(()) => Ok(o),
            Err(e) => {
                o.destroy(gpu);
                Err(e)
            }
        }
    }

    unsafe fn build(&mut self, gpu: &Gpu) -> Result<(), String> {
        let d = &gpu.device;
        let (w, h) = (self.w, self.h);
        self.image = d
            .create_image(
                &vk::ImageCreateInfo::default()
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(vk::Format::B8G8R8A8_UNORM)
                    .extent(vk::Extent3D { width: w, height: h, depth: 1 })
                    .mip_levels(1)
                    .array_layers(1)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .tiling(vk::ImageTiling::OPTIMAL)
                    .usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::SAMPLED)
                    .initial_layout(vk::ImageLayout::UNDEFINED),
                None,
            )
            .map_err(|e| e.to_string())?;
        self.mem = gpu.bind_image(self.image)?;
        self.view = d
            .create_image_view(
                &vk::ImageViewCreateInfo::default().image(self.image).view_type(vk::ImageViewType::TYPE_2D).format(vk::Format::B8G8R8A8_UNORM).subresource_range(color()),
                None,
            )
            .map_err(|e| e.to_string())?;
        self.staging = gpu.buffer(w as u64 * h as u64 * 4, vk::BufferUsageFlags::TRANSFER_SRC, true, None)?;
        self.pool = d
            .create_command_pool(&vk::CommandPoolCreateInfo::default().queue_family_index(gpu.compute_qf).flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER), None)
            .map_err(|e| e.to_string())?;
        self.cb = d.allocate_command_buffers(&vk::CommandBufferAllocateInfo::default().command_pool(self.pool).command_buffer_count(1)).map_err(|e| e.to_string())?[0];
        self.fence = d.create_fence(&vk::FenceCreateInfo::default(), None).map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Upload BGRA pixels and leave the image in GENERAL.
    pub fn upload(&mut self, gpu: &Gpu, bgra: &[u8]) -> Result<(), String> {
        let d = &gpu.device;
        let n = (self.w * self.h * 4) as usize;
        if bgra.len() < n {
            return Err("short frame".into());
        }
        unsafe {
            std::ptr::copy_nonoverlapping(bgra.as_ptr(), self.staging.ptr, n);
            let _ = d.reset_command_buffer(self.cb, vk::CommandBufferResetFlags::empty());
            let _ = d.begin_command_buffer(self.cb, &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT));
            let to_dst = vk::ImageMemoryBarrier2::default()
                .src_stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)
                .dst_stage_mask(vk::PipelineStageFlags2::COPY)
                .dst_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
                .old_layout(vk::ImageLayout::UNDEFINED)
                .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .image(self.image)
                .subresource_range(color());
            d.cmd_pipeline_barrier2(self.cb, &vk::DependencyInfo::default().image_memory_barriers(&[to_dst]));
            let region = vk::BufferImageCopy::default()
                .image_subresource(vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1))
                .image_extent(vk::Extent3D { width: self.w, height: self.h, depth: 1 });
            d.cmd_copy_buffer_to_image(self.cb, self.staging.buf, self.image, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &[region]);
            let to_gen = vk::ImageMemoryBarrier2::default()
                .src_stage_mask(vk::PipelineStageFlags2::COPY)
                .src_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
                .dst_stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)
                .dst_access_mask(vk::AccessFlags2::MEMORY_READ)
                .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .new_layout(vk::ImageLayout::GENERAL)
                .image(self.image)
                .subresource_range(color());
            d.cmd_pipeline_barrier2(self.cb, &vk::DependencyInfo::default().image_memory_barriers(&[to_gen]));
            let _ = d.end_command_buffer(self.cb);
            let cbs = [vk::CommandBufferSubmitInfo::default().command_buffer(self.cb)];
            d.queue_submit2(gpu.compute_q, &[vk::SubmitInfo2::default().command_buffer_infos(&cbs)], self.fence).map_err(|e| e.to_string())?;
            // Reset only after the fence really signalled (never after a timed-out wait).
            d.wait_for_fences(&[self.fence], true, 2_000_000_000).map_err(|e| e.to_string())?;
            d.reset_fences(&[self.fence]).map_err(|e| e.to_string())
        }
    }

    pub fn destroy(mut self, gpu: &Gpu) {
        let d = &gpu.device;
        unsafe {
            let _ = d.queue_wait_idle(gpu.compute_q);
            if self.fence != vk::Fence::null() {
                d.destroy_fence(self.fence, None);
            }
            if self.pool != vk::CommandPool::null() {
                d.destroy_command_pool(self.pool, None);
            }
            if self.view != vk::ImageView::null() {
                d.destroy_image_view(self.view, None);
            }
            if self.image != vk::Image::null() {
                d.destroy_image(self.image, None);
            }
            if self.mem != vk::DeviceMemory::null() {
                d.free_memory(self.mem, None);
            }
        }
        gpu.destroy_buffer(&mut self.staging);
    }
}
