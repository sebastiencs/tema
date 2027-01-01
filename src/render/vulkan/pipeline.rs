//! Textured-quad, border, shadow, and blur pipelines.

use std::{collections::HashMap, ffi::CString, rc::Rc};

use {ash::vk, gpu_alloc::UsageFlags};

use crate::render::{color_pipeline::TexturePipelineKey, RendererError, Texture};

use super::{
    allocator::AllocatedBuffer, compiled_shaders, device::VulkanDevice, effects::BlurScratch,
    resources, texture,
};

pub(super) const UBO_SLAB_BYTES: u64 = 64 * 1024;
pub(super) const MAX_FREE_UBO_SLABS: usize = 16;
pub(super) const MAX_BLUR_POOL_ENTRIES: usize = 16;
pub(super) const MAX_BLEND_POOL_ENTRIES: usize = 16;

/// Fragment-stage push constants for the separable two-pass supersample downsample shader.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(super) struct DownsamplePush {
    pub src_size: [f32; 2],
    pub dst_size: [f32; 2],
    pub axis: [f32; 2],
    pub filter: u32,
    pub encode_tf: u32,
    pub dst_bt1886_lb_over_lw: f32,
    pub dst_power_exponent: f32,
}

const _: () = assert!(std::mem::size_of::<DownsamplePush>() == 40);

/// Maps [`crate::config::SupersampleFilter`] to the `filter_id` constant expected by `downsample.frag`.
pub(super) fn downsample_filter_id(filter: crate::config::SupersampleFilter) -> u32 {
    match filter {
        crate::config::SupersampleFilter::Catmull => 0,
        crate::config::SupersampleFilter::Lanczos2 => 1,
        crate::config::SupersampleFilter::Mitchell => 2,
    }
}

pub(super) type BlurScratchKey = (vk::Format, u32, u32, u8);

pub(super) struct FrameRecycle {
    pub(super) ubo_buffers: Vec<AllocatedBuffer>,
    pub(super) blur_scratches: Vec<BlurScratch>,
}

pub(super) fn align_ubo_offset(cursor: usize, alignment: u64) -> Option<usize> {
    let align = usize::try_from(alignment.max(1)).ok()?;
    let rem = cursor % align;
    if rem == 0 {
        Some(cursor)
    } else {
        cursor.checked_add(align - rem)
    }
}

pub(super) struct UniformArena {
    alignment: u64,
    slabs: Vec<(AllocatedBuffer, Vec<u8>)>,
}

impl UniformArena {
    pub(super) fn new(alignment: u64) -> Self {
        Self { alignment: alignment.max(1), slabs: Vec::new() }
    }

    pub(super) fn alloc_uniform<T>(
        &mut self,
        draw: &mut DrawState,
        value: &T,
    ) -> Result<(vk::Buffer, u64, u64), RendererError> {
        let bytes = unsafe {
            std::slice::from_raw_parts((value as *const T).cast::<u8>(), std::mem::size_of::<T>())
        };
        self.alloc_bytes(draw, bytes)
    }

    pub(super) fn alloc_bytes(
        &mut self,
        draw: &mut DrawState,
        bytes: &[u8],
    ) -> Result<(vk::Buffer, u64, u64), RendererError> {
        let size = bytes.len();
        let range = u64::try_from(size).map_err(|_| RendererError::RenderFailed)?;
        if let Some((buffer, cpu)) = self.slabs.last_mut() {
            if let Some(aligned) = align_ubo_offset(cpu.len(), self.alignment) {
                if let Some(end) = aligned.checked_add(size) {
                    if (end as u64) <= buffer.size() {
                        cpu.resize(aligned, 0);
                        cpu.extend_from_slice(bytes);
                        return Ok((buffer.buffer(), aligned as u64, range));
                    }
                }
            }
        }
        let buffer = draw.take_ubo_slab(range).map_err(|error| {
            log::error!("{error}");
            draw.device.map_error(RendererError::RenderFailed)
        })?;
        let vk_buffer = buffer.buffer();
        let capacity = usize::try_from(buffer.size()).unwrap_or(usize::MAX);
        let mut cpu = Vec::with_capacity(capacity.min(UBO_SLAB_BYTES as usize).max(size));
        cpu.extend_from_slice(bytes);
        self.slabs.push((buffer, cpu));
        Ok((vk_buffer, 0, range))
    }

    pub(super) fn flush(&self) -> Result<(), String> {
        for (buffer, bytes) in &self.slabs {
            if !bytes.is_empty() {
                buffer.write(bytes)?;
            }
        }
        Ok(())
    }

    pub(super) fn into_buffers(self) -> Vec<AllocatedBuffer> {
        self.slabs.into_iter().map(|(buffer, _)| buffer).collect()
    }
}

pub(super) struct DrawState {
    device: Rc<VulkanDevice>,
    pipeline: vk::Pipeline,
    pipeline_layout: vk::PipelineLayout,
    render_pass: vk::RenderPass,
    set_layout: vk::DescriptorSetLayout,
    pools: Vec<vk::DescriptorPool>,
    sampler: vk::Sampler,
    vertices: AllocatedBuffer,
    effects: EffectGpu,
    /// Pipelines other than the identity blend-on program. Created on first use.
    texture_pipelines: HashMap<TexturePipelineKey, vk::Pipeline>,
    /// FP16 linear intermediates keyed by `(width, height)`. Pooled so in-flight frames are never evicted.
    blend_images: HashMap<(i32, i32), Vec<Rc<resources::BlendImage>>>,
    nearest_sampler: vk::Sampler,
    downsample_set_layout: vk::DescriptorSetLayout,
    downsample_pipeline_layout: vk::PipelineLayout,
    downsample_pipelines: HashMap<vk::Format, vk::Pipeline>,
    /// Attachment format selected for the frame being recorded.
    active: vk::Format,
    /// Render passes other than `B8G8R8A8`. A 10-bit target needs its own pipelines.
    extra: HashMap<vk::Format, ExtraPass>,
    free_ubo_buffers: Vec<AllocatedBuffer>,
    blur_pool: HashMap<BlurScratchKey, Vec<BlurScratch>>,
    blur_pool_count: usize,
}

impl DrawState {
    pub(super) fn new(device: &Rc<VulkanDevice>) -> Result<Self, String> {
        let sampler = unsafe {
            device.device.create_sampler(
                &vk::SamplerCreateInfo::default()
                    .mag_filter(vk::Filter::LINEAR)
                    .min_filter(vk::Filter::LINEAR)
                    .mipmap_mode(vk::SamplerMipmapMode::NEAREST)
                    .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE),
                None,
            )
        }
        .map_err(|error| format!("vulkan sampler creation failed: {error}"))?;
        let set_layout = match set_layout(&device.device, sampler) {
            Ok(layout) => layout,
            Err(error) => {
                unsafe { device.device.destroy_sampler(sampler, None) };
                return Err(error);
            }
        };
        let pool = match descriptor_pool(device) {
            Ok(pool) => pool,
            Err(error) => {
                unsafe {
                    device
                        .device
                        .destroy_descriptor_set_layout(set_layout, None);
                    device.device.destroy_sampler(sampler, None);
                }
                return Err(error);
            }
        };
        let pipeline_layout = match pipeline_layout(&device.device, set_layout) {
            Ok(layout) => layout,
            Err(error) => {
                unsafe {
                    device.device.destroy_descriptor_pool(pool, None);
                    device
                        .device
                        .destroy_descriptor_set_layout(set_layout, None);
                    device.device.destroy_sampler(sampler, None);
                }
                return Err(error);
            }
        };
        let render_pass =
            match resources::color_render_pass(&device.device, vk::Format::B8G8R8A8_UNORM) {
                Ok(pass) => pass,
                Err(error) => {
                    unsafe {
                        device.device.destroy_pipeline_layout(pipeline_layout, None);
                        device.device.destroy_descriptor_pool(pool, None);
                        device
                            .device
                            .destroy_descriptor_set_layout(set_layout, None);
                        device.device.destroy_sampler(sampler, None);
                    }
                    return Err(error);
                }
            };
        let pipeline = match graphics_pipeline(
            &device.device,
            pipeline_layout,
            render_pass,
            compiled_shaders::TEXTURE_VERT,
            compiled_shaders::TEXTURE_FRAG,
            false,
            PipelineBlendMode::SrcOver,
            &[],
        ) {
            Ok(pipeline) => pipeline,
            Err(error) => {
                unsafe {
                    device.device.destroy_render_pass(render_pass, None);
                    device.device.destroy_pipeline_layout(pipeline_layout, None);
                    device.device.destroy_descriptor_pool(pool, None);
                    device
                        .device
                        .destroy_descriptor_set_layout(set_layout, None);
                    device.device.destroy_sampler(sampler, None);
                }
                return Err(error);
            }
        };
        let vertices = match quad_vertices(device) {
            Ok(vertices) => vertices,
            Err(error) => {
                unsafe {
                    device.device.destroy_pipeline(pipeline, None);
                    device.device.destroy_render_pass(render_pass, None);
                    device.device.destroy_pipeline_layout(pipeline_layout, None);
                    device.device.destroy_descriptor_pool(pool, None);
                    device
                        .device
                        .destroy_descriptor_set_layout(set_layout, None);
                    device.device.destroy_sampler(sampler, None);
                }
                return Err(error);
            }
        };
        let effects = match EffectGpu::new(device, render_pass, pipeline_layout) {
            Ok(effects) => effects,
            Err(error) => {
                unsafe {
                    device.device.destroy_pipeline(pipeline, None);
                    device.device.destroy_render_pass(render_pass, None);
                    device.device.destroy_pipeline_layout(pipeline_layout, None);
                    device.device.destroy_descriptor_pool(pool, None);
                    device
                        .device
                        .destroy_descriptor_set_layout(set_layout, None);
                    device.device.destroy_sampler(sampler, None);
                }
                return Err(error);
            }
        };
        let (nearest_sampler, downsample_set_layout, downsample_pipeline_layout) =
            match create_downsample_layouts(&device.device) {
                Ok(layouts) => layouts,
                Err(error) => {
                    drop(effects);
                    unsafe {
                        device.device.destroy_pipeline(pipeline, None);
                        device.device.destroy_render_pass(render_pass, None);
                        device.device.destroy_pipeline_layout(pipeline_layout, None);
                        device.device.destroy_descriptor_pool(pool, None);
                        device
                            .device
                            .destroy_descriptor_set_layout(set_layout, None);
                        device.device.destroy_sampler(sampler, None);
                    }
                    return Err(error);
                }
            };
        Ok(Self {
            device: device.clone(),
            pipeline,
            pipeline_layout,
            render_pass,
            set_layout,
            pools: vec![pool],
            sampler,
            vertices,
            effects,
            texture_pipelines: HashMap::new(),
            blend_images: HashMap::new(),
            nearest_sampler,
            downsample_set_layout,
            downsample_pipeline_layout,
            downsample_pipelines: HashMap::new(),
            active: vk::Format::B8G8R8A8_UNORM,
            extra: HashMap::new(),
            free_ubo_buffers: Vec::new(),
            blur_pool: HashMap::new(),
            blur_pool_count: 0,
        })
    }

    /// Select pipelines whose render pass matches the target. The 8-bit pass is the one
    /// built in [`Self::new`]. A 10-bit attachment builds its pass on first use.
    pub(super) fn use_attachment(&mut self, format: vk::Format) -> Result<(), String> {
        if format == vk::Format::B8G8R8A8_UNORM || format == vk::Format::UNDEFINED {
            self.active = vk::Format::B8G8R8A8_UNORM;
            return Ok(());
        }
        if !self.extra.contains_key(&format) {
            let pass = ExtraPass::new(&self.device, self.pipeline_layout, format)?;
            self.extra.insert(format, pass);
        }
        self.active = format;
        Ok(())
    }

    pub(super) fn active_format(&self) -> vk::Format {
        self.active
    }

    pub(super) fn active_render_pass(&self) -> vk::RenderPass {
        if self.active == vk::Format::B8G8R8A8_UNORM {
            self.render_pass
        } else {
            self.extra[&self.active].render_pass
        }
    }

    /// RGBA16F target for the linear blend pass. The active render pass must be that format.
    pub(super) fn ensure_blend_image(
        &mut self,
        width: i32,
        height: i32,
    ) -> Result<Rc<resources::BlendImage>, String> {
        if let Some(bucket) = self.blend_images.get(&(width, height)) {
            if let Some(existing) = bucket.iter().find(|image| Rc::strong_count(image) == 1) {
                return Ok(Rc::clone(existing));
            }
        }
        let total: usize = self.blend_images.values().map(Vec::len).sum();
        if total >= MAX_BLEND_POOL_ENTRIES {
            self.blend_images.retain(|_, bucket| {
                bucket.retain(|image| Rc::strong_count(image) > 1);
                !bucket.is_empty()
            });
        }
        let image = Rc::new(resources::BlendImage::new(
            &self.device,
            width,
            height,
            self.active_render_pass(),
        )?);
        self.blend_images
            .entry((width, height))
            .or_default()
            .push(Rc::clone(&image));
        Ok(image)
    }

    pub(super) fn nearest_sampler(&self) -> vk::Sampler {
        self.nearest_sampler
    }

    pub(super) fn downsample_set_layout(&self) -> vk::DescriptorSetLayout {
        self.downsample_set_layout
    }

    pub(super) fn downsample_pipeline_layout(&self) -> vk::PipelineLayout {
        self.downsample_pipeline_layout
    }

    /// Returns the downsample pipeline for the currently active attachment format, compiling it on first use.
    pub(super) fn downsample_pipeline(&mut self) -> Result<vk::Pipeline, String> {
        let format = self.active;
        if let Some(&pipeline) = self.downsample_pipelines.get(&format) {
            return Ok(pipeline);
        }
        let pipeline = downsample_graphics_pipeline(
            &self.device.device,
            self.downsample_pipeline_layout,
            self.active_render_pass(),
        )?;
        self.downsample_pipelines.insert(format, pipeline);
        Ok(pipeline)
    }

    pub(super) fn pipeline(&self) -> vk::Pipeline {
        if self.active == vk::Format::B8G8R8A8_UNORM {
            self.pipeline
        } else {
            self.extra[&self.active].identity
        }
    }

    /// Identity uses the pipeline built for the active attachment. Other keys, including
    /// color transforms, are created on first use from the same shader.
    pub(super) fn pipeline_for(&mut self, key: TexturePipelineKey) -> Result<vk::Pipeline, String> {
        if !key.is_admitted() {
            return Err("texture pipeline key is outside the finite color space".to_string());
        }
        if self.active == vk::Format::B8G8R8A8_UNORM {
            if key == TexturePipelineKey::identity() {
                return Ok(self.pipeline);
            }
            if let Some(pipeline) = self.texture_pipelines.get(&key).copied() {
                return Ok(pipeline);
            }
            let blend =
                if key.blend { PipelineBlendMode::SrcOver } else { PipelineBlendMode::None };
            let pipeline = graphics_pipeline(
                &self.device.device,
                self.pipeline_layout,
                self.render_pass,
                compiled_shaders::TEXTURE_VERT,
                compiled_shaders::TEXTURE_FRAG,
                false,
                blend,
                &key.specialization_constants(),
            )?;
            self.texture_pipelines.insert(key, pipeline);
            return Ok(pipeline);
        }
        if key == TexturePipelineKey::identity() {
            return Ok(self.extra[&self.active].identity);
        }
        if let Some(pipeline) = self.extra[&self.active].textures.get(&key).copied() {
            return Ok(pipeline);
        }
        let render_pass = self.extra[&self.active].render_pass;
        let blend = if key.blend { PipelineBlendMode::SrcOver } else { PipelineBlendMode::None };
        let pipeline = graphics_pipeline(
            &self.device.device,
            self.pipeline_layout,
            render_pass,
            compiled_shaders::TEXTURE_VERT,
            compiled_shaders::TEXTURE_FRAG,
            false,
            blend,
            &key.specialization_constants(),
        )?;
        self.extra
            .get_mut(&self.active)
            .unwrap()
            .textures
            .insert(key, pipeline);
        Ok(pipeline)
    }

    pub(super) fn pipeline_layout(&self) -> vk::PipelineLayout {
        self.pipeline_layout
    }

    pub(super) fn set_layout(&self) -> vk::DescriptorSetLayout {
        self.set_layout
    }

    pub(super) fn sampler(&self) -> vk::Sampler {
        self.sampler
    }

    pub(super) fn vertices(&self) -> vk::Buffer {
        self.vertices.buffer()
    }

    pub(super) fn allocate_set(&mut self) -> Result<vk::DescriptorSet, String> {
        self.allocate_set_for(self.set_layout)
    }

    pub(super) fn allocate_set_for(
        &mut self,
        layout: vk::DescriptorSetLayout,
    ) -> Result<vk::DescriptorSet, String> {
        if self.pools.is_empty() {
            let pool = self
                .device
                .checkout_descriptor_pool(|| descriptor_pool(&self.device))?;
            self.pools.push(pool);
        }
        let layouts = [layout];
        let try_alloc = |pool: vk::DescriptorPool| {
            let info = vk::DescriptorSetAllocateInfo::default()
                .descriptor_pool(pool)
                .set_layouts(&layouts);
            unsafe { self.device.device.allocate_descriptor_sets(&info) }
        };
        let allocated = match try_alloc(*self.pools.last().unwrap()) {
            Ok(sets) => sets,
            Err(vk::Result::ERROR_OUT_OF_POOL_MEMORY | vk::Result::ERROR_FRAGMENTED_POOL) => {
                let new_pool = self
                    .device
                    .checkout_descriptor_pool(|| descriptor_pool(&self.device))?;
                self.pools.push(new_pool);
                try_alloc(new_pool).map_err(|error| {
                    self.device.note_vk_error(error);
                    format!("vulkan descriptor allocation failed: {error}")
                })?
            }
            Err(error) => {
                self.device.note_vk_error(error);
                return Err(format!("vulkan descriptor allocation failed: {error}"));
            }
        };
        allocated
            .into_iter()
            .next()
            .ok_or_else(|| "vulkan allocated no descriptor set".to_string())
    }

    fn active_effects(&self) -> &EffectGpu {
        if self.active == vk::Format::B8G8R8A8_UNORM {
            &self.effects
        } else {
            &self.extra[&self.active].effects
        }
    }

    pub(super) fn border_pipeline(&self) -> vk::Pipeline {
        self.active_effects().border_pipeline
    }

    pub(super) fn border_layout(&self) -> vk::PipelineLayout {
        self.active_effects().border_layout
    }

    pub(super) fn border_set_layout(&self) -> vk::DescriptorSetLayout {
        self.active_effects().border_set_layout
    }

    pub(super) fn shadow_pipeline(&self) -> vk::Pipeline {
        self.active_effects().shadow_pipeline
    }

    pub(super) fn shadow_layout(&self) -> vk::PipelineLayout {
        self.active_effects().shadow_layout
    }

    pub(super) fn shadow_set_layout(&self) -> vk::DescriptorSetLayout {
        self.active_effects().shadow_set_layout
    }

    pub(super) fn cutout_pipeline(&self) -> vk::Pipeline {
        self.active_effects().cutout_pipeline
    }

    pub(super) fn cutout_layout(&self) -> vk::PipelineLayout {
        self.active_effects().cutout_layout
    }

    pub(super) fn cutout_set_layout(&self) -> vk::DescriptorSetLayout {
        self.active_effects().cutout_set_layout
    }

    pub(super) fn blur_down_pipeline(&self) -> vk::Pipeline {
        self.active_effects().blur_down_pipeline
    }

    pub(super) fn blur_up_pipeline(&self) -> vk::Pipeline {
        self.active_effects().blur_up_pipeline
    }

    pub(super) fn dim_texture(&self) -> Rc<dyn Texture> {
        self.active_effects().dim.clone()
    }

    pub(super) fn reset_descriptors(&mut self) -> Result<(), String> {
        if self.pools.is_empty() {
            let pool = self
                .device
                .checkout_descriptor_pool(|| descriptor_pool(&self.device))?;
            self.pools.push(pool);
            return Ok(());
        }
        for pool in self.pools.drain(1..) {
            self.device.recycle_descriptor_pool(pool);
        }
        unsafe {
            self.device
                .device
                .reset_descriptor_pool(self.pools[0], vk::DescriptorPoolResetFlags::empty())
        }
        .map_err(|error| {
            self.device.note_vk_error(error);
            format!("vulkan descriptor reset failed: {error}")
        })
    }

    /// Hand the pools an in-flight frame still references to that frame.
    ///
    /// The next frame allocates another pool. Resetting these would free
    /// descriptor sets the GPU is still reading.
    pub(super) fn park_pools(&mut self) -> Vec<vk::DescriptorPool> {
        std::mem::take(&mut self.pools)
    }

    pub(super) fn take_ubo_slab(&mut self, min_bytes: u64) -> Result<AllocatedBuffer, String> {
        if let Some(index) = self
            .free_ubo_buffers
            .iter()
            .rposition(|buf| buf.size() >= min_bytes)
        {
            return Ok(self.free_ubo_buffers.swap_remove(index));
        }
        AllocatedBuffer::create(
            &self.device,
            min_bytes.max(UBO_SLAB_BYTES),
            vk::BufferUsageFlags::UNIFORM_BUFFER,
            UsageFlags::UPLOAD | UsageFlags::TRANSIENT,
        )
    }

    pub(super) fn take_blur_scratch(&mut self, key: BlurScratchKey) -> Option<BlurScratch> {
        let bucket = self.blur_pool.get_mut(&key)?;
        let scratch = bucket.pop()?;
        if bucket.is_empty() {
            self.blur_pool.remove(&key);
        }
        self.blur_pool_count = self.blur_pool_count.saturating_sub(1);
        Some(scratch)
    }

    pub(super) fn recycle_frame(&mut self, recycle: FrameRecycle) {
        if self.device.is_lost() {
            return;
        }
        for buffer in recycle.ubo_buffers {
            if self.free_ubo_buffers.len() >= MAX_FREE_UBO_SLABS {
                break;
            }
            self.free_ubo_buffers.push(buffer);
        }
        for scratch in recycle.blur_scratches {
            while self.blur_pool_count >= MAX_BLUR_POOL_ENTRIES {
                let Some(evict_key) = self.blur_pool.keys().next().copied() else {
                    self.blur_pool_count = 0;
                    break;
                };
                if let Some(bucket) = self.blur_pool.get_mut(&evict_key) {
                    bucket.pop();
                    if bucket.is_empty() {
                        self.blur_pool.remove(&evict_key);
                    }
                    self.blur_pool_count = self.blur_pool_count.saturating_sub(1);
                }
            }
            self.blur_pool.entry(scratch.key).or_default().push(scratch);
            self.blur_pool_count += 1;
        }
    }

    pub(super) fn clear_pools(&mut self) {
        self.blur_pool.clear();
        self.blur_pool_count = 0;
        self.free_ubo_buffers.clear();
        self.blend_images.clear();
    }

    pub(super) fn trim_pools(&mut self) {
        self.blur_pool.clear();
        self.blur_pool_count = 0;
        self.free_ubo_buffers.clear();
        trim_idle_rc_buckets(&mut self.blend_images);
    }

    #[cfg(test)]
    pub(super) fn free_ubo_slabs_len(&self) -> usize {
        self.free_ubo_buffers.len()
    }

    #[cfg(test)]
    pub(super) fn blur_pool_len(&self) -> usize {
        self.blur_pool_count
    }
}

impl Drop for DrawState {
    fn drop(&mut self) {
        self.clear_pools();
        self.blend_images.clear();
        unsafe {
            for pipeline in self.downsample_pipelines.values().copied() {
                self.device.device.destroy_pipeline(pipeline, None);
            }
            self.downsample_pipelines.clear();
            self.device
                .device
                .destroy_pipeline_layout(self.downsample_pipeline_layout, None);
            self.device
                .device
                .destroy_descriptor_set_layout(self.downsample_set_layout, None);
            self.device
                .device
                .destroy_sampler(self.nearest_sampler, None);
            for pipeline in self.texture_pipelines.values().copied() {
                self.device.device.destroy_pipeline(pipeline, None);
            }
            self.texture_pipelines.clear();
            self.effects.destroy();
            self.device.device.destroy_pipeline(self.pipeline, None);
            self.device
                .device
                .destroy_render_pass(self.render_pass, None);
            self.device
                .device
                .destroy_pipeline_layout(self.pipeline_layout, None);
            for pool in self.pools.drain(..) {
                if pool != vk::DescriptorPool::null() {
                    self.device.device.destroy_descriptor_pool(pool, None);
                }
            }
            self.device
                .device
                .destroy_descriptor_set_layout(self.set_layout, None);
            self.device.device.destroy_sampler(self.sampler, None);
        }
        self.extra.clear();
    }
}

fn set_layout(
    device: &ash::Device,
    sampler: vk::Sampler,
) -> Result<vk::DescriptorSetLayout, String> {
    let sampler_binding = vk::DescriptorSetLayoutBinding::default()
        .binding(0)
        .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
        .descriptor_count(1)
        .stage_flags(vk::ShaderStageFlags::FRAGMENT)
        .immutable_samplers(std::slice::from_ref(&sampler));
    let uniform_binding = vk::DescriptorSetLayoutBinding::default()
        .binding(1)
        .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
        .descriptor_count(1)
        .stage_flags(vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT);
    let chroma_binding = vk::DescriptorSetLayoutBinding::default()
        .binding(2)
        .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
        .descriptor_count(1)
        .stage_flags(vk::ShaderStageFlags::FRAGMENT)
        .immutable_samplers(std::slice::from_ref(&sampler));
    let bindings = [sampler_binding, uniform_binding, chroma_binding];
    let info = vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings);
    unsafe { device.create_descriptor_set_layout(&info, None) }
        .map_err(|error| format!("vulkan descriptor layout failed: {error}"))
}

fn descriptor_pool(device: &VulkanDevice) -> Result<vk::DescriptorPool, String> {
    let sizes = [
        vk::DescriptorPoolSize {
            ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
            descriptor_count: 2048,
        },
        vk::DescriptorPoolSize {
            ty: vk::DescriptorType::UNIFORM_BUFFER,
            descriptor_count: 1024,
        },
    ];
    let info = vk::DescriptorPoolCreateInfo::default()
        .max_sets(1024)
        .pool_sizes(&sizes);
    unsafe { device.device.create_descriptor_pool(&info, None) }.map_err(|error| {
        device.note_vk_error(error);
        format!("vulkan descriptor pool failed: {error}")
    })
}

fn pipeline_layout(
    device: &ash::Device,
    set_layout: vk::DescriptorSetLayout,
) -> Result<vk::PipelineLayout, String> {
    let info =
        vk::PipelineLayoutCreateInfo::default().set_layouts(std::slice::from_ref(&set_layout));
    unsafe { device.create_pipeline_layout(&info, None) }
        .map_err(|error| format!("vulkan pipeline layout failed: {error}"))
}

enum VertexInput {
    None,
    PositionOnly,
    PositionTexcoord,
}

fn create_downsample_layouts(
    device: &ash::Device,
) -> Result<(vk::Sampler, vk::DescriptorSetLayout, vk::PipelineLayout), String> {
    let sampler = unsafe {
        device.create_sampler(
            &vk::SamplerCreateInfo::default()
                .mag_filter(vk::Filter::NEAREST)
                .min_filter(vk::Filter::NEAREST)
                .mipmap_mode(vk::SamplerMipmapMode::NEAREST)
                .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE),
            None,
        )
    }
    .map_err(|error| format!("vulkan nearest sampler creation failed: {error}"))?;
    let binding = vk::DescriptorSetLayoutBinding::default()
        .binding(0)
        .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
        .descriptor_count(1)
        .stage_flags(vk::ShaderStageFlags::FRAGMENT)
        .immutable_samplers(std::slice::from_ref(&sampler));
    let set_info =
        vk::DescriptorSetLayoutCreateInfo::default().bindings(std::slice::from_ref(&binding));
    let set_layout = match unsafe { device.create_descriptor_set_layout(&set_info, None) } {
        Ok(layout) => layout,
        Err(error) => {
            unsafe { device.destroy_sampler(sampler, None) };
            return Err(format!("vulkan downsample descriptor layout failed: {error}"));
        }
    };
    let push_range = vk::PushConstantRange::default()
        .stage_flags(vk::ShaderStageFlags::FRAGMENT)
        .offset(0)
        .size(std::mem::size_of::<DownsamplePush>() as u32);
    let layout_info = vk::PipelineLayoutCreateInfo::default()
        .set_layouts(std::slice::from_ref(&set_layout))
        .push_constant_ranges(std::slice::from_ref(&push_range));
    let pipeline_layout = match unsafe { device.create_pipeline_layout(&layout_info, None) } {
        Ok(layout) => layout,
        Err(error) => {
            unsafe {
                device.destroy_descriptor_set_layout(set_layout, None);
                device.destroy_sampler(sampler, None);
            }
            return Err(format!("vulkan downsample pipeline layout failed: {error}"));
        }
    };
    Ok((sampler, set_layout, pipeline_layout))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PipelineBlendMode {
    None,
    SrcOver,
    DstOut,
}

fn blend_attachment_state(mode: PipelineBlendMode) -> vk::PipelineColorBlendAttachmentState {
    match mode {
        PipelineBlendMode::None => vk::PipelineColorBlendAttachmentState::default()
            .blend_enable(false)
            .color_write_mask(vk::ColorComponentFlags::RGBA),
        PipelineBlendMode::SrcOver => vk::PipelineColorBlendAttachmentState::default()
            .blend_enable(true)
            .src_color_blend_factor(vk::BlendFactor::ONE)
            .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
            .color_blend_op(vk::BlendOp::ADD)
            .src_alpha_blend_factor(vk::BlendFactor::ONE)
            .dst_alpha_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
            .alpha_blend_op(vk::BlendOp::ADD)
            .color_write_mask(vk::ColorComponentFlags::RGBA),
        PipelineBlendMode::DstOut => vk::PipelineColorBlendAttachmentState::default()
            .blend_enable(true)
            .src_color_blend_factor(vk::BlendFactor::ZERO)
            .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
            .color_blend_op(vk::BlendOp::ADD)
            .src_alpha_blend_factor(vk::BlendFactor::ZERO)
            .dst_alpha_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
            .alpha_blend_op(vk::BlendOp::ADD)
            .color_write_mask(vk::ColorComponentFlags::RGBA),
    }
}

fn downsample_graphics_pipeline(
    device: &ash::Device,
    layout: vk::PipelineLayout,
    render_pass: vk::RenderPass,
) -> Result<vk::Pipeline, String> {
    build_graphics_pipeline(
        device,
        layout,
        render_pass,
        compiled_shaders::DOWNSAMPLE_VERT,
        compiled_shaders::DOWNSAMPLE_FRAG,
        VertexInput::None,
        vk::PrimitiveTopology::TRIANGLE_LIST,
        PipelineBlendMode::None,
        &[],
    )
}

fn graphics_pipeline(
    device: &ash::Device,
    layout: vk::PipelineLayout,
    render_pass: vk::RenderPass,
    vertex_spirv: &[u8],
    fragment_spirv: &[u8],
    position_only: bool,
    blend: PipelineBlendMode,
    specialization: &[(u32, u32)],
) -> Result<vk::Pipeline, String> {
    build_graphics_pipeline(
        device,
        layout,
        render_pass,
        vertex_spirv,
        fragment_spirv,
        if position_only { VertexInput::PositionOnly } else { VertexInput::PositionTexcoord },
        vk::PrimitiveTopology::TRIANGLE_STRIP,
        blend,
        specialization,
    )
}

fn build_graphics_pipeline(
    device: &ash::Device,
    layout: vk::PipelineLayout,
    render_pass: vk::RenderPass,
    vertex_spirv: &[u8],
    fragment_spirv: &[u8],
    vertex_input_mode: VertexInput,
    topology: vk::PrimitiveTopology,
    blend: PipelineBlendMode,
    specialization: &[(u32, u32)],
) -> Result<vk::Pipeline, String> {
    let vertex = shader_module(device, vertex_spirv)?;
    let fragment = match shader_module(device, fragment_spirv) {
        Ok(module) => module,
        Err(error) => {
            unsafe { device.destroy_shader_module(vertex, None) };
            return Err(error);
        }
    };
    let entry = CString::new("main").expect("shader entry point");
    let spec_bytes: Vec<u8> = specialization
        .iter()
        .flat_map(|(_, value)| value.to_le_bytes())
        .collect();
    let spec_entries: Vec<vk::SpecializationMapEntry> = specialization
        .iter()
        .enumerate()
        .map(|(index, (constant_id, _))| vk::SpecializationMapEntry {
            constant_id: *constant_id,
            offset: (index * 4) as u32,
            size: 4,
        })
        .collect();
    let spec = vk::SpecializationInfo::default()
        .map_entries(&spec_entries)
        .data(&spec_bytes);
    let mut fragment_stage = vk::PipelineShaderStageCreateInfo::default()
        .stage(vk::ShaderStageFlags::FRAGMENT)
        .module(fragment)
        .name(&entry);
    if !specialization.is_empty() {
        fragment_stage = fragment_stage.specialization_info(&spec);
    }
    let stages = [
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::VERTEX)
            .module(vertex)
            .name(&entry),
        fragment_stage,
    ];
    let binding = vk::VertexInputBindingDescription {
        binding: 0,
        stride: 16,
        input_rate: vk::VertexInputRate::VERTEX,
    };
    let position = vk::VertexInputAttributeDescription {
        location: 0,
        binding: 0,
        format: vk::Format::R32G32_SFLOAT,
        offset: 0,
    };
    let texcoord = vk::VertexInputAttributeDescription {
        location: 1,
        binding: 0,
        format: vk::Format::R32G32_SFLOAT,
        offset: 8,
    };
    let attributes = [position, texcoord];
    let position_attributes = [position];
    let vertex_input = match vertex_input_mode {
        VertexInput::None => vk::PipelineVertexInputStateCreateInfo::default(),
        VertexInput::PositionOnly => vk::PipelineVertexInputStateCreateInfo::default()
            .vertex_binding_descriptions(std::slice::from_ref(&binding))
            .vertex_attribute_descriptions(&position_attributes),
        VertexInput::PositionTexcoord => vk::PipelineVertexInputStateCreateInfo::default()
            .vertex_binding_descriptions(std::slice::from_ref(&binding))
            .vertex_attribute_descriptions(&attributes),
    };
    let assembly = vk::PipelineInputAssemblyStateCreateInfo::default().topology(topology);
    let viewport = vk::PipelineViewportStateCreateInfo::default()
        .viewport_count(1)
        .scissor_count(1);
    let raster = vk::PipelineRasterizationStateCreateInfo::default()
        .polygon_mode(vk::PolygonMode::FILL)
        .cull_mode(vk::CullModeFlags::NONE)
        .front_face(vk::FrontFace::COUNTER_CLOCKWISE)
        .line_width(1.0);
    let multisample = vk::PipelineMultisampleStateCreateInfo::default()
        .rasterization_samples(vk::SampleCountFlags::TYPE_1);
    let blend_attachment = blend_attachment_state(blend);
    let blend = vk::PipelineColorBlendStateCreateInfo::default()
        .attachments(std::slice::from_ref(&blend_attachment));
    let dynamic_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
    let dynamic = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dynamic_states);
    let info = vk::GraphicsPipelineCreateInfo::default()
        .stages(&stages)
        .vertex_input_state(&vertex_input)
        .input_assembly_state(&assembly)
        .viewport_state(&viewport)
        .rasterization_state(&raster)
        .multisample_state(&multisample)
        .color_blend_state(&blend)
        .dynamic_state(&dynamic)
        .layout(layout)
        .render_pass(render_pass)
        .subpass(0);
    let pipelines = unsafe {
        device.create_graphics_pipelines(
            vk::PipelineCache::null(),
            std::slice::from_ref(&info),
            None,
        )
    };
    unsafe {
        device.destroy_shader_module(vertex, None);
        device.destroy_shader_module(fragment, None);
    }
    match pipelines {
        Ok(pipelines) => pipelines
            .into_iter()
            .next()
            .ok_or_else(|| "vulkan created no graphics pipeline".to_string()),
        Err((_, error)) => Err(format!("vulkan graphics pipeline failed: {error}")),
    }
}

fn shader_module(device: &ash::Device, bytes: &[u8]) -> Result<vk::ShaderModule, String> {
    let mut words = Vec::with_capacity(bytes.len() / 4);
    for chunk in bytes.chunks_exact(4) {
        let mut word = [0; 4];
        word.copy_from_slice(chunk);
        words.push(u32::from_le_bytes(word));
    }
    if words.is_empty() {
        return Err("vulkan shader spir-v is empty".to_string());
    }
    let info = vk::ShaderModuleCreateInfo::default().code(&words);
    unsafe { device.create_shader_module(&info, None) }
        .map_err(|error| format!("vulkan shader module failed: {error}"))
}

fn quad_vertices(device: &Rc<VulkanDevice>) -> Result<AllocatedBuffer, String> {
    let vertices: [f32; 16] =
        [0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 1.0, 0.0, 0.0, 1.0, 0.0, 1.0, 1.0, 1.0, 1.0, 1.0];
    let bytes = unsafe {
        std::slice::from_raw_parts(vertices.as_ptr().cast::<u8>(), std::mem::size_of_val(&vertices))
    };
    let buffer = AllocatedBuffer::create(
        device,
        bytes.len() as u64,
        vk::BufferUsageFlags::VERTEX_BUFFER,
        UsageFlags::UPLOAD,
    )?;
    buffer.write(bytes)?;
    Ok(buffer)
}

struct ExtraPass {
    device: Rc<VulkanDevice>,
    render_pass: vk::RenderPass,
    identity: vk::Pipeline,
    textures: HashMap<TexturePipelineKey, vk::Pipeline>,
    effects: EffectGpu,
}

impl ExtraPass {
    fn new(
        device: &Rc<VulkanDevice>,
        pipeline_layout: vk::PipelineLayout,
        format: vk::Format,
    ) -> Result<Self, String> {
        let render_pass = resources::color_render_pass(&device.device, format)?;
        let identity = match graphics_pipeline(
            &device.device,
            pipeline_layout,
            render_pass,
            compiled_shaders::TEXTURE_VERT,
            compiled_shaders::TEXTURE_FRAG,
            false,
            PipelineBlendMode::SrcOver,
            &[],
        ) {
            Ok(pipeline) => pipeline,
            Err(error) => {
                unsafe { device.device.destroy_render_pass(render_pass, None) };
                return Err(error);
            }
        };
        let effects = match EffectGpu::new(device, render_pass, pipeline_layout) {
            Ok(effects) => effects,
            Err(error) => {
                unsafe {
                    device.device.destroy_pipeline(identity, None);
                    device.device.destroy_render_pass(render_pass, None);
                }
                return Err(error);
            }
        };
        Ok(Self {
            device: device.clone(),
            render_pass,
            identity,
            textures: HashMap::new(),
            effects,
        })
    }
}

impl Drop for ExtraPass {
    fn drop(&mut self) {
        unsafe {
            for pipeline in self.textures.values().copied() {
                self.device.device.destroy_pipeline(pipeline, None);
            }
            self.textures.clear();
            self.effects.destroy();
            if self.identity != vk::Pipeline::null() {
                self.device.device.destroy_pipeline(self.identity, None);
            }
            if self.render_pass != vk::RenderPass::null() {
                self.device
                    .device
                    .destroy_render_pass(self.render_pass, None);
            }
        }
    }
}

struct EffectGpu {
    device: Rc<VulkanDevice>,
    border_pipeline: vk::Pipeline,
    border_layout: vk::PipelineLayout,
    border_set_layout: vk::DescriptorSetLayout,
    shadow_pipeline: vk::Pipeline,
    shadow_layout: vk::PipelineLayout,
    shadow_set_layout: vk::DescriptorSetLayout,
    cutout_pipeline: vk::Pipeline,
    cutout_layout: vk::PipelineLayout,
    cutout_set_layout: vk::DescriptorSetLayout,
    blur_down_pipeline: vk::Pipeline,
    blur_up_pipeline: vk::Pipeline,
    dim: Rc<dyn Texture>,
}

impl EffectGpu {
    fn new(
        device: &Rc<VulkanDevice>,
        render_pass: vk::RenderPass,
        texture_layout: vk::PipelineLayout,
    ) -> Result<Self, String> {
        let (border_pipeline, border_layout, border_set_layout) = uniform_pipeline(
            &device.device,
            render_pass,
            compiled_shaders::BORDER_VERT,
            compiled_shaders::BORDER_FRAG,
            PipelineBlendMode::SrcOver,
        )?;
        let (shadow_pipeline, shadow_layout, shadow_set_layout) = match uniform_pipeline(
            &device.device,
            render_pass,
            compiled_shaders::SHADOW_VERT,
            compiled_shaders::SHADOW_FRAG,
            PipelineBlendMode::SrcOver,
        ) {
            Ok(pipeline) => pipeline,
            Err(error) => {
                destroy_uniform(&device.device, border_pipeline, border_layout, border_set_layout);
                return Err(error);
            }
        };
        let (cutout_pipeline, cutout_layout, cutout_set_layout) = match uniform_pipeline(
            &device.device,
            render_pass,
            compiled_shaders::CUTOUT_VERT,
            compiled_shaders::CUTOUT_FRAG,
            PipelineBlendMode::DstOut,
        ) {
            Ok(pipeline) => pipeline,
            Err(error) => {
                destroy_uniform(&device.device, shadow_pipeline, shadow_layout, shadow_set_layout);
                destroy_uniform(&device.device, border_pipeline, border_layout, border_set_layout);
                return Err(error);
            }
        };
        let blur_down_pipeline = match graphics_pipeline(
            &device.device,
            texture_layout,
            render_pass,
            compiled_shaders::BLUR_VERT,
            compiled_shaders::BLUR_DOWN_FRAG,
            false,
            PipelineBlendMode::None,
            &[],
        ) {
            Ok(pipeline) => pipeline,
            Err(error) => {
                destroy_uniform(&device.device, cutout_pipeline, cutout_layout, cutout_set_layout);
                destroy_uniform(&device.device, shadow_pipeline, shadow_layout, shadow_set_layout);
                destroy_uniform(&device.device, border_pipeline, border_layout, border_set_layout);
                return Err(error);
            }
        };
        let blur_up_pipeline = match graphics_pipeline(
            &device.device,
            texture_layout,
            render_pass,
            compiled_shaders::BLUR_VERT,
            compiled_shaders::BLUR_UP_FRAG,
            false,
            PipelineBlendMode::None,
            &[],
        ) {
            Ok(pipeline) => pipeline,
            Err(error) => {
                unsafe { device.device.destroy_pipeline(blur_down_pipeline, None) };
                destroy_uniform(&device.device, cutout_pipeline, cutout_layout, cutout_set_layout);
                destroy_uniform(&device.device, shadow_pipeline, shadow_layout, shadow_set_layout);
                destroy_uniform(&device.device, border_pipeline, border_layout, border_set_layout);
                return Err(error);
            }
        };
        let dim = match texture::VulkanTexture::upload_rgba(device, &[0, 0, 0, 255], 1, 1) {
            Ok(texture) => Rc::new(texture) as Rc<dyn Texture>,
            Err(_) => {
                unsafe {
                    device.device.destroy_pipeline(blur_up_pipeline, None);
                    device.device.destroy_pipeline(blur_down_pipeline, None);
                }
                destroy_uniform(&device.device, cutout_pipeline, cutout_layout, cutout_set_layout);
                destroy_uniform(&device.device, shadow_pipeline, shadow_layout, shadow_set_layout);
                destroy_uniform(&device.device, border_pipeline, border_layout, border_set_layout);
                return Err("vulkan dim texture failed".to_string());
            }
        };
        Ok(Self {
            device: device.clone(),
            border_pipeline,
            border_layout,
            border_set_layout,
            shadow_pipeline,
            shadow_layout,
            shadow_set_layout,
            cutout_pipeline,
            cutout_layout,
            cutout_set_layout,
            blur_down_pipeline,
            blur_up_pipeline,
            dim,
        })
    }

    fn destroy(&mut self) {
        unsafe {
            let device = &self.device.device;
            if self.blur_up_pipeline != vk::Pipeline::null() {
                device.destroy_pipeline(self.blur_up_pipeline, None);
                self.blur_up_pipeline = vk::Pipeline::null();
            }
            if self.blur_down_pipeline != vk::Pipeline::null() {
                device.destroy_pipeline(self.blur_down_pipeline, None);
                self.blur_down_pipeline = vk::Pipeline::null();
            }
            if self.cutout_pipeline != vk::Pipeline::null() {
                destroy_uniform(
                    device,
                    self.cutout_pipeline,
                    self.cutout_layout,
                    self.cutout_set_layout,
                );
                self.cutout_pipeline = vk::Pipeline::null();
                self.cutout_layout = vk::PipelineLayout::null();
                self.cutout_set_layout = vk::DescriptorSetLayout::null();
            }
            if self.shadow_pipeline != vk::Pipeline::null() {
                destroy_uniform(
                    device,
                    self.shadow_pipeline,
                    self.shadow_layout,
                    self.shadow_set_layout,
                );
                self.shadow_pipeline = vk::Pipeline::null();
                self.shadow_layout = vk::PipelineLayout::null();
                self.shadow_set_layout = vk::DescriptorSetLayout::null();
            }
            if self.border_pipeline != vk::Pipeline::null() {
                destroy_uniform(
                    device,
                    self.border_pipeline,
                    self.border_layout,
                    self.border_set_layout,
                );
                self.border_pipeline = vk::Pipeline::null();
                self.border_layout = vk::PipelineLayout::null();
                self.border_set_layout = vk::DescriptorSetLayout::null();
            }
        }
    }
}

impl Drop for EffectGpu {
    fn drop(&mut self) {
        self.destroy();
    }
}

fn uniform_pipeline(
    device: &ash::Device,
    render_pass: vk::RenderPass,
    vertex_spirv: &[u8],
    fragment_spirv: &[u8],
    blend: PipelineBlendMode,
) -> Result<(vk::Pipeline, vk::PipelineLayout, vk::DescriptorSetLayout), String> {
    let set_layout = uniform_set_layout(device)?;
    let layout = match pipeline_layout(device, set_layout) {
        Ok(layout) => layout,
        Err(error) => {
            unsafe { device.destroy_descriptor_set_layout(set_layout, None) };
            return Err(error);
        }
    };
    match graphics_pipeline(
        device,
        layout,
        render_pass,
        vertex_spirv,
        fragment_spirv,
        true,
        blend,
        &[],
    ) {
        Ok(pipeline) => Ok((pipeline, layout, set_layout)),
        Err(error) => {
            unsafe {
                device.destroy_pipeline_layout(layout, None);
                device.destroy_descriptor_set_layout(set_layout, None);
            }
            Err(error)
        }
    }
}

fn uniform_set_layout(device: &ash::Device) -> Result<vk::DescriptorSetLayout, String> {
    let binding = vk::DescriptorSetLayoutBinding::default()
        .binding(0)
        .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
        .descriptor_count(1)
        .stage_flags(vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT);
    let info =
        vk::DescriptorSetLayoutCreateInfo::default().bindings(std::slice::from_ref(&binding));
    unsafe { device.create_descriptor_set_layout(&info, None) }
        .map_err(|error| format!("vulkan uniform layout failed: {error}"))
}

fn destroy_uniform(
    device: &ash::Device,
    pipeline: vk::Pipeline,
    layout: vk::PipelineLayout,
    set_layout: vk::DescriptorSetLayout,
) {
    unsafe {
        device.destroy_pipeline(pipeline, None);
        device.destroy_pipeline_layout(layout, None);
        device.destroy_descriptor_set_layout(set_layout, None);
    }
}

fn trim_idle_rc_buckets<K, V>(map: &mut HashMap<K, Vec<Rc<V>>>) {
    map.retain(|_, bucket| {
        bucket.retain(|item| Rc::strong_count(item) > 1);
        !bucket.is_empty()
    });
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, rc::Rc};

    use {
        super::{
            align_ubo_offset, blend_attachment_state, downsample_filter_id, trim_idle_rc_buckets,
            DownsamplePush, PipelineBlendMode,
        },
        ash::vk,
    };

    #[test]
    fn align_ubo_offset_rounds_up_to_device_alignment_and_rejects_overflow() {
        assert_eq!(align_ubo_offset(0, 1), Some(0));
        assert_eq!(align_ubo_offset(13, 1), Some(13));
        assert_eq!(align_ubo_offset(0, 16), Some(0));
        assert_eq!(align_ubo_offset(1, 16), Some(16));
        assert_eq!(align_ubo_offset(16, 16), Some(16));
        assert_eq!(align_ubo_offset(17, 64), Some(64));
        assert_eq!(align_ubo_offset(64, 64), Some(64));
        assert_eq!(align_ubo_offset(1, 256), Some(256));
        assert_eq!(align_ubo_offset(256, 256), Some(256));
        assert_eq!(align_ubo_offset(257, 256), Some(512));
        assert_eq!(align_ubo_offset(usize::MAX - 10, 64), None);
        assert_eq!(align_ubo_offset(usize::MAX, 256), None);
    }

    #[test]
    fn downsample_push_layout_and_filter_ids() {
        use crate::config::SupersampleFilter;

        assert_eq!(std::mem::size_of::<DownsamplePush>(), 40);
        assert!(std::mem::size_of::<DownsamplePush>() <= 128);
        assert_eq!(std::mem::align_of::<DownsamplePush>(), 4);
        assert_eq!(downsample_filter_id(SupersampleFilter::Catmull), 0);
        assert_eq!(downsample_filter_id(SupersampleFilter::Lanczos2), 1);
        assert_eq!(downsample_filter_id(SupersampleFilter::Mitchell), 2);
    }

    #[test]
    fn trim_idle_rc_buckets_drops_idle_and_keeps_in_flight() {
        let idle_a = Rc::new(1);
        let in_flight = Rc::new(2);
        let in_flight_clone = Rc::clone(&in_flight);
        let idle_b = Rc::new(3);

        let mut map: HashMap<i32, Vec<Rc<i32>>> = HashMap::new();
        map.insert(10, vec![idle_a]);
        map.insert(20, vec![in_flight, idle_b]);
        map.insert(30, Vec::new());

        trim_idle_rc_buckets(&mut map);

        assert!(!map.contains_key(&10));
        assert!(!map.contains_key(&30));
        let retained = map.get(&20).expect("bucket with in-flight entry kept");
        assert_eq!(retained.len(), 1);
        assert!(Rc::ptr_eq(&retained[0], &in_flight_clone));
    }

    #[test]
    fn dst_out_blend_attachment_uses_zero_and_one_minus_src_alpha() {
        let none = blend_attachment_state(PipelineBlendMode::None);
        assert_eq!(none.blend_enable, vk::FALSE);
        assert_eq!(none.color_write_mask, vk::ColorComponentFlags::RGBA);

        let src_over = blend_attachment_state(PipelineBlendMode::SrcOver);
        assert_eq!(src_over.blend_enable, vk::TRUE);
        assert_eq!(src_over.src_color_blend_factor, vk::BlendFactor::ONE);
        assert_eq!(src_over.dst_color_blend_factor, vk::BlendFactor::ONE_MINUS_SRC_ALPHA);
        assert_eq!(src_over.color_blend_op, vk::BlendOp::ADD);
        assert_eq!(src_over.src_alpha_blend_factor, vk::BlendFactor::ONE);
        assert_eq!(src_over.dst_alpha_blend_factor, vk::BlendFactor::ONE_MINUS_SRC_ALPHA);
        assert_eq!(src_over.alpha_blend_op, vk::BlendOp::ADD);
        assert_eq!(src_over.color_write_mask, vk::ColorComponentFlags::RGBA);

        let dst_out = blend_attachment_state(PipelineBlendMode::DstOut);
        assert_eq!(dst_out.blend_enable, vk::TRUE);
        assert_eq!(dst_out.src_color_blend_factor, vk::BlendFactor::ZERO);
        assert_eq!(dst_out.dst_color_blend_factor, vk::BlendFactor::ONE_MINUS_SRC_ALPHA);
        assert_eq!(dst_out.color_blend_op, vk::BlendOp::ADD);
        assert_eq!(dst_out.src_alpha_blend_factor, vk::BlendFactor::ZERO);
        assert_eq!(dst_out.dst_alpha_blend_factor, vk::BlendFactor::ONE_MINUS_SRC_ALPHA);
        assert_eq!(dst_out.alpha_blend_op, vk::BlendOp::ADD);
        assert_eq!(dst_out.color_write_mask, vk::ColorComponentFlags::RGBA);
    }
}
