//! RGB -> NV12 compute pass (`shaders/rgb2yuv.comp`, BT.709) into two storage buffers that are
//! then copied into the encoder's input planes.

use ash::vk;

use super::{Buffer, Gpu};

pub const SPIRV: &[u8] = include_bytes!("../../shaders/rgb2yuv.spv");

#[repr(C)]
#[derive(Clone, Copy)]
struct Push {
    out_w: u32,
    out_h: u32,
    content_w: u32,
    content_h: u32,
    full_range: u32,
}

pub struct Csc {
    pub dsl: vk::DescriptorSetLayout,
    pub layout: vk::PipelineLayout,
    pub pipeline: vk::Pipeline,
    pub sampler: vk::Sampler,
    pub pool: vk::DescriptorPool,
    pub set: vk::DescriptorSet,
    pub y: Buffer,
    pub uv: Buffer,
    pub out_w: u32,
    pub out_h: u32,
}

/// Bytes of the luma and chroma planes for a coded size (pure).
pub fn plane_sizes(out_w: u32, out_h: u32) -> (u64, u64) {
    let y = out_w as u64 * out_h as u64;
    (y, y / 2)
}

impl Csc {
    /// Nothing created yet (every handle null; [`Self::destroy`] skips nulls).
    pub fn null() -> Csc {
        Csc {
            dsl: vk::DescriptorSetLayout::null(),
            layout: vk::PipelineLayout::null(),
            pipeline: vk::Pipeline::null(),
            sampler: vk::Sampler::null(),
            pool: vk::DescriptorPool::null(),
            set: vk::DescriptorSet::null(),
            y: Buffer::default(),
            uv: Buffer::default(),
            out_w: 0,
            out_h: 0,
        }
    }

    pub fn new(gpu: &Gpu, out_w: u32, out_h: u32) -> Result<Csc, String> {
        if !out_w.is_multiple_of(4) || !out_h.is_multiple_of(2) {
            return Err("coded size must be a multiple of 4x2".into());
        }
        let mut c = Csc { out_w, out_h, ..Csc::null() };
        match unsafe { c.fill(gpu) } {
            Ok(()) => Ok(c),
            Err(e) => {
                c.destroy(gpu);
                Err(e)
            }
        }
    }

    /// Create every object, each stored as soon as it exists (a failure is cleaned up by the
    /// caller through [`Self::destroy`]).
    unsafe fn fill(&mut self, gpu: &Gpu) -> Result<(), String> {
        let (out_w, out_h) = (self.out_w, self.out_h);
        let d = &gpu.device;
        {
            let words: Vec<u32> = SPIRV.as_chunks::<4>().0.iter().map(|c| u32::from_le_bytes(*c)).collect();
            let module = d
                .create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&words), None)
                .map_err(|e| format!("shader: {e}"))?;
            let binds = [
                vk::DescriptorSetLayoutBinding::default().binding(0).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).descriptor_count(1).stage_flags(vk::ShaderStageFlags::COMPUTE),
                vk::DescriptorSetLayoutBinding::default().binding(1).descriptor_type(vk::DescriptorType::SAMPLER).descriptor_count(1).stage_flags(vk::ShaderStageFlags::COMPUTE),
                vk::DescriptorSetLayoutBinding::default().binding(2).descriptor_type(vk::DescriptorType::STORAGE_BUFFER).descriptor_count(1).stage_flags(vk::ShaderStageFlags::COMPUTE),
                vk::DescriptorSetLayoutBinding::default().binding(3).descriptor_type(vk::DescriptorType::STORAGE_BUFFER).descriptor_count(1).stage_flags(vk::ShaderStageFlags::COMPUTE),
            ];
            let made = (|| -> Result<(), String> {
                self.dsl = d.create_descriptor_set_layout(&vk::DescriptorSetLayoutCreateInfo::default().bindings(&binds), None).map_err(|e| e.to_string())?;
                let pcr = [vk::PushConstantRange::default().stage_flags(vk::ShaderStageFlags::COMPUTE).size(std::mem::size_of::<Push>() as u32)];
                let dsls = [self.dsl];
                self.layout = d
                    .create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&dsls).push_constant_ranges(&pcr), None)
                    .map_err(|e| e.to_string())?;
                let stage = vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::COMPUTE).module(module).name(c"main");
                let pci = [vk::ComputePipelineCreateInfo::default().stage(stage).layout(self.layout)];
                self.pipeline = d.create_compute_pipelines(vk::PipelineCache::null(), &pci, None).map_err(|(_, e)| format!("pipeline: {e}"))?[0];
                Ok(())
            })();
            d.destroy_shader_module(module, None);
            made?;
            let dsls = [self.dsl];
            self.sampler = d
                .create_sampler(
                    &vk::SamplerCreateInfo::default()
                        .mag_filter(vk::Filter::LINEAR)
                        .min_filter(vk::Filter::LINEAR)
                        .mipmap_mode(vk::SamplerMipmapMode::NEAREST)
                        .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                        .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                        .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                        .max_lod(0.0),
                    None,
                )
                .map_err(|e| e.to_string())?;
            let sampler = self.sampler;
            let sizes = [
                vk::DescriptorPoolSize { ty: vk::DescriptorType::SAMPLED_IMAGE, descriptor_count: 1 },
                vk::DescriptorPoolSize { ty: vk::DescriptorType::SAMPLER, descriptor_count: 1 },
                vk::DescriptorPoolSize { ty: vk::DescriptorType::STORAGE_BUFFER, descriptor_count: 2 },
            ];
            self.pool = d.create_descriptor_pool(&vk::DescriptorPoolCreateInfo::default().max_sets(1).pool_sizes(&sizes), None).map_err(|e| e.to_string())?;
            self.set = d.allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default().descriptor_pool(self.pool).set_layouts(&dsls)).map_err(|e| e.to_string())?[0];
            let set = self.set;
            let (ys, uvs) = plane_sizes(out_w, out_h);
            let usage = vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_SRC;
            self.y = gpu.buffer(ys, usage, false, None)?;
            self.uv = gpu.buffer(uvs, usage, false, None)?;
            let yi = [vk::DescriptorBufferInfo::default().buffer(self.y.buf).range(vk::WHOLE_SIZE)];
            let ui = [vk::DescriptorBufferInfo::default().buffer(self.uv.buf).range(vk::WHOLE_SIZE)];
            let si = [vk::DescriptorImageInfo::default().sampler(sampler)];
            d.update_descriptor_sets(
                &[
                    vk::WriteDescriptorSet::default().dst_set(set).dst_binding(1).descriptor_type(vk::DescriptorType::SAMPLER).image_info(&si),
                    vk::WriteDescriptorSet::default().dst_set(set).dst_binding(2).descriptor_type(vk::DescriptorType::STORAGE_BUFFER).buffer_info(&yi),
                    vk::WriteDescriptorSet::default().dst_set(set).dst_binding(3).descriptor_type(vk::DescriptorType::STORAGE_BUFFER).buffer_info(&ui),
                ],
                &[],
            );
            Ok(())
        }
    }

    /// Record: convert `src_view` (layout GENERAL or SHADER_READ_ONLY) of `content` size into the
    /// plane buffers, ready for a transfer read.
    pub fn record(&self, gpu: &Gpu, cb: vk::CommandBuffer, src_view: vk::ImageView, src_layout: vk::ImageLayout, content: (u32, u32), full_range: bool) {
        let d = &gpu.device;
        unsafe {
            let ii = [vk::DescriptorImageInfo::default().image_view(src_view).image_layout(src_layout)];
            d.update_descriptor_sets(&[vk::WriteDescriptorSet::default().dst_set(self.set).dst_binding(0).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).image_info(&ii)], &[]);
            d.cmd_bind_pipeline(cb, vk::PipelineBindPoint::COMPUTE, self.pipeline);
            d.cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::COMPUTE, self.layout, 0, &[self.set], &[]);
            let p = Push { out_w: self.out_w, out_h: self.out_h, content_w: content.0.max(1), content_h: content.1.max(1), full_range: full_range as u32 };
            let bytes = std::slice::from_raw_parts(&p as *const Push as *const u8, std::mem::size_of::<Push>());
            d.cmd_push_constants(cb, self.layout, vk::ShaderStageFlags::COMPUTE, 0, bytes);
            d.cmd_dispatch(cb, (self.out_w / 4).div_ceil(8), (self.out_h / 2).div_ceil(8), 1);
            let bb = [
                vk::BufferMemoryBarrier2::default()
                    .src_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
                    .src_access_mask(vk::AccessFlags2::SHADER_STORAGE_WRITE)
                    .dst_stage_mask(vk::PipelineStageFlags2::COPY)
                    .dst_access_mask(vk::AccessFlags2::TRANSFER_READ)
                    .buffer(self.y.buf)
                    .size(vk::WHOLE_SIZE),
                vk::BufferMemoryBarrier2::default()
                    .src_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
                    .src_access_mask(vk::AccessFlags2::SHADER_STORAGE_WRITE)
                    .dst_stage_mask(vk::PipelineStageFlags2::COPY)
                    .dst_access_mask(vk::AccessFlags2::TRANSFER_READ)
                    .buffer(self.uv.buf)
                    .size(vk::WHOLE_SIZE),
            ];
            d.cmd_pipeline_barrier2(cb, &vk::DependencyInfo::default().buffer_memory_barriers(&bb));
        }
    }

    /// Record: copy the planes into a 2-plane 4:2:0 image in TRANSFER_DST_OPTIMAL.
    pub fn record_copy_to_nv12(&self, gpu: &Gpu, cb: vk::CommandBuffer, img: vk::Image) {
        let regions = [
            vk::BufferImageCopy::default()
                .buffer_row_length(self.out_w)
                .buffer_image_height(self.out_h)
                .image_subresource(vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::PLANE_0).layer_count(1))
                .image_extent(vk::Extent3D { width: self.out_w, height: self.out_h, depth: 1 }),
        ];
        let uv = [
            vk::BufferImageCopy::default()
                .buffer_row_length(self.out_w / 2)
                .buffer_image_height(self.out_h / 2)
                .image_subresource(vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::PLANE_1).layer_count(1))
                .image_extent(vk::Extent3D { width: self.out_w / 2, height: self.out_h / 2, depth: 1 }),
        ];
        unsafe {
            gpu.device.cmd_copy_buffer_to_image(cb, self.y.buf, img, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &regions);
            gpu.device.cmd_copy_buffer_to_image(cb, self.uv.buf, img, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &uv);
        }
    }

    /// Free everything made so far (null handles are skipped).
    pub fn destroy(&mut self, gpu: &Gpu) {
        let d = &gpu.device;
        unsafe {
            if self.pipeline != vk::Pipeline::null() {
                d.destroy_pipeline(self.pipeline, None);
            }
            if self.layout != vk::PipelineLayout::null() {
                d.destroy_pipeline_layout(self.layout, None);
            }
            if self.pool != vk::DescriptorPool::null() {
                d.destroy_descriptor_pool(self.pool, None);
            }
            if self.dsl != vk::DescriptorSetLayout::null() {
                d.destroy_descriptor_set_layout(self.dsl, None);
            }
            if self.sampler != vk::Sampler::null() {
                d.destroy_sampler(self.sampler, None);
            }
        }
        *self = Csc { y: std::mem::take(&mut self.y), uv: std::mem::take(&mut self.uv), ..Csc::null() };
        gpu.destroy_buffer(&mut self.y);
        gpu.destroy_buffer(&mut self.uv);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spirv_is_a_valid_compute_module_header() {
        assert_eq!(SPIRV.len() % 4, 0);
        assert_eq!(u32::from_le_bytes(SPIRV[..4].try_into().unwrap()), 0x0723_0203, "SPIR-V magic");
        assert_eq!(plane_sizes(3840, 2160), (8_294_400, 4_147_200));
    }

    /// Reference BT.709 limited-range conversion (the shader's maths, on the CPU).
    pub fn bt709_limited(r: f32, g: f32, b: f32) -> (u8, u8, u8) {
        let y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
        let cb = -0.114572 * r - 0.385428 * g + 0.5 * b;
        let cr = 0.5 * r - 0.454153 * g - 0.045847 * b;
        let q = |v: f32| (v + 0.5).floor().clamp(0.0, 255.0) as u8;
        (q(16.0 + 219.0 * y), q(128.0 + 224.0 * cb), q(128.0 + 224.0 * cr))
    }

    #[test]
    fn reference_colours() {
        assert_eq!(bt709_limited(0.0, 0.0, 0.0), (16, 128, 128));
        assert_eq!(bt709_limited(1.0, 1.0, 1.0), (235, 128, 128));
        let (y, cb, cr) = bt709_limited(1.0, 0.0, 0.0);
        assert_eq!((y, cb, cr), (63, 102, 240));
    }
}
