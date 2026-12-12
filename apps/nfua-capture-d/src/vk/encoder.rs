//! Hardware encoder on `VK_KHR_video_encode_queue` (H.264 / H.265): the GPU's video engine driven
//! through Vulkan only. One command buffer converts RGB to NV12 on a low-priority compute queue,
//! the next encodes on the video queue; one fence per frame.
//!
//! Stream shape for clips: IDR every `gop` frames, P frames with one reference, no B frames
//! (lowest latency, smallest encoder memory, exact trim points).

use std::ffi::c_void;
use std::ptr;

use ash::vk;
use ash::vk::native as nv;

use super::csc::Csc;
use super::{Buffer, Gpu};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoCodec {
    H264,
    H265,
}

impl VideoCodec {
    pub fn name(self) -> &'static str {
        match self {
            VideoCodec::H264 => "h264",
            VideoCodec::H265 => "hevc",
        }
    }

    fn op(self) -> vk::VideoCodecOperationFlagsKHR {
        match self {
            VideoCodec::H264 => vk::VideoCodecOperationFlagsKHR::ENCODE_H264,
            VideoCodec::H265 => vk::VideoCodecOperationFlagsKHR::ENCODE_H265,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EncoderConfig {
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Average bits per second.
    pub bitrate: u64,
    /// Frames per GOP (IDR period).
    pub gop: u32,
    pub full_range: bool,
}

/// Default bitrate: 0.08 bits per pixel per frame, HEVC 30 % less, clamped to 2..150 Mbps.
/// `VkQueryResultStatusKHR` values of the feedback query.
const QUERY_RESULT_STATUS_COMPLETE: i32 = 1;
const QUERY_RESULT_STATUS_INSUFFICIENT_BITSTREAM_BUFFER_RANGE: i32 = -1_000_299_000;

pub fn auto_bitrate(w: u32, h: u32, fps: u32, codec: VideoCodec) -> u64 {
    let bpp = match codec {
        VideoCodec::H264 => 0.08,
        VideoCodec::H265 => 0.056,
    };
    ((w as f64 * h as f64 * fps as f64 * bpp) as u64).clamp(2_000_000, 150_000_000)
}

/// Coded size: the picture rounded up to the encoder's granularity (and 16).
pub fn coded_extent(w: u32, h: u32, gran: vk::Extent2D) -> (u32, u32) {
    let gw = gran.width.max(16);
    let gh = gran.height.max(16);
    (w.div_ceil(gw) * gw, h.div_ceil(gh) * gh)
}

/// One encoded access unit (Annex-B, parameter sets in front of every IDR).
#[derive(Debug)]
pub struct EncodedFrame {
    pub data: Vec<u8>,
    pub key: bool,
}

/// What the input of one frame is: an image in GENERAL layout whose contents are already
/// visible to our compute queue (an imported slot is acquired by the worker before this).
pub struct InputImage {
    pub image: vk::Image,
    pub view: vk::ImageView,
    /// Full size of the image. The encoded picture is its even-sized top-left part, sampled
    /// 1:1 (normalising by the image's own size keeps odd sizes free of any stretch).
    pub content: (u32, u32),
}

/// Bitstream buffer growth limit after an "insufficient range" result.
const MAX_BITSTREAM: u64 = 64 << 20;

/// Profile structs, boxed so the raw `pNext` pointers stay valid for the encoder's lifetime.
struct Profile {
    usage: vk::VideoEncodeUsageInfoKHR<'static>,
    h264: vk::VideoEncodeH264ProfileInfoKHR<'static>,
    h265: vk::VideoEncodeH265ProfileInfoKHR<'static>,
    profile: vk::VideoProfileInfoKHR<'static>,
    list: vk::VideoProfileListInfoKHR<'static>,
}

fn profile(codec: VideoCodec) -> Box<Profile> {
    let mut p = Box::new(Profile {
        usage: vk::VideoEncodeUsageInfoKHR::default()
            .video_usage_hints(vk::VideoEncodeUsageFlagsKHR::RECORDING)
            .video_content_hints(vk::VideoEncodeContentFlagsKHR::RENDERED)
            .tuning_mode(vk::VideoEncodeTuningModeKHR::DEFAULT),
        h264: vk::VideoEncodeH264ProfileInfoKHR::default().std_profile_idc(nv::StdVideoH264ProfileIdc_STD_VIDEO_H264_PROFILE_IDC_HIGH),
        h265: vk::VideoEncodeH265ProfileInfoKHR::default().std_profile_idc(nv::StdVideoH265ProfileIdc_STD_VIDEO_H265_PROFILE_IDC_MAIN),
        profile: vk::VideoProfileInfoKHR::default()
            .video_codec_operation(codec.op())
            .chroma_subsampling(vk::VideoChromaSubsamplingFlagsKHR::TYPE_420)
            .luma_bit_depth(vk::VideoComponentBitDepthFlagsKHR::TYPE_8)
            .chroma_bit_depth(vk::VideoComponentBitDepthFlagsKHR::TYPE_8),
        list: vk::VideoProfileListInfoKHR::default(),
    });
    // Game capture: rendered content, recorded; the driver may pick a faster preset for it.
    let usage = &p.usage as *const _ as *mut c_void;
    p.h264.p_next = usage;
    p.h265.p_next = usage;
    p.profile.p_next = match codec {
        VideoCodec::H264 => &p.h264 as *const _ as *const c_void,
        VideoCodec::H265 => &p.h265 as *const _ as *const c_void,
    };
    p.list.profile_count = 1;
    p.list.p_profiles = &p.profile;
    p
}

/// Rate control, boxed for the same reason.
struct RateControl {
    layer: vk::VideoEncodeRateControlLayerInfoKHR<'static>,
    layer_h264: vk::VideoEncodeH264RateControlLayerInfoKHR<'static>,
    layer_h265: vk::VideoEncodeH265RateControlLayerInfoKHR<'static>,
    h264: vk::VideoEncodeH264RateControlInfoKHR<'static>,
    h265: vk::VideoEncodeH265RateControlInfoKHR<'static>,
    info: vk::VideoEncodeRateControlInfoKHR<'static>,
}

pub struct VkEncoder {
    pub cfg: EncoderConfig,
    pub coded: (u32, u32),
    prof: Box<Profile>,
    rc: Option<Box<RateControl>>,
    session: vk::VideoSessionKHR,
    session_mem: Vec<vk::DeviceMemory>,
    params: vk::VideoSessionParametersKHR,
    src_img: vk::Image,
    src_mem: vk::DeviceMemory,
    src_view: vk::ImageView,
    dpb_img: vk::Image,
    dpb_mem: vk::DeviceMemory,
    dpb_view: vk::ImageView,
    bitstream: Buffer,
    bitstream_range: u64,
    bitstream_align: u64,
    query: vk::QueryPool,
    pub csc: Csc,
    cpool: vk::CommandPool,
    ccb: vk::CommandBuffer,
    epool: vk::CommandPool,
    ecb: vk::CommandBuffer,
    sem: vk::Semaphore,
    fence: vk::Fence,
    /// Parameter sets (Annex-B) put in front of every IDR.
    pub header: Vec<u8>,
    gop_index: u32,
    cur_slot: u32,
    idr_id: u32,
    started: bool,
    dpb_ready: bool,
    gop_remaining: bool,
    quality: Box<vk::VideoEncodeQualityLevelInfoKHR<'static>>,
    prev_ref: RefState,
    pub frames: u64,
    /// The last frame's fence did not signal in time: it is never reset before it does.
    fence_pending: bool,
    /// Something was submitted (teardown drains our queues first).
    submitted: bool,
    /// A half-submitted frame left the hand-over semaphore signalled: rebuild the encoder.
    pub broken: bool,
}

#[derive(Clone, Copy, Default)]
struct RefState {
    frame_num: u32,
    poc: i32,
    idr: bool,
}

unsafe impl Send for VkEncoder {}

fn ck(r: vk::Result, what: &str) -> Result<(), String> {
    if r == vk::Result::SUCCESS {
        Ok(())
    } else {
        Err(format!("{what}: {r}"))
    }
}

/// Quality level used for capture: `NFUA_CAPTURE_QUALITY_LEVEL` if set (measurements), else 0.
pub fn quality_level(caps: &Caps) -> u32 {
    let max = caps.max_quality_levels.max(1) - 1;
    std::env::var("NFUA_CAPTURE_QUALITY_LEVEL").ok().and_then(|v| v.parse().ok()).unwrap_or(0).min(max)
}

/// The encoder's view of the capabilities it needs (pure data, from the driver).
#[derive(Clone, Copy, Debug)]
pub struct Caps {
    pub min_coded: vk::Extent2D,
    pub max_coded: vk::Extent2D,
    pub granularity: vk::Extent2D,
    pub max_dpb_slots: u32,
    pub max_refs: u32,
    pub rc_modes: vk::VideoEncodeRateControlModeFlagsKHR,
    pub max_bitrate: u64,
    pub bitstream_size_align: u64,
    pub std_header: vk::ExtensionProperties,
    pub h264_level: nv::StdVideoH264LevelIdc,
    pub h265_level: nv::StdVideoH265LevelIdc,
    pub ctb_log2: u32,
    pub tb_min_log2: u32,
    pub tb_max_log2: u32,
    pub requires_gop_remaining: bool,
    pub max_quality_levels: u32,
}

/// Query what the GPU can do for `codec` (8-bit 4:2:0).
pub fn query_caps(gpu: &Gpu, codec: VideoCodec) -> Result<Caps, String> {
    let vi = gpu.video_inst.as_ref().ok_or("no video encode queue")?;
    let prof = profile(codec);
    let mut h264 = vk::VideoEncodeH264CapabilitiesKHR::default();
    let mut h265 = vk::VideoEncodeH265CapabilitiesKHR::default();
    let mut enc = vk::VideoEncodeCapabilitiesKHR::default();
    let mut caps = vk::VideoCapabilitiesKHR::default();
    enc.p_next = match codec {
        VideoCodec::H264 => &mut h264 as *mut _ as *mut c_void,
        VideoCodec::H265 => &mut h265 as *mut _ as *mut c_void,
    };
    caps.p_next = &mut enc as *mut _ as *mut c_void;
    unsafe {
        ck((vi.fp().get_physical_device_video_capabilities_khr)(gpu.phys, &prof.profile, &mut caps), "video capabilities")?;
    }
    let (ctb_log2, tb_min, tb_max) = if codec == VideoCodec::H265 {
        let c = h265.ctb_sizes;
        let ctb = if c.contains(vk::VideoEncodeH265CtbSizeFlagsKHR::TYPE_32) {
            5
        } else if c.contains(vk::VideoEncodeH265CtbSizeFlagsKHR::TYPE_64) {
            6
        } else {
            4
        };
        let t = h265.transform_block_sizes;
        let has = |f| t.contains(f);
        let min = if has(vk::VideoEncodeH265TransformBlockSizeFlagsKHR::TYPE_4) { 2 } else if has(vk::VideoEncodeH265TransformBlockSizeFlagsKHR::TYPE_8) { 3 } else { 4 };
        let max = if has(vk::VideoEncodeH265TransformBlockSizeFlagsKHR::TYPE_32) { 5 } else if has(vk::VideoEncodeH265TransformBlockSizeFlagsKHR::TYPE_16) { 4 } else { 3 };
        // Never let max < min reach the SPS (a driver reporting only large blocks).
        let max = max.min(ctb).max(min);
        (ctb, min, max)
    } else {
        (4, 2, 3)
    };
    Ok(Caps {
        min_coded: caps.min_coded_extent,
        max_coded: caps.max_coded_extent,
        granularity: enc.encode_input_picture_granularity,
        max_dpb_slots: caps.max_dpb_slots,
        max_refs: caps.max_active_reference_pictures,
        rc_modes: enc.rate_control_modes,
        max_bitrate: enc.max_bitrate,
        bitstream_size_align: caps.min_bitstream_buffer_size_alignment.max(1),
        std_header: caps.std_header_version,
        h264_level: h264.max_level_idc,
        h265_level: h265.max_level_idc,
        ctb_log2,
        tb_min_log2: tb_min,
        tb_max_log2: tb_max,
        max_quality_levels: enc.max_quality_levels,
        requires_gop_remaining: match codec {
            VideoCodec::H264 => h264.requires_gop_remaining_frames != 0,
            VideoCodec::H265 => h265.requires_gop_remaining_frames != 0,
        },
    })
}

/// A video picture format for `usage`. The encoder source must be exactly NV12 with every
/// usage we give it (the RGB->NV12 pass copies two planes into it); the DPB may be anything
/// the driver lists.
fn video_format(gpu: &Gpu, prof: &Profile, usage: vk::ImageUsageFlags, require_nv12: bool) -> Result<vk::Format, String> {
    let vi = gpu.video_inst.as_ref().ok_or("no video queue")?;
    let mut list = prof.list;
    let info = vk::PhysicalDeviceVideoFormatInfoKHR { p_next: &mut list as *mut _ as *const c_void, image_usage: usage, ..Default::default() };
    unsafe {
        let mut n = 0u32;
        ck((vi.fp().get_physical_device_video_format_properties_khr)(gpu.phys, &info, &mut n, ptr::null_mut()), "video formats")?;
        let mut v = vec![vk::VideoFormatPropertiesKHR::default(); n as usize];
        ck((vi.fp().get_physical_device_video_format_properties_khr)(gpu.phys, &info, &mut n, v.as_mut_ptr()), "video formats")?;
        v.truncate(n as usize);
        pick_video_format(&v, usage, require_nv12).ok_or_else(|| if require_nv12 { "the encoder takes no NV12 input".into() } else { "no video format".into() })
    }
}

/// Choice among the driver's video formats (pure, unit-tested).
pub fn pick_video_format(v: &[vk::VideoFormatPropertiesKHR], usage: vk::ImageUsageFlags, require_nv12: bool) -> Option<vk::Format> {
    let nv12 = vk::Format::G8_B8R8_2PLANE_420_UNORM;
    // Drivers report the usage they support per format; a zero mask means "what was asked".
    let fits = |f: &vk::VideoFormatPropertiesKHR| f.image_usage_flags.is_empty() || f.image_usage_flags.contains(usage);
    let exact = v.iter().find(|f| f.format == nv12 && fits(f)).map(|f| f.format);
    if require_nv12 {
        exact
    } else {
        exact.or_else(|| v.iter().find(|f| fits(f)).map(|f| f.format))
    }
}

impl VkEncoder {
    pub fn new(gpu: &Gpu, cfg: EncoderConfig) -> Result<VkEncoder, String> {
        let supported = match cfg.codec {
            VideoCodec::H264 => gpu.encode.h264,
            VideoCodec::H265 => gpu.encode.h265,
        };
        if !supported {
            return Err(format!("{} encode not supported on {}", cfg.codec.name(), gpu.name));
        }
        let caps = query_caps(gpu, cfg.codec)?;
        let (cw, ch) = coded_extent(cfg.width, cfg.height, caps.granularity);
        if cw > caps.max_coded.width || ch > caps.max_coded.height || cw < caps.min_coded.width || ch < caps.min_coded.height {
            return Err(format!("{}x{} outside the encoder's range", cfg.width, cfg.height));
        }
        if caps.max_dpb_slots < 2 || caps.max_refs < 1 {
            return Err("encoder has no reference pictures".into());
        }
        unsafe { Self::build(gpu, cfg, caps, cw, ch) }
    }

    unsafe fn build(gpu: &Gpu, cfg: EncoderConfig, caps: Caps, cw: u32, ch: u32) -> Result<VkEncoder, String> {
        let mut e = VkEncoder {
            cfg,
            coded: (cw, ch),
            prof: profile(cfg.codec),
            rc: None,
            session: vk::VideoSessionKHR::null(),
            session_mem: Vec::new(),
            params: vk::VideoSessionParametersKHR::null(),
            src_img: vk::Image::null(),
            src_mem: vk::DeviceMemory::null(),
            src_view: vk::ImageView::null(),
            dpb_img: vk::Image::null(),
            dpb_mem: vk::DeviceMemory::null(),
            dpb_view: vk::ImageView::null(),
            bitstream: Buffer::default(),
            bitstream_range: 0,
            bitstream_align: caps.bitstream_size_align,
            query: vk::QueryPool::null(),
            csc: Csc::null(),
            cpool: vk::CommandPool::null(),
            ccb: vk::CommandBuffer::null(),
            epool: vk::CommandPool::null(),
            ecb: vk::CommandBuffer::null(),
            sem: vk::Semaphore::null(),
            fence: vk::Fence::null(),
            header: Vec::new(),
            gop_index: 0,
            cur_slot: 0,
            idr_id: 0,
            started: false,
            dpb_ready: false,
            gop_remaining: caps.requires_gop_remaining,
            quality: Box::new(vk::VideoEncodeQualityLevelInfoKHR::default().quality_level(quality_level(&caps))),
            prev_ref: RefState::default(),
            frames: 0,
            fence_pending: false,
            submitted: false,
            broken: false,
        };
        match e.fill(gpu, &caps) {
            Ok(()) => Ok(e),
            Err(err) => {
                // Everything made so far goes (nothing was submitted).
                e.destroy(gpu);
                Err(err)
            }
        }
    }

    /// Create every object; each one is stored as soon as it exists, so a failure part-way is
    /// cleaned up by [`Self::destroy`].
    unsafe fn fill(&mut self, gpu: &Gpu, caps: &Caps) -> Result<(), String> {
        let d = &gpu.device;
        let cfg = self.cfg;
        let (cw, ch) = self.coded;
        let vq = gpu.video_dev.as_ref().ok_or("no video queue")?;
        let encode_qf = gpu.encode_qf.ok_or("no video queue")?;
        let src_fmt = video_format(gpu, &self.prof, vk::ImageUsageFlags::VIDEO_ENCODE_SRC_KHR | vk::ImageUsageFlags::TRANSFER_DST, true)?;
        let dpb_fmt = video_format(gpu, &self.prof, vk::ImageUsageFlags::VIDEO_ENCODE_DPB_KHR, false)?;
        let extent = vk::Extent2D { width: cw, height: ch };

        // Session + its memory.
        let sci = vk::VideoSessionCreateInfoKHR {
            queue_family_index: encode_qf,
            p_video_profile: &self.prof.profile,
            picture_format: src_fmt,
            max_coded_extent: extent,
            reference_picture_format: dpb_fmt,
            max_dpb_slots: 2,
            max_active_reference_pictures: 1,
            p_std_header_version: &caps.std_header,
            ..Default::default()
        };
        ck((vq.fp().create_video_session_khr)(d.handle(), &sci, ptr::null(), &mut self.session), "vkCreateVideoSessionKHR")?;
        let mut n = 0u32;
        ck((vq.fp().get_video_session_memory_requirements_khr)(d.handle(), self.session, &mut n, ptr::null_mut()), "session memory")?;
        let mut reqs = vec![vk::VideoSessionMemoryRequirementsKHR::default(); n as usize];
        ck((vq.fp().get_video_session_memory_requirements_khr)(d.handle(), self.session, &mut n, reqs.as_mut_ptr()), "session memory")?;
        let mut binds = Vec::new();
        for r in &reqs {
            let ty = gpu
                .mem_type(r.memory_requirements.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL, true)
                .ok_or("no session memory type")?;
            let m = d
                .allocate_memory(&vk::MemoryAllocateInfo::default().allocation_size(r.memory_requirements.size).memory_type_index(ty), None)
                .map_err(|e| format!("session memory: {e}"))?;
            self.session_mem.push(m);
            binds.push(vk::BindVideoSessionMemoryInfoKHR {
                memory_bind_index: r.memory_bind_index,
                memory: m,
                memory_offset: 0,
                memory_size: r.memory_requirements.size,
                ..Default::default()
            });
        }
        ck((vq.fp().bind_video_session_memory_khr)(d.handle(), self.session, binds.len() as u32, binds.as_ptr()), "bind session memory")?;

        // Parameter sets.
        let (params, header) = Self::make_params(gpu, &cfg, caps, self.session, cw, ch)?;
        self.params = params;
        self.header = header;

        // Images (with the profile list, as every video resource needs).
        let mut list = self.prof.list;
        self.src_img = d
            .create_image(
                &vk::ImageCreateInfo::default()
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(src_fmt)
                    .extent(vk::Extent3D { width: cw, height: ch, depth: 1 })
                    .mip_levels(1)
                    .array_layers(1)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .tiling(vk::ImageTiling::OPTIMAL)
                    .usage(vk::ImageUsageFlags::VIDEO_ENCODE_SRC_KHR | vk::ImageUsageFlags::TRANSFER_DST)
                    .initial_layout(vk::ImageLayout::UNDEFINED)
                    .push_next(&mut list),
                None,
            )
            .map_err(|e| format!("src image: {e}"))?;
        self.src_mem = gpu.bind_image(self.src_img)?;
        self.src_view = d
            .create_image_view(
                &vk::ImageViewCreateInfo::default()
                    .image(self.src_img)
                    .view_type(vk::ImageViewType::TYPE_2D)
                    .format(src_fmt)
                    .subresource_range(vk::ImageSubresourceRange::default().aspect_mask(vk::ImageAspectFlags::COLOR).level_count(1).layer_count(1)),
                None,
            )
            .map_err(|e| format!("src view: {e}"))?;
        let mut list = self.prof.list;
        self.dpb_img = d
            .create_image(
                &vk::ImageCreateInfo::default()
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(dpb_fmt)
                    .extent(vk::Extent3D { width: cw, height: ch, depth: 1 })
                    .mip_levels(1)
                    .array_layers(2)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .tiling(vk::ImageTiling::OPTIMAL)
                    .usage(vk::ImageUsageFlags::VIDEO_ENCODE_DPB_KHR)
                    .initial_layout(vk::ImageLayout::UNDEFINED)
                    .push_next(&mut list),
                None,
            )
            .map_err(|e| format!("dpb image: {e}"))?;
        self.dpb_mem = gpu.bind_image(self.dpb_img)?;
        self.dpb_view = d
            .create_image_view(
                &vk::ImageViewCreateInfo::default()
                    .image(self.dpb_img)
                    .view_type(vk::ImageViewType::TYPE_2D_ARRAY)
                    .format(dpb_fmt)
                    .subresource_range(vk::ImageSubresourceRange::default().aspect_mask(vk::ImageAspectFlags::COLOR).level_count(1).layer_count(2)),
                None,
            )
            .map_err(|e| format!("dpb view: {e}"))?;

        // Bitstream buffer (host-visible: the bytes are read right after the fence). Raw NV12
        // size is a generous first guess; an "insufficient range" result grows it.
        self.alloc_bitstream(gpu, (cw as u64 * ch as u64 * 3 / 2).max(1 << 20))?;

        // Feedback query.
        let mut fb = vk::QueryPoolVideoEncodeFeedbackCreateInfoKHR::default()
            .encode_feedback_flags(vk::VideoEncodeFeedbackFlagsKHR::BITSTREAM_BUFFER_OFFSET | vk::VideoEncodeFeedbackFlagsKHR::BITSTREAM_BYTES_WRITTEN);
        let mut qprof = self.prof.profile;
        fb.p_next = &mut qprof as *mut _ as *const c_void;
        let qci = vk::QueryPoolCreateInfo { p_next: &fb as *const _ as *const c_void, query_type: vk::QueryType::VIDEO_ENCODE_FEEDBACK_KHR, query_count: 1, ..Default::default() };
        self.query = d.create_query_pool(&qci, None).map_err(|e| format!("query pool: {e}"))?;

        self.csc = Csc::new(gpu, cw, ch)?;
        self.cpool = d
            .create_command_pool(&vk::CommandPoolCreateInfo::default().queue_family_index(gpu.compute_qf).flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER), None)
            .map_err(|e| e.to_string())?;
        self.epool = d
            .create_command_pool(&vk::CommandPoolCreateInfo::default().queue_family_index(encode_qf).flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER), None)
            .map_err(|e| e.to_string())?;
        self.ccb = d.allocate_command_buffers(&vk::CommandBufferAllocateInfo::default().command_pool(self.cpool).command_buffer_count(1)).map_err(|e| e.to_string())?[0];
        self.ecb = d.allocate_command_buffers(&vk::CommandBufferAllocateInfo::default().command_pool(self.epool).command_buffer_count(1)).map_err(|e| e.to_string())?[0];
        self.sem = d.create_semaphore(&vk::SemaphoreCreateInfo::default(), None).map_err(|e| e.to_string())?;
        self.fence = d.create_fence(&vk::FenceCreateInfo::default(), None).map_err(|e| e.to_string())?;
        self.rc = Self::rate_control(&cfg, caps);
        Ok(())
    }

    /// (Re)allocate the bitstream buffer for at least `raw` bytes.
    fn alloc_bitstream(&mut self, gpu: &Gpu, raw: u64) -> Result<(), String> {
        let range = raw.div_ceil(self.bitstream_align) * self.bitstream_align;
        let mut list = self.prof.list;
        let b = gpu.buffer(range, vk::BufferUsageFlags::VIDEO_ENCODE_DST_KHR, true, Some(&mut list))?;
        gpu.destroy_buffer(&mut self.bitstream);
        self.bitstream = b;
        self.bitstream_range = range;
        Ok(())
    }

    fn rate_control(cfg: &EncoderConfig, caps: &Caps) -> Option<Box<RateControl>> {
        let modes = caps.rc_modes;
        let mode = if modes.contains(vk::VideoEncodeRateControlModeFlagsKHR::VBR) {
            vk::VideoEncodeRateControlModeFlagsKHR::VBR
        } else if modes.contains(vk::VideoEncodeRateControlModeFlagsKHR::CBR) {
            vk::VideoEncodeRateControlModeFlagsKHR::CBR
        } else {
            return None;
        };
        let cap = if caps.max_bitrate > 0 { caps.max_bitrate } else { u64::MAX };
        let avg = cfg.bitrate.min(cap);
        let max = if mode == vk::VideoEncodeRateControlModeFlagsKHR::VBR { (avg * 3 / 2).min(cap) } else { avg };
        let mut rc = Box::new(RateControl {
            layer: vk::VideoEncodeRateControlLayerInfoKHR::default()
                .average_bitrate(avg)
                .max_bitrate(max)
                .frame_rate_numerator(cfg.fps)
                .frame_rate_denominator(1),
            layer_h264: vk::VideoEncodeH264RateControlLayerInfoKHR::default(),
            layer_h265: vk::VideoEncodeH265RateControlLayerInfoKHR::default(),
            h264: vk::VideoEncodeH264RateControlInfoKHR::default()
                .flags(vk::VideoEncodeH264RateControlFlagsKHR::REGULAR_GOP | vk::VideoEncodeH264RateControlFlagsKHR::REFERENCE_PATTERN_FLAT)
                .gop_frame_count(cfg.gop)
                .idr_period(cfg.gop)
                .consecutive_b_frame_count(0)
                .temporal_layer_count(1),
            h265: vk::VideoEncodeH265RateControlInfoKHR::default()
                .flags(vk::VideoEncodeH265RateControlFlagsKHR::REGULAR_GOP | vk::VideoEncodeH265RateControlFlagsKHR::REFERENCE_PATTERN_FLAT)
                .gop_frame_count(cfg.gop)
                .idr_period(cfg.gop)
                .consecutive_b_frame_count(0)
                .sub_layer_count(1),
            info: vk::VideoEncodeRateControlInfoKHR::default()
                .rate_control_mode(mode)
                .virtual_buffer_size_in_ms(1000)
                .initial_virtual_buffer_size_in_ms(500),
        });
        // The codec layer info is optional, but drivers read it unconditionally.
        rc.layer.p_next = match cfg.codec {
            VideoCodec::H264 => &rc.layer_h264 as *const _ as *const c_void,
            VideoCodec::H265 => &rc.layer_h265 as *const _ as *const c_void,
        };
        rc.info.layer_count = 1;
        rc.info.p_layers = &rc.layer;
        rc.info.p_next = match cfg.codec {
            VideoCodec::H264 => &rc.h264 as *const _ as *const c_void,
            VideoCodec::H265 => &rc.h265 as *const _ as *const c_void,
        };
        Some(rc)
    }

    /// Create the session parameters and fetch their encoded NAL units.
    unsafe fn make_params(gpu: &Gpu, cfg: &EncoderConfig, caps: &Caps, session: vk::VideoSessionKHR, cw: u32, ch: u32) -> Result<(vk::VideoSessionParametersKHR, Vec<u8>), String> {
        let d = &gpu.device;
        let vq = gpu.video_dev.as_ref().ok_or("no video queue")?;
        let venc = gpu.video_enc.as_ref().ok_or("no video queue")?;
        let crop_r = (cw - cfg.width) / 2;
        let crop_b = (ch - cfg.height) / 2;
        let mut params = vk::VideoSessionParametersKHR::null();
        let mut get_h264 = vk::VideoEncodeH264SessionParametersGetInfoKHR::default().write_std_sps(true).write_std_pps(true);
        let mut get_h265 = vk::VideoEncodeH265SessionParametersGetInfoKHR::default().write_std_vps(true).write_std_sps(true).write_std_pps(true);
        match cfg.codec {
            VideoCodec::H264 => {
                let mut vui: nv::StdVideoH264SequenceParameterSetVui = std::mem::zeroed();
                vui.flags.set_video_signal_type_present_flag(1);
                vui.flags.set_video_full_range_flag(cfg.full_range as u32);
                vui.flags.set_color_description_present_flag(1);
                vui.aspect_ratio_idc = nv::StdVideoH264AspectRatioIdc_STD_VIDEO_H264_ASPECT_RATIO_IDC_UNSPECIFIED;
                vui.video_format = 5;
                vui.colour_primaries = 1;
                vui.transfer_characteristics = 1;
                vui.matrix_coefficients = 1;
                let mut sps: nv::StdVideoH264SequenceParameterSet = std::mem::zeroed();
                sps.flags.set_frame_mbs_only_flag(1);
                sps.flags.set_direct_8x8_inference_flag(1);
                sps.flags.set_vui_parameters_present_flag(1);
                sps.flags.set_frame_cropping_flag((crop_r > 0 || crop_b > 0) as u32);
                sps.profile_idc = nv::StdVideoH264ProfileIdc_STD_VIDEO_H264_PROFILE_IDC_HIGH;
                sps.level_idc = caps.h264_level;
                sps.chroma_format_idc = nv::StdVideoH264ChromaFormatIdc_STD_VIDEO_H264_CHROMA_FORMAT_IDC_420;
                sps.log2_max_frame_num_minus4 = 8;
                sps.pic_order_cnt_type = nv::StdVideoH264PocType_STD_VIDEO_H264_POC_TYPE_0;
                sps.log2_max_pic_order_cnt_lsb_minus4 = 8;
                sps.max_num_ref_frames = 1;
                sps.pic_width_in_mbs_minus1 = cw / 16 - 1;
                sps.pic_height_in_map_units_minus1 = ch / 16 - 1;
                sps.frame_crop_right_offset = crop_r;
                sps.frame_crop_bottom_offset = crop_b;
                sps.pSequenceParameterSetVui = &vui;
                let mut pps: nv::StdVideoH264PictureParameterSet = std::mem::zeroed();
                pps.flags.set_entropy_coding_mode_flag(1);
                pps.flags.set_deblocking_filter_control_present_flag(1);
                let spss = [sps];
                let ppss = [pps];
                let add = vk::VideoEncodeH264SessionParametersAddInfoKHR::default().std_sp_ss(&spss).std_pp_ss(&ppss);
                let mut h = vk::VideoEncodeH264SessionParametersCreateInfoKHR::default().max_std_sps_count(1).max_std_pps_count(1).parameters_add_info(&add);
                let mut q = vk::VideoEncodeQualityLevelInfoKHR::default().quality_level(quality_level(caps));
                let ci = vk::VideoSessionParametersCreateInfoKHR::default().video_session(session).push_next(&mut h).push_next(&mut q);
                ck((vq.fp().create_video_session_parameters_khr)(d.handle(), &ci, ptr::null(), &mut params), "session parameters")?;
            }
            VideoCodec::H265 => {
                let mut ptl: nv::StdVideoH265ProfileTierLevel = std::mem::zeroed();
                ptl.flags.set_general_progressive_source_flag(1);
                ptl.flags.set_general_frame_only_constraint_flag(1);
                ptl.general_profile_idc = nv::StdVideoH265ProfileIdc_STD_VIDEO_H265_PROFILE_IDC_MAIN;
                ptl.general_level_idc = caps.h265_level;
                let mut dpbm: nv::StdVideoH265DecPicBufMgr = std::mem::zeroed();
                dpbm.max_dec_pic_buffering_minus1[0] = 1;
                let mut vps: nv::StdVideoH265VideoParameterSet = std::mem::zeroed();
                vps.flags.set_vps_temporal_id_nesting_flag(1);
                vps.flags.set_vps_sub_layer_ordering_info_present_flag(1);
                vps.pDecPicBufMgr = &dpbm;
                vps.pProfileTierLevel = &ptl;
                let mut vui: nv::StdVideoH265SequenceParameterSetVui = std::mem::zeroed();
                vui.flags.set_video_signal_type_present_flag(1);
                vui.flags.set_video_full_range_flag(cfg.full_range as u32);
                vui.flags.set_colour_description_present_flag(1);
                vui.video_format = 5;
                vui.colour_primaries = 1;
                vui.transfer_characteristics = 1;
                vui.matrix_coeffs = 1;
                let mut sps: nv::StdVideoH265SequenceParameterSet = std::mem::zeroed();
                sps.flags.set_sps_temporal_id_nesting_flag(1);
                sps.flags.set_sps_sub_layer_ordering_info_present_flag(1);
                sps.flags.set_vui_parameters_present_flag(1);
                sps.flags.set_conformance_window_flag((crop_r > 0 || crop_b > 0) as u32);
                sps.chroma_format_idc = nv::StdVideoH265ChromaFormatIdc_STD_VIDEO_H265_CHROMA_FORMAT_IDC_420;
                sps.pic_width_in_luma_samples = cw;
                sps.pic_height_in_luma_samples = ch;
                sps.log2_max_pic_order_cnt_lsb_minus4 = 8;
                sps.log2_min_luma_coding_block_size_minus3 = 0;
                sps.log2_diff_max_min_luma_coding_block_size = caps.ctb_log2.saturating_sub(3) as u8;
                sps.log2_min_luma_transform_block_size_minus2 = caps.tb_min_log2.saturating_sub(2) as u8;
                sps.log2_diff_max_min_luma_transform_block_size = caps.tb_max_log2.saturating_sub(caps.tb_min_log2) as u8;
                sps.max_transform_hierarchy_depth_inter = 3;
                sps.max_transform_hierarchy_depth_intra = 3;
                sps.conf_win_right_offset = crop_r;
                sps.conf_win_bottom_offset = crop_b;
                sps.pProfileTierLevel = &ptl;
                sps.pDecPicBufMgr = &dpbm;
                sps.pSequenceParameterSetVui = &vui;
                let mut pps: nv::StdVideoH265PictureParameterSet = std::mem::zeroed();
                pps.flags.set_cu_qp_delta_enabled_flag(1);
                pps.flags.set_pps_loop_filter_across_slices_enabled_flag(1);
                let vpss = [vps];
                let spss = [sps];
                let ppss = [pps];
                let add = vk::VideoEncodeH265SessionParametersAddInfoKHR::default().std_vp_ss(&vpss).std_sp_ss(&spss).std_pp_ss(&ppss);
                let mut h = vk::VideoEncodeH265SessionParametersCreateInfoKHR::default()
                    .max_std_vps_count(1)
                    .max_std_sps_count(1)
                    .max_std_pps_count(1)
                    .parameters_add_info(&add);
                let mut q = vk::VideoEncodeQualityLevelInfoKHR::default().quality_level(quality_level(caps));
                let ci = vk::VideoSessionParametersCreateInfoKHR::default().video_session(session).push_next(&mut h).push_next(&mut q);
                ck((vq.fp().create_video_session_parameters_khr)(d.handle(), &ci, ptr::null(), &mut params), "session parameters")?;
            }
        }
        let mut gi = vk::VideoEncodeSessionParametersGetInfoKHR::default().video_session_parameters(params);
        gi.p_next = match cfg.codec {
            VideoCodec::H264 => &mut get_h264 as *mut _ as *const c_void,
            VideoCodec::H265 => &mut get_h265 as *mut _ as *const c_void,
        };
        let mut size = 0usize;
        ck((venc.fp().get_encoded_video_session_parameters_khr)(d.handle(), &gi, ptr::null_mut(), &mut size, ptr::null_mut()), "encoded parameters")?;
        let mut header = vec![0u8; size];
        ck((venc.fp().get_encoded_video_session_parameters_khr)(d.handle(), &gi, ptr::null_mut(), &mut size, header.as_mut_ptr() as *mut c_void), "encoded parameters")?;
        header.truncate(size);
        Ok((params, header))
    }

    /// Ask for an IDR at the next frame (e.g. a new recording starts).
    pub fn force_idr(&mut self) {
        self.gop_index = 0;
    }

    /// Convert and encode one frame. Blocks until the GPU is done (bounded).
    pub fn encode(&mut self, gpu: &Gpu, input: &InputImage) -> Result<EncodedFrame, String> {
        unsafe { self.encode_inner(gpu, input) }
    }

    unsafe fn encode_inner(&mut self, gpu: &Gpu, input: &InputImage) -> Result<EncodedFrame, String> {
        let d = &gpu.device;
        let vq = gpu.video_dev.as_ref().ok_or("no video queue")?;
        let venc = gpu.video_enc.as_ref().ok_or("no video queue")?;
        let encode_qf = gpu.encode_qf.ok_or("no video queue")?;
        let split = encode_qf != gpu.compute_qf;
        if self.broken {
            return Err("encoder needs a rebuild".into());
        }
        // The previous frame timed out: its fence is only reset once it really signalled
        // (VUID-vkResetFences-pFences-01123), and nothing it uses is touched before.
        if self.fence_pending {
            match d.get_fence_status(self.fence) {
                Ok(true) => {
                    d.reset_fences(&[self.fence]).map_err(|e| format!("encode fence: {}", gpu.note(e)))?;
                    self.fence_pending = false;
                    self.force_idr();
                }
                Ok(false) => return Err("previous frame still on the GPU".into()),
                Err(e) => return Err(format!("encode fence: {}", gpu.note(e))),
            }
        }
        let idr = self.gop_index == 0;
        let (cw, ch) = self.coded;

        // ---- compute: input -> NV12 encoder source ----
        d.reset_command_buffer(self.ccb, vk::CommandBufferResetFlags::empty()).map_err(|e| e.to_string())?;
        d.begin_command_buffer(self.ccb, &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT)).map_err(|e| e.to_string())?;
        let color = vk::ImageSubresourceRange::default().aspect_mask(vk::ImageAspectFlags::COLOR).level_count(1).layer_count(1);
        // The previous frame's encode read the source image (on the video queue, finished: its
        // fence was waited); its contents are discarded here.
        let pre = [vk::ImageMemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::NONE)
            .dst_stage_mask(vk::PipelineStageFlags2::COPY)
            .dst_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
            .old_layout(vk::ImageLayout::UNDEFINED)
            .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .image(self.src_img)
            .subresource_range(color)];
        d.cmd_pipeline_barrier2(self.ccb, &vk::DependencyInfo::default().image_memory_barriers(&pre));
        let _ = input.image;
        self.csc.record(gpu, self.ccb, input.view, vk::ImageLayout::GENERAL, input.content, self.cfg.full_range);
        self.csc.record_copy_to_nv12(gpu, self.ccb, self.src_img);
        let release = vk::ImageMemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::COPY)
            .src_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
            .dst_stage_mask(if split { vk::PipelineStageFlags2::NONE } else { vk::PipelineStageFlags2::VIDEO_ENCODE_KHR })
            .dst_access_mask(if split { vk::AccessFlags2::NONE } else { vk::AccessFlags2::VIDEO_ENCODE_READ_KHR })
            .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .new_layout(vk::ImageLayout::VIDEO_ENCODE_SRC_KHR)
            .src_queue_family_index(if split { gpu.compute_qf } else { vk::QUEUE_FAMILY_IGNORED })
            .dst_queue_family_index(if split { encode_qf } else { vk::QUEUE_FAMILY_IGNORED })
            .image(self.src_img)
            .subresource_range(color);
        d.cmd_pipeline_barrier2(self.ccb, &vk::DependencyInfo::default().image_memory_barriers(&[release]));
        d.end_command_buffer(self.ccb).map_err(|e| e.to_string())?;
        let ccbs = [vk::CommandBufferSubmitInfo::default().command_buffer(self.ccb)];
        let sig = [vk::SemaphoreSubmitInfo::default().semaphore(self.sem).stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)];
        d.queue_submit2(gpu.compute_q, &[vk::SubmitInfo2::default().command_buffer_infos(&ccbs).signal_semaphore_infos(&sig)], vk::Fence::null())
            .map_err(|e| format!("compute submit: {}", gpu.note(e)))?;
        self.submitted = true;

        // ---- video: encode ----
        d.reset_command_buffer(self.ecb, vk::CommandBufferResetFlags::empty()).map_err(|e| e.to_string())?;
        d.begin_command_buffer(self.ecb, &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT)).map_err(|e| e.to_string())?;
        let mut bars = Vec::new();
        if split {
            bars.push(
                vk::ImageMemoryBarrier2::default()
                    .src_stage_mask(vk::PipelineStageFlags2::NONE)
                    .dst_stage_mask(vk::PipelineStageFlags2::VIDEO_ENCODE_KHR)
                    .dst_access_mask(vk::AccessFlags2::VIDEO_ENCODE_READ_KHR)
                    .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                    .new_layout(vk::ImageLayout::VIDEO_ENCODE_SRC_KHR)
                    .src_queue_family_index(gpu.compute_qf)
                    .dst_queue_family_index(encode_qf)
                    .image(self.src_img)
                    .subresource_range(color),
            );
        }
        if self.dpb_ready {
            // The previous picture's reconstruction (written by the last encode) is this
            // picture's reference: video write -> video read/write.
            bars.push(
                vk::ImageMemoryBarrier2::default()
                    .src_stage_mask(vk::PipelineStageFlags2::VIDEO_ENCODE_KHR)
                    .src_access_mask(vk::AccessFlags2::VIDEO_ENCODE_WRITE_KHR)
                    .dst_stage_mask(vk::PipelineStageFlags2::VIDEO_ENCODE_KHR)
                    .dst_access_mask(vk::AccessFlags2::VIDEO_ENCODE_READ_KHR | vk::AccessFlags2::VIDEO_ENCODE_WRITE_KHR)
                    .old_layout(vk::ImageLayout::VIDEO_ENCODE_DPB_KHR)
                    .new_layout(vk::ImageLayout::VIDEO_ENCODE_DPB_KHR)
                    .image(self.dpb_img)
                    .subresource_range(vk::ImageSubresourceRange::default().aspect_mask(vk::ImageAspectFlags::COLOR).level_count(1).layer_count(2)),
            );
        } else {
            bars.push(
                vk::ImageMemoryBarrier2::default()
                    .src_stage_mask(vk::PipelineStageFlags2::NONE)
                    .dst_stage_mask(vk::PipelineStageFlags2::VIDEO_ENCODE_KHR)
                    .dst_access_mask(vk::AccessFlags2::VIDEO_ENCODE_READ_KHR | vk::AccessFlags2::VIDEO_ENCODE_WRITE_KHR)
                    .old_layout(vk::ImageLayout::UNDEFINED)
                    .new_layout(vk::ImageLayout::VIDEO_ENCODE_DPB_KHR)
                    .image(self.dpb_img)
                    .subresource_range(vk::ImageSubresourceRange::default().aspect_mask(vk::ImageAspectFlags::COLOR).level_count(1).layer_count(2)),
            );
            self.dpb_ready = true;
        }
        if !bars.is_empty() {
            d.cmd_pipeline_barrier2(self.ecb, &vk::DependencyInfo::default().image_memory_barriers(&bars));
        }
        d.cmd_reset_query_pool(self.ecb, self.query, 0, 1);

        let cur = self.cur_slot;
        let refs = 1 - cur;
        let extent = vk::Extent2D { width: cw, height: ch };
        let pic = |layer: u32| vk::VideoPictureResourceInfoKHR {
            coded_offset: vk::Offset2D::default(),
            coded_extent: extent,
            base_array_layer: layer,
            image_view_binding: self.dpb_view,
            ..Default::default()
        };
        let cur_pic = pic(cur);
        let ref_pic = pic(refs);
        let gi = self.gop_index;

        // Codec-specific std structures for this picture and its reference.
        let mut h264_cur_ref: nv::StdVideoEncodeH264ReferenceInfo = std::mem::zeroed();
        let mut h264_prev_ref: nv::StdVideoEncodeH264ReferenceInfo = std::mem::zeroed();
        let mut h265_cur_ref: nv::StdVideoEncodeH265ReferenceInfo = std::mem::zeroed();
        let mut h265_prev_ref: nv::StdVideoEncodeH265ReferenceInfo = std::mem::zeroed();
        let frame_num = gi;
        let poc_264 = (2 * gi) as i32;
        let poc_265 = gi as i32;
        h264_cur_ref.primary_pic_type = if idr { nv::StdVideoH264PictureType_STD_VIDEO_H264_PICTURE_TYPE_IDR } else { nv::StdVideoH264PictureType_STD_VIDEO_H264_PICTURE_TYPE_P };
        h264_cur_ref.FrameNum = frame_num;
        h264_cur_ref.PicOrderCnt = poc_264;
        h264_prev_ref.primary_pic_type = if self.prev_ref.idr { nv::StdVideoH264PictureType_STD_VIDEO_H264_PICTURE_TYPE_IDR } else { nv::StdVideoH264PictureType_STD_VIDEO_H264_PICTURE_TYPE_P };
        h264_prev_ref.FrameNum = self.prev_ref.frame_num;
        h264_prev_ref.PicOrderCnt = self.prev_ref.poc * 2;
        h265_cur_ref.pic_type = if idr { nv::StdVideoH265PictureType_STD_VIDEO_H265_PICTURE_TYPE_IDR } else { nv::StdVideoH265PictureType_STD_VIDEO_H265_PICTURE_TYPE_P };
        h265_cur_ref.PicOrderCntVal = poc_265;
        h265_prev_ref.pic_type = if self.prev_ref.idr { nv::StdVideoH265PictureType_STD_VIDEO_H265_PICTURE_TYPE_IDR } else { nv::StdVideoH265PictureType_STD_VIDEO_H265_PICTURE_TYPE_P };
        h265_prev_ref.PicOrderCntVal = self.prev_ref.poc;

        let h264_cur_slot = vk::VideoEncodeH264DpbSlotInfoKHR::default().std_reference_info(&h264_cur_ref);
        let h264_prev_slot = vk::VideoEncodeH264DpbSlotInfoKHR::default().std_reference_info(&h264_prev_ref);
        let h265_cur_slot = vk::VideoEncodeH265DpbSlotInfoKHR::default().std_reference_info(&h265_cur_ref);
        let h265_prev_slot = vk::VideoEncodeH265DpbSlotInfoKHR::default().std_reference_info(&h265_prev_ref);
        let (cur_dpb_info, prev_dpb_info): (*const c_void, *const c_void) = match self.cfg.codec {
            VideoCodec::H264 => (&h264_cur_slot as *const _ as *const c_void, &h264_prev_slot as *const _ as *const c_void),
            VideoCodec::H265 => (&h265_cur_slot as *const _ as *const c_void, &h265_prev_slot as *const _ as *const c_void),
        };
        let setup_begin = vk::VideoReferenceSlotInfoKHR { slot_index: -1, p_picture_resource: &cur_pic, ..Default::default() };
        let ref_slot = vk::VideoReferenceSlotInfoKHR { p_next: prev_dpb_info, slot_index: refs as i32, p_picture_resource: &ref_pic, ..Default::default() };
        let setup = vk::VideoReferenceSlotInfoKHR { p_next: cur_dpb_info, slot_index: cur as i32, p_picture_resource: &cur_pic, ..Default::default() };
        let begin_slots: Vec<vk::VideoReferenceSlotInfoKHR> = if idr { vec![setup_begin] } else { vec![ref_slot, setup_begin] };

        let mut gop264 = vk::VideoEncodeH264GopRemainingFrameInfoKHR::default()
            .use_gop_remaining_frames(true)
            .gop_remaining_i(if idr { 1 } else { 0 })
            .gop_remaining_p(self.cfg.gop - gi - 1);
        let mut gop265 = vk::VideoEncodeH265GopRemainingFrameInfoKHR::default()
            .use_gop_remaining_frames(true)
            .gop_remaining_i(if idr { 1 } else { 0 })
            .gop_remaining_p(self.cfg.gop - gi - 1);
        let mut begin = vk::VideoBeginCodingInfoKHR {
            video_session: self.session,
            video_session_parameters: self.params,
            reference_slot_count: begin_slots.len() as u32,
            p_reference_slots: begin_slots.as_ptr(),
            ..Default::default()
        };
        // After the first control, every begin must restate the current rate control (and,
        // where the driver asks for it, how much of the GOP is left).
        if self.started {
            if let Some(rc) = self.rc.as_ref() {
                let rc_ptr = &rc.info as *const _ as *const c_void;
                begin.p_next = rc_ptr;
                if self.gop_remaining {
                    begin.p_next = match self.cfg.codec {
                        VideoCodec::H264 => {
                            gop264.p_next = rc_ptr as _;
                            &gop264 as *const _ as *const c_void
                        }
                        VideoCodec::H265 => {
                            gop265.p_next = rc_ptr as _;
                            &gop265 as *const _ as *const c_void
                        }
                    };
                }
            }
        }
        (vq.fp().cmd_begin_video_coding_khr)(self.ecb, &begin);
        if !self.started {
            let mut ctl = vk::VideoCodingControlInfoKHR::default().flags(vk::VideoCodingControlFlagsKHR::RESET | vk::VideoCodingControlFlagsKHR::ENCODE_QUALITY_LEVEL);
            ctl.p_next = &*self.quality as *const _ as *const c_void;
            if let Some(rc) = self.rc.as_ref() {
                ctl.flags |= vk::VideoCodingControlFlagsKHR::ENCODE_RATE_CONTROL;
                self.quality.p_next = &rc.info as *const _ as *const c_void;
            }
            (vq.fp().cmd_control_video_coding_khr)(self.ecb, &ctl);
            self.started = true;
        }
        d.cmd_begin_query(self.ecb, self.query, 0, vk::QueryControlFlags::empty());

        // Picture info.
        let mut h264_lists: nv::StdVideoEncodeH264ReferenceListsInfo = std::mem::zeroed();
        h264_lists.RefPicList0 = [0xff; 32];
        h264_lists.RefPicList1 = [0xff; 32];
        if !idr {
            h264_lists.RefPicList0[0] = refs as u8;
        }
        let mut h264_pic: nv::StdVideoEncodeH264PictureInfo = std::mem::zeroed();
        h264_pic.flags.set_IdrPicFlag(idr as u32);
        h264_pic.flags.set_is_reference(1);
        h264_pic.idr_pic_id = (self.idr_id % 65_536) as u16;
        h264_pic.primary_pic_type = h264_cur_ref.primary_pic_type;
        h264_pic.frame_num = frame_num;
        h264_pic.PicOrderCnt = poc_264;
        // Every picture carries a list (empty for an IDR): drivers read it unconditionally.
        h264_pic.pRefLists = &h264_lists;
        let mut h264_slice: nv::StdVideoEncodeH264SliceHeader = std::mem::zeroed();
        h264_slice.slice_type = if idr { nv::StdVideoH264SliceType_STD_VIDEO_H264_SLICE_TYPE_I } else { nv::StdVideoH264SliceType_STD_VIDEO_H264_SLICE_TYPE_P };
        h264_slice.cabac_init_idc = nv::StdVideoH264CabacInitIdc_STD_VIDEO_H264_CABAC_INIT_IDC_0;
        h264_slice.disable_deblocking_filter_idc = nv::StdVideoH264DisableDeblockingFilterIdc_STD_VIDEO_H264_DISABLE_DEBLOCKING_FILTER_IDC_DISABLED;
        let h264_nalu = [vk::VideoEncodeH264NaluSliceInfoKHR::default().std_slice_header(&h264_slice)];
        let h264_info = vk::VideoEncodeH264PictureInfoKHR::default().nalu_slice_entries(&h264_nalu).std_picture_info(&h264_pic);

        let mut h265_lists: nv::StdVideoEncodeH265ReferenceListsInfo = std::mem::zeroed();
        h265_lists.RefPicList0 = [0xff; 15];
        h265_lists.RefPicList1 = [0xff; 15];
        if !idr {
            h265_lists.RefPicList0[0] = refs as u8;
        }
        let mut strps: nv::StdVideoH265ShortTermRefPicSet = std::mem::zeroed();
        if !idr {
            strps.num_negative_pics = 1;
            strps.used_by_curr_pic_s0_flag = 1;
            strps.delta_poc_s0_minus1[0] = (poc_265 - self.prev_ref.poc - 1).max(0) as u16;
        }
        let mut h265_pic: nv::StdVideoEncodeH265PictureInfo = std::mem::zeroed();
        h265_pic.flags.set_is_reference(1);
        h265_pic.flags.set_IrapPicFlag(idr as u32);
        h265_pic.flags.set_pic_output_flag(1);
        h265_pic.pic_type = h265_cur_ref.pic_type;
        h265_pic.PicOrderCntVal = poc_265;
        h265_pic.pRefLists = &h265_lists;
        h265_pic.pShortTermRefPicSet = &strps;
        let mut h265_slice: nv::StdVideoEncodeH265SliceSegmentHeader = std::mem::zeroed();
        h265_slice.flags.set_first_slice_segment_in_pic_flag(1);
        h265_slice.flags.set_slice_loop_filter_across_slices_enabled_flag(1);
        h265_slice.slice_type = if idr { nv::StdVideoH265SliceType_STD_VIDEO_H265_SLICE_TYPE_I } else { nv::StdVideoH265SliceType_STD_VIDEO_H265_SLICE_TYPE_P };
        h265_slice.MaxNumMergeCand = 5;
        let h265_nalu = [vk::VideoEncodeH265NaluSliceSegmentInfoKHR::default().std_slice_segment_header(&h265_slice)];
        let h265_info = vk::VideoEncodeH265PictureInfoKHR::default().nalu_slice_segment_entries(&h265_nalu).std_picture_info(&h265_pic);

        let refs_list = [ref_slot];
        let src_pic = vk::VideoPictureResourceInfoKHR {
            coded_offset: vk::Offset2D::default(),
            coded_extent: extent,
            base_array_layer: 0,
            image_view_binding: self.src_view,
            ..Default::default()
        };
        let enc = vk::VideoEncodeInfoKHR {
            p_next: match self.cfg.codec {
                VideoCodec::H264 => &h264_info as *const _ as *const c_void,
                VideoCodec::H265 => &h265_info as *const _ as *const c_void,
            },
            dst_buffer: self.bitstream.buf,
            dst_buffer_offset: 0,
            dst_buffer_range: self.bitstream_range,
            src_picture_resource: src_pic,
            p_setup_reference_slot: &setup,
            reference_slot_count: if idr { 0 } else { 1 },
            p_reference_slots: refs_list.as_ptr(),
            ..Default::default()
        };
        (venc.fp().cmd_encode_video_khr)(self.ecb, &enc);
        d.cmd_end_query(self.ecb, self.query, 0);
        (vq.fp().cmd_end_video_coding_khr)(self.ecb, &vk::VideoEndCodingInfoKHR::default());
        // The host reads the bitstream after the fence: make the video engine's writes visible.
        let hb = vk::BufferMemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::VIDEO_ENCODE_KHR)
            .src_access_mask(vk::AccessFlags2::VIDEO_ENCODE_WRITE_KHR)
            .dst_stage_mask(vk::PipelineStageFlags2::HOST)
            .dst_access_mask(vk::AccessFlags2::HOST_READ)
            .buffer(self.bitstream.buf)
            .size(vk::WHOLE_SIZE);
        d.cmd_pipeline_barrier2(self.ecb, &vk::DependencyInfo::default().buffer_memory_barriers(&[hb]));
        // Drivers validate the std parameters of the whole coding scope here.
        if let Err(e) = d.end_command_buffer(self.ecb) {
            // The compute half already signalled the hand-over semaphore: rebuild.
            self.broken = true;
            return Err(format!("encode commands: {e}"));
        }
        let ecbs = [vk::CommandBufferSubmitInfo::default().command_buffer(self.ecb)];
        // With split families the wait also completes the queue-family acquire of the source
        // image, which needs the whole wait scope (ALL_COMMANDS), not only the encode stage.
        let wait_stage = if split { vk::PipelineStageFlags2::ALL_COMMANDS } else { vk::PipelineStageFlags2::VIDEO_ENCODE_KHR };
        let wait = [vk::SemaphoreSubmitInfo::default().semaphore(self.sem).stage_mask(wait_stage)];
        let q = if split { gpu.encode_q } else { gpu.compute_q };
        if let Err(e) = d.queue_submit2(q, &[vk::SubmitInfo2::default().wait_semaphore_infos(&wait).command_buffer_infos(&ecbs)], self.fence) {
            self.broken = true;
            return Err(format!("encode submit: {}", gpu.note(e)));
        }
        match d.wait_for_fences(&[self.fence], true, 2_000_000_000) {
            Ok(()) => d.reset_fences(&[self.fence]).map_err(|e| format!("encode fence: {}", gpu.note(e)))?,
            Err(vk::Result::TIMEOUT) => {
                // Still running: the fence stays as it is until it signals (checked next frame).
                self.fence_pending = true;
                return Err("encode wait: timeout".into());
            }
            Err(e) => {
                self.broken = true;
                return Err(format!("encode wait: {}", gpu.note(e)));
            }
        }

        #[repr(C)]
        #[derive(Clone, Copy, Default)]
        struct Feedback {
            offset: u32,
            bytes: u32,
            status: i32,
        }
        let mut fb = [Feedback::default()];
        d.get_query_pool_results(self.query, 0, &mut fb, vk::QueryResultFlags::WAIT | vk::QueryResultFlags::WITH_STATUS_KHR)
            .map_err(|e| format!("feedback: {e}"))?;
        // Only a COMPLETE result is used. Anything else leaves the reconstruction undefined, so
        // the next picture is an IDR; a too-small bitstream buffer is also grown (bounded).
        if fb[0].status != QUERY_RESULT_STATUS_COMPLETE {
            self.force_idr();
            if fb[0].status == QUERY_RESULT_STATUS_INSUFFICIENT_BITSTREAM_BUFFER_RANGE && self.bitstream_range < MAX_BITSTREAM {
                let grow = (self.bitstream_range * 2).min(MAX_BITSTREAM);
                self.alloc_bitstream(gpu, grow)?;
                return Err(format!("encoded frame larger than its buffer: buffer grown to {} MB", grow >> 20));
            }
            return Err(format!("encode failed (status {})", fb[0].status));
        }
        let (off, len) = (fb[0].offset as usize, fb[0].bytes as usize);
        if off.checked_add(len).is_none_or(|end| end > self.bitstream.size as usize) || len == 0 {
            self.force_idr();
            return Err("encoder wrote no data".into());
        }
        let mut data = Vec::with_capacity(len + if idr { self.header.len() } else { 0 });
        if idr {
            data.extend_from_slice(&self.header);
        }
        data.extend_from_slice(std::slice::from_raw_parts(self.bitstream.ptr.add(off), len));

        // Advance the GOP / DPB state.
        self.prev_ref = RefState { frame_num, poc: poc_265, idr };
        if idr {
            self.idr_id += 1;
        }
        self.cur_slot = refs;
        self.gop_index = (gi + 1) % self.cfg.gop.max(1);
        self.frames += 1;
        Ok(EncodedFrame { data, key: idr })
    }

    /// Free everything (null handles are skipped). If anything was ever submitted, our queues
    /// are drained first, so nothing is freed under the GPU (device loss ends the wait too).
    pub fn destroy(mut self, gpu: &Gpu) {
        let d = &gpu.device;
        unsafe {
            if self.submitted {
                let _ = d.queue_wait_idle(gpu.compute_q).map_err(|e| gpu.note(e));
                if gpu.encode_qf.is_some() {
                    let _ = d.queue_wait_idle(gpu.encode_q).map_err(|e| gpu.note(e));
                }
            }
            if let Some(vq) = gpu.video_dev.as_ref() {
                if self.params != vk::VideoSessionParametersKHR::null() {
                    (vq.fp().destroy_video_session_parameters_khr)(d.handle(), self.params, ptr::null());
                }
                if self.session != vk::VideoSessionKHR::null() {
                    (vq.fp().destroy_video_session_khr)(d.handle(), self.session, ptr::null());
                }
            }
            for m in self.session_mem.drain(..) {
                d.free_memory(m, None);
            }
            if self.src_view != vk::ImageView::null() {
                d.destroy_image_view(self.src_view, None);
            }
            if self.src_img != vk::Image::null() {
                d.destroy_image(self.src_img, None);
            }
            if self.src_mem != vk::DeviceMemory::null() {
                d.free_memory(self.src_mem, None);
            }
            if self.dpb_view != vk::ImageView::null() {
                d.destroy_image_view(self.dpb_view, None);
            }
            if self.dpb_img != vk::Image::null() {
                d.destroy_image(self.dpb_img, None);
            }
            if self.dpb_mem != vk::DeviceMemory::null() {
                d.free_memory(self.dpb_mem, None);
            }
            if self.query != vk::QueryPool::null() {
                d.destroy_query_pool(self.query, None);
            }
            if self.sem != vk::Semaphore::null() {
                d.destroy_semaphore(self.sem, None);
            }
            if self.fence != vk::Fence::null() {
                d.destroy_fence(self.fence, None);
            }
            if self.cpool != vk::CommandPool::null() {
                d.destroy_command_pool(self.cpool, None);
            }
            if self.epool != vk::CommandPool::null() {
                d.destroy_command_pool(self.epool, None);
            }
        }
        gpu.destroy_buffer(&mut self.bitstream);
        self.csc.destroy(gpu);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coded_extent_rounds_to_granularity() {
        let g = vk::Extent2D { width: 16, height: 16 };
        assert_eq!(coded_extent(1920, 1080, g), (1920, 1088));
        assert_eq!(coded_extent(3840, 2160, g), (3840, 2160));
        assert_eq!(coded_extent(1366, 768, vk::Extent2D { width: 32, height: 32 }), (1376, 768));
        assert_eq!(coded_extent(500, 500, vk::Extent2D::default()), (512, 512));
    }

    #[test]
    fn encoder_input_must_be_nv12_with_the_full_usage() {
        let usage = vk::ImageUsageFlags::VIDEO_ENCODE_SRC_KHR | vk::ImageUsageFlags::TRANSFER_DST;
        let f = |format, u| vk::VideoFormatPropertiesKHR { format, image_usage_flags: u, ..Default::default() };
        let nv12 = vk::Format::G8_B8R8_2PLANE_420_UNORM;
        let p010 = vk::Format::G10X6_B10X6R10X6_2PLANE_420_UNORM_3PACK16;
        assert_eq!(pick_video_format(&[f(p010, usage), f(nv12, usage)], usage, true), Some(nv12));
        assert_eq!(pick_video_format(&[f(p010, usage)], usage, true), None, "never another layout for the NV12 copy");
        assert_eq!(pick_video_format(&[f(nv12, vk::ImageUsageFlags::VIDEO_ENCODE_SRC_KHR)], usage, true), None, "NV12 without transfer-dst usage");
        assert_eq!(pick_video_format(&[f(nv12, vk::ImageUsageFlags::empty())], usage, true), Some(nv12), "no per-format mask reported");
        assert_eq!(pick_video_format(&[f(p010, usage)], usage, false), Some(p010), "DPB may use any listed format");
    }

    #[test]
    fn auto_bitrate_scales_and_clamps() {
        assert_eq!(auto_bitrate(1920, 1080, 60, VideoCodec::H264), 9_953_280);
        assert!(auto_bitrate(3840, 2160, 60, VideoCodec::H265) < auto_bitrate(3840, 2160, 60, VideoCodec::H264));
        assert_eq!(auto_bitrate(64, 64, 30, VideoCodec::H264), 2_000_000);
        assert_eq!(auto_bitrate(7680, 4320, 240, VideoCodec::H264), 150_000_000);
    }
}
