//! Blur copies the color target out of the render pass, then runs a Dual Kawase pyramid.
//!
//! GLES does the same with `CopyTexSubImage2D` and a pyramid of `TextureFrameBuffer`s per call.
//! Jay's framebuffer images include `TRANSFER_SRC` so that copy is valid.

use std::rc::Rc;

use {ash::vk, gpu_alloc::UsageFlags};

use crate::{
    render::{BlurVisualStyle, DualKawasePlan},
    transform::{self, Mat3, OutputPresentationTransform},
};

use super::{
    allocator::GpuAllocation,
    command,
    device::VulkanDevice,
    pipeline::{BlurScratchKey, DrawState, UniformArena},
    resources::{self, create_view},
};

#[repr(C)]
struct BlurUniforms {
    transform_c0: [f32; 4],
    transform_c1: [f32; 4],
    transform_c2: [f32; 4],
    tex_c0: [f32; 4],
    tex_c1: [f32; 4],
    tex_c2: [f32; 4],
    item_size: [f32; 2],
    halfpixel: [f32; 2],
    offset: f32,
    _pad: [f32; 3],
}

const _: () = assert!(std::mem::size_of::<BlurUniforms>() == 128);
const _: () = assert!(std::mem::offset_of!(BlurUniforms, halfpixel) == 104);
const _: () = assert!(std::mem::offset_of!(BlurUniforms, offset) == 112);

struct BlurPass {
    set: vk::DescriptorSet,
    dst_level: usize,
    is_up: bool,
    width: u32,
    height: u32,
}

struct BlurRender {
    render_pass: vk::RenderPass,
    framebuffer: vk::Framebuffer,
}

struct BlurImage {
    device: Rc<VulkanDevice>,
    image: vk::Image,
    view: vk::ImageView,
    render: Option<BlurRender>,
    allocation: GpuAllocation,
}

impl BlurImage {
    fn new(
        device: &Rc<VulkanDevice>,
        width: u32,
        height: u32,
        format: vk::Format,
        usage: vk::ImageUsageFlags,
        render_pass: Option<vk::RenderPass>,
    ) -> Result<Self, String> {
        let info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(vk::Extent3D { width, height, depth: 1 })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED);
        let image = unsafe { device.device.create_image(&info, None) }
            .map_err(|error| format!("vulkan blur image creation failed: {error}"))?;
        let requirements = unsafe { device.device.get_image_memory_requirements(image) };
        let allocation = match device.allocate(requirements, UsageFlags::FAST_DEVICE_ACCESS) {
            Ok(allocation) => allocation,
            Err(error) => {
                unsafe { device.device.destroy_image(image, None) };
                return Err(error);
            }
        };
        if let Err(error) = unsafe {
            device
                .device
                .bind_image_memory(image, allocation.memory(), allocation.offset())
        } {
            unsafe { device.device.destroy_image(image, None) };
            return Err(format!("vulkan blur image bind failed: {error}"));
        }
        let view =
            match create_view(&device.device, image, format, resources::component_mapping(false)) {
                Ok(view) => view,
                Err(_) => {
                    unsafe { device.device.destroy_image(image, None) };
                    return Err("vulkan blur image view failed".to_string());
                }
            };
        let render = if let Some(render_pass) = render_pass {
            match resources::create_framebuffer(&device.device, render_pass, view, width, height) {
                Ok(framebuffer) => Some(BlurRender { render_pass, framebuffer }),
                Err(_) => {
                    unsafe {
                        device.device.destroy_image_view(view, None);
                        device.device.destroy_image(image, None);
                    }
                    return Err("vulkan blur framebuffer failed".to_string());
                }
            }
        } else {
            None
        };
        Ok(Self { device: device.clone(), image, view, render, allocation })
    }

    fn image(&self) -> vk::Image {
        self.image
    }

    fn view(&self) -> vk::ImageView {
        self.view
    }

    fn render_pass(&self) -> vk::RenderPass {
        self.render
            .as_ref()
            .map(|render| render.render_pass)
            .unwrap_or_else(vk::RenderPass::null)
    }

    fn framebuffer(&self) -> vk::Framebuffer {
        self.render
            .as_ref()
            .map(|render| render.framebuffer)
            .unwrap_or_else(vk::Framebuffer::null)
    }
}

impl Drop for BlurImage {
    fn drop(&mut self) {
        unsafe {
            if let Some(render) = self.render.take() {
                self.device
                    .device
                    .destroy_framebuffer(render.framebuffer, None);
            }
            self.device.device.destroy_image_view(self.view, None);
            self.device.device.destroy_image(self.image, None);
        }
    }
}

pub(super) struct BlurScratch {
    pub(super) key: BlurScratchKey,
    levels: Vec<BlurImage>,
}

pub(super) struct BlurJob {
    scratch: Option<BlurScratch>,
    passes: Vec<BlurPass>,
    copy: vk::Rect2D,
}

impl BlurJob {
    pub(super) fn take_scratch(&mut self) -> Option<BlurScratch> {
        self.scratch.take()
    }

    pub(super) fn new(
        device: &Rc<VulkanDevice>,
        draw: &mut DrawState,
        arena: &mut UniformArena,
        width: i32,
        height: i32,
        radius: f32,
        passes: u8,
        presentation: OutputPresentationTransform,
        copy: vk::Rect2D,
    ) -> Option<Self> {
        let Ok(width) = u32::try_from(width) else {
            return None;
        };
        let Ok(height) = u32::try_from(height) else {
            return None;
        };
        let style = BlurVisualStyle { radius: radius.round() as i32, passes };
        let plan = DualKawasePlan::new(width, height, style)?;
        let format = draw.active_format();
        let key = (format, width, height, plan.iterations);
        let scratch = match draw.take_blur_scratch(key) {
            Some(scratch) => scratch,
            None => {
                let render_pass = Some(draw.active_render_pass());
                let level_usage =
                    vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::SAMPLED;
                let mut levels = Vec::with_capacity(plan.levels.len());
                for (index, &(lw, lh)) in plan.levels.iter().enumerate() {
                    let usage = if index == 0 {
                        vk::ImageUsageFlags::TRANSFER_DST | level_usage
                    } else {
                        level_usage
                    };
                    match BlurImage::new(device, lw, lh, format, usage, render_pass) {
                        Ok(image) => levels.push(image),
                        Err(error) => {
                            log::error!("vulkan skipped blur: {error}");
                            return None;
                        }
                    }
                }
                BlurScratch { key, levels }
            }
        };
        // Always blur top-down in scratch space. On Normal presentation,
        // `target` is bottom-up so pass 0 flips the copied input once and
        // subsequent passes stay identity.
        let first_tex = match presentation {
            OutputPresentationTransform::FlipY => columns(Mat3::identity()),
            OutputPresentationTransform::Normal => columns(transform::normalized_texcoord_flip_y()),
        };
        let identity_tex = columns(Mat3::identity());
        let mut recorded = Vec::with_capacity(plan.passes.len());
        for (index, pass) in plan.passes.iter().enumerate() {
            let dst_w = pass.dst_width as f32;
            let dst_h = pass.dst_height as f32;
            let projection =
                transform::output_projection(dst_w, dst_h, OutputPresentationTransform::FlipY);
            let transform = columns(transform::project_box(0.0, 0.0, dst_w, dst_h, projection));
            let tex = if index == 0 { first_tex } else { identity_tex };
            let uniforms = BlurUniforms {
                transform_c0: transform[0],
                transform_c1: transform[1],
                transform_c2: transform[2],
                tex_c0: tex[0],
                tex_c1: tex[1],
                tex_c2: tex[2],
                item_size: [dst_w, dst_h],
                halfpixel: pass.halfpixel,
                offset: pass.offset,
                _pad: [0.0; 3],
            };
            let (buffer, offset, range) = match arena.alloc_uniform(draw, &uniforms) {
                Ok(alloc) => alloc,
                Err(error) => {
                    log::error!("vulkan skipped blur: {error:?}");
                    return None;
                }
            };
            let set = match draw.allocate_set() {
                Ok(set) => set,
                Err(error) => {
                    log::error!("vulkan skipped blur: {error}");
                    return None;
                }
            };
            let source = scratch.levels[pass.src_level].view();
            write_blur_set(&device.device, set, draw.sampler(), source, buffer, offset, range);
            recorded.push(BlurPass {
                set,
                dst_level: pass.dst_level,
                is_up: pass.is_up,
                width: pass.dst_width,
                height: pass.dst_height,
            });
        }
        Some(Self { scratch: Some(scratch), passes: recorded, copy })
    }

    pub(super) fn result_view(&self) -> vk::ImageView {
        self.scratch
            .as_ref()
            .expect("blur scratch still owned while recording")
            .levels[0]
            .view()
    }

    pub(super) fn record(
        &self,
        vulkan: &ash::Device,
        command: vk::CommandBuffer,
        draw: &DrawState,
        target: vk::Image,
        layout: &mut vk::ImageLayout,
    ) {
        let scratch = self
            .scratch
            .as_ref()
            .expect("blur scratch still owned while recording");
        let level0 = &scratch.levels[0];
        command::image_barrier(
            vulkan,
            command,
            target,
            *layout,
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
            vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
            vk::PipelineStageFlags::TRANSFER,
            vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
            vk::AccessFlags::TRANSFER_READ,
        );
        *layout = vk::ImageLayout::TRANSFER_SRC_OPTIMAL;
        command::image_barrier(
            vulkan,
            command,
            level0.image(),
            vk::ImageLayout::UNDEFINED,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            vk::PipelineStageFlags::TOP_OF_PIPE,
            vk::PipelineStageFlags::TRANSFER,
            vk::AccessFlags::empty(),
            vk::AccessFlags::TRANSFER_WRITE,
        );
        let region = vk::ImageCopy {
            src_subresource: color_layers(),
            src_offset: vk::Offset3D { x: self.copy.offset.x, y: self.copy.offset.y, z: 0 },
            dst_subresource: color_layers(),
            dst_offset: vk::Offset3D::default(),
            extent: vk::Extent3D {
                width: self.copy.extent.width,
                height: self.copy.extent.height,
                depth: 1,
            },
        };
        unsafe {
            vulkan.cmd_copy_image(
                command,
                target,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                level0.image(),
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                std::slice::from_ref(&region),
            );
        }
        command::image_barrier(
            vulkan,
            command,
            target,
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
            vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
            vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
            vk::AccessFlags::TRANSFER_READ,
            vk::AccessFlags::COLOR_ATTACHMENT_READ | vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
        );
        *layout = vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL;
        command::image_barrier(
            vulkan,
            command,
            level0.image(),
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::FRAGMENT_SHADER,
            vk::AccessFlags::TRANSFER_WRITE,
            vk::AccessFlags::SHADER_READ,
        );
        let mut level_layouts = vec![vk::ImageLayout::UNDEFINED; scratch.levels.len()];
        level_layouts[0] = vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL;
        unsafe {
            vulkan.cmd_bind_vertex_buffers(
                command,
                0,
                std::slice::from_ref(&draw.vertices()),
                &[0],
            );
        }
        let mut bound_pipeline: Option<vk::Pipeline> = None;
        for pass in &self.passes {
            let pipeline =
                if pass.is_up { draw.blur_up_pipeline() } else { draw.blur_down_pipeline() };
            if bound_pipeline != Some(pipeline) {
                unsafe {
                    vulkan.cmd_bind_pipeline(command, vk::PipelineBindPoint::GRAPHICS, pipeline);
                }
                bound_pipeline = Some(pipeline);
            }
            let dst = &scratch.levels[pass.dst_level];
            let current = &mut level_layouts[pass.dst_level];
            if *current != vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL {
                let (src_stage, src_access) = if *current == vk::ImageLayout::UNDEFINED {
                    (vk::PipelineStageFlags::TOP_OF_PIPE, vk::AccessFlags::empty())
                } else {
                    (vk::PipelineStageFlags::FRAGMENT_SHADER, vk::AccessFlags::SHADER_READ)
                };
                command::image_barrier(
                    vulkan,
                    command,
                    dst.image(),
                    *current,
                    vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                    src_stage,
                    vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                    src_access,
                    vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
                );
            }
            let viewport = vk::Viewport {
                x: 0.0,
                y: 0.0,
                width: pass.width as f32,
                height: pass.height as f32,
                min_depth: 0.0,
                max_depth: 1.0,
            };
            let scissor = vk::Rect2D {
                offset: vk::Offset2D::default(),
                extent: vk::Extent2D { width: pass.width, height: pass.height },
            };
            let begin = vk::RenderPassBeginInfo::default()
                .render_pass(dst.render_pass())
                .framebuffer(dst.framebuffer())
                .render_area(scissor);
            unsafe {
                vulkan.cmd_set_viewport(command, 0, std::slice::from_ref(&viewport));
                vulkan.cmd_set_scissor(command, 0, std::slice::from_ref(&scissor));
                vulkan.cmd_begin_render_pass(command, &begin, vk::SubpassContents::INLINE);
                vulkan.cmd_bind_descriptor_sets(
                    command,
                    vk::PipelineBindPoint::GRAPHICS,
                    draw.pipeline_layout(),
                    0,
                    std::slice::from_ref(&pass.set),
                    &[],
                );
                vulkan.cmd_draw(command, 4, 1, 0, 0);
                vulkan.cmd_end_render_pass(command);
            }
            command::image_barrier(
                vulkan,
                command,
                dst.image(),
                vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                vk::PipelineStageFlags::FRAGMENT_SHADER,
                vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
                vk::AccessFlags::SHADER_READ,
            );
            *current = vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL;
        }
    }
}

fn columns(transform: Mat3) -> [[f32; 4]; 3] {
    let packed = transform.to_gl_array();
    [
        [packed[0], packed[1], packed[2], 0.0],
        [packed[3], packed[4], packed[5], 0.0],
        [packed[6], packed[7], packed[8], 0.0],
    ]
}

fn write_blur_set(
    device: &ash::Device,
    set: vk::DescriptorSet,
    sampler: vk::Sampler,
    view: vk::ImageView,
    buffer: vk::Buffer,
    offset: u64,
    range: u64,
) {
    let image = vk::DescriptorImageInfo {
        sampler,
        image_view: view,
        image_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
    };
    let uniform = vk::DescriptorBufferInfo { buffer, offset, range };
    let writes = [
        vk::WriteDescriptorSet::default()
            .dst_set(set)
            .dst_binding(0)
            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .image_info(std::slice::from_ref(&image)),
        vk::WriteDescriptorSet::default()
            .dst_set(set)
            .dst_binding(1)
            .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
            .buffer_info(std::slice::from_ref(&uniform)),
    ];
    unsafe { device.update_descriptor_sets(&writes, &[]) };
}

fn color_layers() -> vk::ImageSubresourceLayers {
    vk::ImageSubresourceLayers {
        aspect_mask: vk::ImageAspectFlags::COLOR,
        mip_level: 0,
        base_array_layer: 0,
        layer_count: 1,
    }
}
