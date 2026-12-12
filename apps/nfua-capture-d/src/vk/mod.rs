//! The daemon's own Vulkan device: same physical GPU as the game (matched by UUID, required for
//! `OPAQUE_FD` import), low-priority compute and video-encode queues. `libvulkan.so.1` is opened
//! at run time, so the binary links nothing Vulkan at build time.

pub mod csc;
pub mod encoder;
pub mod import;

use std::ffi::{c_void, CStr};
use std::sync::atomic::{AtomicBool, Ordering};

use ash::vk;

/// `vkGetInstanceProcAddr` of the Vulkan loader, opened once per process. The loader is never
/// closed (drivers may keep threads running in it), so reopening a device never leaks another
/// library reference.
fn loader_gipa() -> Result<*mut c_void, String> {
    static GIPA: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let p = *GIPA.get_or_init(|| unsafe {
        let lib = libc::dlopen(c"libvulkan.so.1".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
        if lib.is_null() {
            return 0;
        }
        libc::dlsym(lib, c"vkGetInstanceProcAddr".as_ptr()) as usize
    });
    if p == 0 {
        Err("libvulkan.so.1 not found".into())
    } else {
        Ok(p as *mut c_void)
    }
}

/// Destroys an instance unless disarmed (every early return of `Gpu::open` cleans up).
struct InstanceGuard<'a>(Option<&'a ash::Instance>);

impl Drop for InstanceGuard<'_> {
    fn drop(&mut self) {
        if let Some(i) = self.0.take() {
            unsafe { i.destroy_instance(None) };
        }
    }
}

/// Video codecs the encode queue can do.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EncodeSupport {
    pub h264: bool,
    pub h265: bool,
    /// The GPU advertises AV1 encode (this build encodes H.264/HEVC; AV1 falls back).
    pub av1: bool,
}

pub struct Gpu {
    pub entry: ash::Entry,
    pub instance: ash::Instance,
    pub phys: vk::PhysicalDevice,
    pub device: ash::Device,
    pub name: String,
    pub device_uuid: [u8; 16],
    pub driver_uuid: [u8; 16],
    pub driver_id: vk::DriverId,
    pub mem_props: vk::PhysicalDeviceMemoryProperties,
    pub compute_qf: u32,
    pub compute_q: vk::Queue,
    pub encode_qf: Option<u32>,
    pub encode_q: vk::Queue,
    pub encode: EncodeSupport,
    pub ext_mem_fd: ash::khr::external_memory_fd::Device,
    pub ext_sem_fd: ash::khr::external_semaphore_fd::Device,
    pub video_inst: Option<ash::khr::video_queue::Instance>,
    pub video_dev: Option<ash::khr::video_queue::Device>,
    pub video_enc: Option<ash::khr::video_encode_queue::Device>,
    /// A call returned `ERROR_DEVICE_LOST`: everything made on this device is dead.
    lost: AtomicBool,
}

unsafe impl Send for Gpu {}

/// Physical-device facts used for selection (pure, unit-tested).
#[derive(Clone, Debug)]
pub struct Candidate {
    pub uuid: [u8; 16],
    pub driver_uuid: [u8; 16],
    pub discrete: bool,
    pub encode: bool,
}

/// The game's device: `OPAQUE_FD` memory may only be imported by a device with the same
/// `deviceUUID` AND `driverUUID` (VUID-VkImportMemoryFdInfoKHR-handleType-00668).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceMatch {
    pub device_uuid: [u8; 16],
    pub driver_uuid: [u8; 16],
}

/// Index of the device to use: the exact match if one is wanted (and only that), otherwise the
/// first device with a video-encode queue, preferring discrete GPUs.
pub fn pick_device(c: &[Candidate], want: Option<DeviceMatch>) -> Option<usize> {
    if let Some(m) = want {
        return c.iter().position(|d| d.uuid == m.device_uuid && d.driver_uuid == m.driver_uuid);
    }
    let score = |d: &Candidate| (d.encode as u8) * 2 + d.discrete as u8;
    (0..c.len()).max_by_key(|&i| (score(&c[i]), std::cmp::Reverse(i)))
}

fn has_ext(exts: &[vk::ExtensionProperties], name: &CStr) -> bool {
    exts.iter().any(|e| e.extension_name_as_c_str().ok() == Some(name))
}

impl Gpu {
    /// Open the GPU. `want`: the game's device (capture); `None` = best encoder (self-check).
    pub fn open(want: Option<DeviceMatch>) -> Result<Gpu, String> {
        unsafe { Self::open_inner(want) }
    }

    unsafe fn open_inner(want: Option<DeviceMatch>) -> Result<Gpu, String> {
        let gipa = loader_gipa()?;
        let static_fn = ash::StaticFn {
            get_instance_proc_addr: std::mem::transmute::<*mut c_void, vk::PFN_vkGetInstanceProcAddr>(gipa),
        };
        let entry = ash::Entry::from_static_fn(static_fn);
        let app = vk::ApplicationInfo::default()
            .application_name(c"nfua-capture-d")
            .engine_name(c"nfua")
            .api_version(vk::make_api_version(0, 1, 3, 0));
        let instance = entry
            .create_instance(&vk::InstanceCreateInfo::default().application_info(&app), None)
            .map_err(|e| format!("vkCreateInstance: {e}"))?;
        let guard = InstanceGuard(Some(&instance));
        let video_inst = ash::khr::video_queue::Instance::new(&entry, &instance);
        let devs = instance.enumerate_physical_devices().map_err(|e| format!("enumerate: {e}"))?;
        let mut cands = Vec::new();
        for &pd in &devs {
            let mut id = vk::PhysicalDeviceIDProperties::default();
            let mut p2 = vk::PhysicalDeviceProperties2::default().push_next(&mut id);
            instance.get_physical_device_properties2(pd, &mut p2);
            let discrete = p2.properties.device_type == vk::PhysicalDeviceType::DISCRETE_GPU;
            let qfs = instance.get_physical_device_queue_family_properties(pd);
            let encode = qfs.iter().any(|q| q.queue_flags.contains(vk::QueueFlags::VIDEO_ENCODE_KHR));
            cands.push(Candidate { uuid: id.device_uuid, driver_uuid: id.driver_uuid, discrete, encode });
        }
        let Some(idx) = pick_device(&cands, want) else {
            return Err("no GPU with the game's device and driver".into());
        };
        let phys = devs[idx];
        let mut id = vk::PhysicalDeviceIDProperties::default();
        let mut drv = vk::PhysicalDeviceDriverProperties::default();
        let mut p2 = vk::PhysicalDeviceProperties2::default().push_next(&mut id).push_next(&mut drv);
        instance.get_physical_device_properties2(phys, &mut p2);
        let name = p2.properties.device_name_as_c_str().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        if p2.properties.api_version < vk::make_api_version(0, 1, 3, 0) {
            return Err(format!("{name}: Vulkan 1.3 required"));
        }
        let exts = instance.enumerate_device_extension_properties(phys).unwrap_or_default();

        // Queue families with their video codec operations.
        let n = instance.get_physical_device_queue_family_properties2_len(phys);
        let mut vprops = vec![vk::QueueFamilyVideoPropertiesKHR::default(); n];
        let mut qprops: Vec<vk::QueueFamilyProperties2> = vprops
            .iter_mut()
            .map(|v| vk::QueueFamilyProperties2::default().push_next(v))
            .collect();
        instance.get_physical_device_queue_family_properties2(phys, &mut qprops);
        let flags: Vec<vk::QueueFlags> = qprops.iter().map(|q| q.queue_family_properties.queue_flags).collect();
        drop(qprops);
        // Compute: a compute-only family (async compute, away from the game's graphics queue).
        let compute_qf = flags
            .iter()
            .position(|f| f.contains(vk::QueueFlags::COMPUTE) && !f.contains(vk::QueueFlags::GRAPHICS))
            .or_else(|| flags.iter().position(|f| f.contains(vk::QueueFlags::COMPUTE)))
            .ok_or("no compute queue")? as u32;
        let has_video = has_ext(&exts, ash::khr::video_queue::NAME) && has_ext(&exts, ash::khr::video_encode_queue::NAME);
        let encode_qf = if has_video {
            flags.iter().position(|f| f.contains(vk::QueueFlags::VIDEO_ENCODE_KHR)).map(|i| i as u32)
        } else {
            None
        };
        let ops = encode_qf.map(|q| vprops[q as usize].video_codec_operations).unwrap_or_default();
        let encode = EncodeSupport {
            h264: ops.contains(vk::VideoCodecOperationFlagsKHR::ENCODE_H264) && has_ext(&exts, ash::khr::video_encode_h264::NAME),
            h265: ops.contains(vk::VideoCodecOperationFlagsKHR::ENCODE_H265) && has_ext(&exts, ash::khr::video_encode_h265::NAME),
            av1: ops.as_raw() & 0x0004_0000 != 0 && has_ext(&exts, c"VK_KHR_video_encode_av1"),
        };

        let mut ext_names: Vec<*const i8> = vec![
            ash::khr::external_memory_fd::NAME.as_ptr(),
            ash::khr::external_semaphore_fd::NAME.as_ptr(),
        ];
        for n in [ash::khr::external_memory_fd::NAME, ash::khr::external_semaphore_fd::NAME] {
            if !has_ext(&exts, n) {
                return Err(format!("{name}: {} missing", n.to_string_lossy()));
            }
        }
        if encode_qf.is_some() {
            ext_names.push(ash::khr::video_queue::NAME.as_ptr());
            ext_names.push(ash::khr::video_encode_queue::NAME.as_ptr());
            if encode.h264 {
                ext_names.push(ash::khr::video_encode_h264::NAME.as_ptr());
            }
            if encode.h265 {
                ext_names.push(ash::khr::video_encode_h265::NAME.as_ptr());
            }
        }
        let global_prio = has_ext(&exts, ash::khr::global_priority::NAME);
        if global_prio {
            ext_names.push(ash::khr::global_priority::NAME.as_ptr());
        }

        let prio = [0.0f32];
        let mut low_c = vk::DeviceQueueGlobalPriorityCreateInfoKHR::default().global_priority(vk::QueueGlobalPriorityKHR::LOW);
        let mut low_e = vk::DeviceQueueGlobalPriorityCreateInfoKHR::default().global_priority(vk::QueueGlobalPriorityKHR::LOW);
        let mut qcis = vec![{
            let ci = vk::DeviceQueueCreateInfo::default().queue_family_index(compute_qf).queue_priorities(&prio);
            if global_prio {
                ci.push_next(&mut low_c)
            } else {
                ci
            }
        }];
        if let Some(e) = encode_qf.filter(|&e| e != compute_qf) {
            let ci = vk::DeviceQueueCreateInfo::default().queue_family_index(e).queue_priorities(&prio);
            qcis.push(if global_prio { ci.push_next(&mut low_e) } else { ci });
        }
        let mut f11 = vk::PhysicalDeviceVulkan11Features::default();
        let mut f12 = vk::PhysicalDeviceVulkan12Features::default();
        let mut f13 = vk::PhysicalDeviceVulkan13Features::default();
        {
            let mut f2 = vk::PhysicalDeviceFeatures2::default().push_next(&mut f11).push_next(&mut f12).push_next(&mut f13);
            instance.get_physical_device_features2(phys, &mut f2);
        }
        if f12.timeline_semaphore == 0 || f13.synchronization2 == 0 {
            return Err(format!("{name}: timeline semaphores and synchronization2 required"));
        }
        let mut e11 = vk::PhysicalDeviceVulkan11Features::default().sampler_ycbcr_conversion(f11.sampler_ycbcr_conversion != 0);
        let mut e12 = vk::PhysicalDeviceVulkan12Features::default().timeline_semaphore(true);
        let mut e13 = vk::PhysicalDeviceVulkan13Features::default().synchronization2(true);
        let dci = vk::DeviceCreateInfo::default()
            .queue_create_infos(&qcis)
            .enabled_extension_names(&ext_names)
            .push_next(&mut e11)
            .push_next(&mut e12)
            .push_next(&mut e13);
        let device = instance.create_device(phys, &dci, None).map_err(|e| format!("vkCreateDevice: {e}"))?;
        // From here on nothing can fail: the instance belongs to the Gpu.
        std::mem::forget(guard);
        let compute_q = device.get_device_queue(compute_qf, 0);
        let encode_q = encode_qf.map(|q| device.get_device_queue(q, 0)).unwrap_or_default();
        let mem_props = instance.get_physical_device_memory_properties(phys);
        let ext_mem_fd = ash::khr::external_memory_fd::Device::new(&instance, &device);
        let ext_sem_fd = ash::khr::external_semaphore_fd::Device::new(&instance, &device);
        let (video_dev, video_enc) = if encode_qf.is_some() {
            (
                Some(ash::khr::video_queue::Device::new(&instance, &device)),
                Some(ash::khr::video_encode_queue::Device::new(&instance, &device)),
            )
        } else {
            (None, None)
        };
        Ok(Gpu {
            entry,
            instance,
            phys,
            device,
            name,
            device_uuid: id.device_uuid,
            driver_uuid: id.driver_uuid,
            driver_id: drv.driver_id,
            mem_props,
            compute_qf,
            compute_q,
            encode_qf,
            encode_q,
            encode,
            ext_mem_fd,
            ext_sem_fd,
            video_inst: encode_qf.map(|_| video_inst),
            video_dev,
            video_enc,
            lost: AtomicBool::new(false),
        })
    }

    /// Record a Vulkan result: `ERROR_DEVICE_LOST` marks the whole device dead. Returns `r`.
    pub fn note(&self, r: vk::Result) -> vk::Result {
        if r == vk::Result::ERROR_DEVICE_LOST {
            self.lost.store(true, Ordering::Release);
        }
        r
    }

    /// Some call on this device reported device loss.
    pub fn is_lost(&self) -> bool {
        self.lost.load(Ordering::Acquire)
    }

    /// Memory type with all `want` flags among `bits` (then any of `bits` if `fallback`).
    pub fn mem_type(&self, bits: u32, want: vk::MemoryPropertyFlags, fallback: bool) -> Option<u32> {
        let n = self.mem_props.memory_type_count as usize;
        let ok = |i: usize| bits & (1 << i) != 0;
        (0..n)
            .find(|&i| ok(i) && self.mem_props.memory_types[i].property_flags.contains(want))
            .or_else(|| if fallback { (0..n).find(|&i| ok(i)) } else { None })
            .map(|i| i as u32)
    }

    /// A buffer with its own memory, mapped when host visible.
    pub fn buffer(&self, size: u64, usage: vk::BufferUsageFlags, host: bool, pnext: Option<&mut vk::VideoProfileListInfoKHR>) -> Result<Buffer, String> {
        unsafe {
            let mut ci = vk::BufferCreateInfo::default().size(size).usage(usage).sharing_mode(vk::SharingMode::EXCLUSIVE);
            if let Some(p) = pnext {
                ci = ci.push_next(p);
            }
            let buf = self.device.create_buffer(&ci, None).map_err(|e| format!("vkCreateBuffer: {e}"))?;
            let req = self.device.get_buffer_memory_requirements(buf);
            let want = if host {
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT | vk::MemoryPropertyFlags::HOST_CACHED
            } else {
                vk::MemoryPropertyFlags::DEVICE_LOCAL
            };
            let ty = self
                .mem_type(req.memory_type_bits, want, !host)
                .or_else(|| {
                    host.then(|| self.mem_type(req.memory_type_bits, vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT, false))
                        .flatten()
                })
                .ok_or("no memory type for buffer")?;
            let mem = match self.device.allocate_memory(&vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(ty), None) {
                Ok(m) => m,
                Err(e) => {
                    self.device.destroy_buffer(buf, None);
                    return Err(format!("vkAllocateMemory: {e}"));
                }
            };
            let mut b = Buffer { buf, mem, ptr: std::ptr::null_mut(), size };
            if let Err(e) = self.device.bind_buffer_memory(buf, mem, 0) {
                self.destroy_buffer(&mut b);
                return Err(format!("vkBindBufferMemory: {e}"));
            }
            if host {
                match self.device.map_memory(mem, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty()) {
                    Ok(p) => b.ptr = p as *mut u8,
                    Err(e) => {
                        self.destroy_buffer(&mut b);
                        return Err(format!("vkMapMemory: {e}"));
                    }
                }
            }
            Ok(b)
        }
    }

    pub fn destroy_buffer(&self, b: &mut Buffer) {
        unsafe {
            if b.buf != vk::Buffer::null() {
                self.device.destroy_buffer(b.buf, None);
                self.device.free_memory(b.mem, None);
            }
        }
        *b = Buffer::default();
    }

    /// Bind device-local memory to `img`.
    pub fn bind_image(&self, img: vk::Image) -> Result<vk::DeviceMemory, String> {
        unsafe {
            let req = self.device.get_image_memory_requirements(img);
            let ty = self.mem_type(req.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL, true).ok_or("no image memory type")?;
            let mem = self
                .device
                .allocate_memory(&vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(ty), None)
                .map_err(|e| format!("vkAllocateMemory: {e}"))?;
            if let Err(e) = self.device.bind_image_memory(img, mem, 0) {
                self.device.free_memory(mem, None);
                return Err(format!("vkBindImageMemory: {e}"));
            }
            Ok(mem)
        }
    }
}

impl Drop for Gpu {
    fn drop(&mut self) {
        unsafe {
            let _ = self.device.device_wait_idle();
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

#[derive(Default)]
pub struct Buffer {
    pub buf: vk::Buffer,
    pub mem: vk::DeviceMemory,
    pub ptr: *mut u8,
    pub size: u64,
}

unsafe impl Send for Buffer {}

/// Format whose bytes are copied verbatim from a swapchain format (sRGB -> UNORM views, so the
/// shader reads the stored values, not linearised ones).
pub fn unorm_of(f: vk::Format) -> vk::Format {
    match f {
        vk::Format::B8G8R8A8_SRGB => vk::Format::B8G8R8A8_UNORM,
        vk::Format::R8G8B8A8_SRGB => vk::Format::R8G8B8A8_UNORM,
        vk::Format::A8B8G8R8_SRGB_PACK32 => vk::Format::A8B8G8R8_UNORM_PACK32,
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_choice_prefers_uuid_then_encoder_then_discrete() {
        let c = vec![
            Candidate { uuid: [1; 16], driver_uuid: [7; 16], discrete: false, encode: false },
            Candidate { uuid: [2; 16], driver_uuid: [7; 16], discrete: true, encode: false },
            Candidate { uuid: [3; 16], driver_uuid: [7; 16], discrete: true, encode: true },
            // The same GPU through a second driver (e.g. two Vulkan drivers for one card).
            Candidate { uuid: [1; 16], driver_uuid: [8; 16], discrete: false, encode: true },
        ];
        let m = |d: u8, r: u8| Some(DeviceMatch { device_uuid: [d; 16], driver_uuid: [r; 16] });
        assert_eq!(pick_device(&c, m(1, 7)), Some(0), "the game's GPU, even without an encoder");
        assert_eq!(pick_device(&c, m(1, 8)), Some(3), "and the game's driver for that GPU");
        assert_eq!(pick_device(&c, m(1, 9)), None, "same GPU, other driver: opaque memory is not importable");
        assert_eq!(pick_device(&c, m(9, 7)), None, "never a different GPU for import");
        assert_eq!(pick_device(&c[..3], None), Some(2));
        assert_eq!(pick_device(&c[..2], None), Some(1));
        assert_eq!(pick_device(&[], None), None);
    }

    #[test]
    fn srgb_formats_map_to_their_unorm_twins() {
        assert_eq!(unorm_of(vk::Format::B8G8R8A8_SRGB), vk::Format::B8G8R8A8_UNORM);
        assert_eq!(unorm_of(vk::Format::A2B10G10R10_UNORM_PACK32), vk::Format::A2B10G10R10_UNORM_PACK32);
    }
}

#[cfg(test)]
mod probe_tests {
    use super::*;

    /// `VK_DRIVER_FILES=... cargo test -p nfua-capture-d -- --ignored ext_semaphore_probe --nocapture`
    #[test]
    #[ignore]
    fn ext_semaphore_probe() {
        let g = Gpu::open(None).unwrap();
        for (name, ty) in [("binary", vk::SemaphoreType::BINARY), ("timeline", vk::SemaphoreType::TIMELINE)] {
            let mut ti = vk::SemaphoreTypeCreateInfo::default().semaphore_type(ty);
            let info = vk::PhysicalDeviceExternalSemaphoreInfo::default().handle_type(vk::ExternalSemaphoreHandleTypeFlags::OPAQUE_FD).push_next(&mut ti);
            let mut out = vk::ExternalSemaphoreProperties::default();
            unsafe { g.instance.get_physical_device_external_semaphore_properties(g.phys, &info, &mut out) };
            for (hn, h) in [("opaque", vk::ExternalSemaphoreHandleTypeFlags::OPAQUE_FD), ("sync", vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD)] {
                let mut ti2 = vk::SemaphoreTypeCreateInfo::default().semaphore_type(ty);
                let info2 = vk::PhysicalDeviceExternalSemaphoreInfo::default().handle_type(h).push_next(&mut ti2);
                let mut o2 = vk::ExternalSemaphoreProperties::default();
                unsafe { g.instance.get_physical_device_external_semaphore_properties(g.phys, &info2, &mut o2) };
                println!("{} {name} {hn}: export={:?} compat={:?}", g.name, o2.external_semaphore_features, o2.compatible_handle_types);
            }
            let _ = out;
        }
    }
}
