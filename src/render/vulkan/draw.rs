//! One textured frame.
//!
//! `BlockingFinishFallback` waits before it returns. `ExplicitInFence` exports a
//! sync file and leaves the command buffer, descriptors, and blur images alive
//! until that fence signals.

use ash::vk;

use std::{
    any::Any,
    cell::Cell,
    collections::HashMap,
    os::fd::{AsFd, AsRawFd},
    rc::Rc,
};

use crate::{
    color::ColorTransform,
    region::{DamageRegion, RectI},
    render::{
        color_pipeline::{color_uniforms, TexturePipelineKey},
        shadow_geometry, BlurVisualStyle, BorderGradient, EffectElement, FrameElement,
        OutputFrameRecipe, RenderCompletion, RenderFrame, RenderSyncMode, RendererError,
        RoundedRing, ShadowVisualStyle, Texture, TextureElement, TextureMask, TextureSource,
    },
    state::RootSurfaceClip,
    transform::{self, Mat3, OutputPresentationTransform},
};

use super::{
    command,
    device::{PendingFrame, RenderedSubmit, VulkanDevice},
    effects::{BlurJob, BlurScratch},
    pipeline::{DrawState, FrameRecycle, UniformArena},
    resources::PaintedTarget,
    sync::OwnedSemaphores,
    texture,
};

#[repr(C)]
struct DrawUniforms {
    transform_c0: [f32; 4],
    transform_c1: [f32; 4],
    transform_c2: [f32; 4],
    tex_c0: [f32; 4],
    tex_c1: [f32; 4],
    tex_c2: [f32; 4],
    item_size: [f32; 2],
    alpha: f32,
    clip_mode: i32,
    outer_rect: [f32; 4],
    inner_rect: [f32; 4],
    outer_radius: f32,
    outer_power: f32,
    inner_radius: f32,
    inner_power: f32,
    // Tail of the Draw block. std140: three matrix rows, then the source and
    // destination BT.1886 ratios and power exponents.
    color_matrix_0: [f32; 4],
    color_matrix_1: [f32; 4],
    color_matrix_2: [f32; 4],
    src_bt1886_lb_over_lw: f32,
    dst_bt1886_lb_over_lw: f32,
    src_power_exponent: f32,
    dst_power_exponent: f32,
    yuv_size: [f32; 2],
    yuv_site: [f32; 2],
    yuv_row0: [f32; 4],
    yuv_row1: [f32; 4],
    yuv_row2: [f32; 4],
    tonemap_max: f32,
    tonemap_dst_max: f32,
    tonemap_dst_min: f32,
    tonemap_dst_ref: f32,
    tonemap_to_lms_0: [f32; 4],
    tonemap_to_lms_1: [f32; 4],
    tonemap_to_lms_2: [f32; 4],
    tonemap_from_lms_0: [f32; 4],
    tonemap_from_lms_1: [f32; 4],
    tonemap_from_lms_2: [f32; 4],
    tonemap_dst_peak: f32,
    _pad_tonemap: [f32; 3],
}

const _: () = assert!(std::mem::size_of::<DrawUniforms>() == 416);
const _: () = assert!(std::mem::offset_of!(DrawUniforms, item_size) == 96);
const _: () = assert!(std::mem::offset_of!(DrawUniforms, outer_rect) == 112);
const _: () = assert!(std::mem::offset_of!(DrawUniforms, color_matrix_0) == 160);
const _: () = assert!(std::mem::offset_of!(DrawUniforms, src_bt1886_lb_over_lw) == 208);
const _: () = assert!(std::mem::offset_of!(DrawUniforms, dst_power_exponent) == 220);
const _: () = assert!(std::mem::offset_of!(DrawUniforms, yuv_size) == 224);
const _: () = assert!(std::mem::offset_of!(DrawUniforms, tonemap_max) == 288);
const _: () = assert!(std::mem::offset_of!(DrawUniforms, tonemap_to_lms_0) == 304);
const _: () = assert!(std::mem::offset_of!(DrawUniforms, tonemap_dst_peak) == 400);

struct QuadDraw {
    pipeline: vk::Pipeline,
    layout: vk::PipelineLayout,
    set: vk::DescriptorSet,
    scissors: Vec<vk::Rect2D>,
}

enum FrameOp {
    Quad(QuadDraw),
    /// One framebuffer blur, then one or more textured composites of that result.
    Blur {
        job: BlurJob,
        results: Vec<QuadDraw>,
    },
}

#[repr(C)]
struct BorderUniforms {
    transform_c0: [f32; 4],
    transform_c1: [f32; 4],
    transform_c2: [f32; 4],
    item_size: [f32; 2],
    outer_radius: f32,
    outer_power: f32,
    inner_radius: f32,
    inner_power: f32,
    angle: f32,
    alpha: f32,
    outer_rect: [f32; 4],
    inner_rect: [f32; 4],
    gradient_start: [f32; 4],
    gradient_end: [f32; 4],
}

const _: () = assert!(std::mem::size_of::<BorderUniforms>() == 144);
const _: () = assert!(std::mem::offset_of!(BorderUniforms, outer_rect) == 80);
const _: () = assert!(std::mem::offset_of!(BorderUniforms, gradient_start) == 112);

#[repr(C)]
struct ShadowUniforms {
    transform_c0: [f32; 4],
    transform_c1: [f32; 4],
    transform_c2: [f32; 4],
    item_size: [f32; 2],
    corner_radius: f32,
    rounding_power: f32,
    shadow_range: f32,
    shadow_power: f32,
    _pad: [f32; 2],
    shadow_color: [f32; 4],
    inner_rect: [f32; 4],
}

const _: () = assert!(std::mem::size_of::<ShadowUniforms>() == 112);
const _: () = assert!(std::mem::offset_of!(ShadowUniforms, shadow_color) == 80);
const _: () = assert!(std::mem::offset_of!(ShadowUniforms, inner_rect) == 96);

#[repr(C)]
#[derive(Clone, Copy)]
struct CutoutUniforms {
    transform_c0: [f32; 4],
    transform_c1: [f32; 4],
    transform_c2: [f32; 4],
    item_size: [f32; 2],
    outer_radius: f32,
    outer_power: f32,
    outer_rect: [f32; 4],
    grow_under_border: f32,
    _pad: [f32; 3],
}

const _: () = assert!(std::mem::size_of::<CutoutUniforms>() == 96);
const _: () = assert!(std::mem::offset_of!(CutoutUniforms, outer_rect) == 64);

struct BlendPass {
    blend_image: Rc<super::resources::BlendImage>,
    render_pass: vk::RenderPass,
    ops: Vec<FrameOp>,
    clears: Vec<vk::Rect2D>,
    output_tf: crate::color::TransferFunction,
}

struct BlendImageTarget {
    image: Rc<super::resources::BlendImage>,
    render_pass: vk::RenderPass,
    clear_color: [f32; 4],
}

impl PaintedTarget for BlendImageTarget {
    fn image(&self) -> vk::Image {
        self.image.image()
    }

    fn framebuffer(&self) -> vk::Framebuffer {
        self.image.framebuffer()
    }

    fn render_pass(&self) -> vk::RenderPass {
        self.render_pass
    }

    fn width(&self) -> i32 {
        self.image.width
    }

    fn height(&self) -> i32 {
        self.image.height
    }

    fn layout(&self) -> &Cell<vk::ImageLayout> {
        &self.image.layout
    }

    fn clear_color(&self) -> [f32; 4] {
        self.clear_color
    }

    fn can_readback(&self) -> bool {
        false
    }

    fn external(&self) -> bool {
        false
    }

    fn attachment_format(&self) -> vk::Format {
        vk::Format::R16G16B16A16_SFLOAT
    }

    fn readback_opaque(&self) -> bool {
        false
    }

    fn keep_alive(&self) -> Rc<dyn Any> {
        Rc::clone(&self.image) as Rc<dyn Any>
    }
}

struct DownsampleStep {
    pipeline: vk::Pipeline,
    set: vk::DescriptorSet,
    push: super::pipeline::DownsamplePush,
    width: i32,
    height: i32,
    scissors: Vec<vk::Rect2D>,
}

struct SupersamplePass {
    full_image: Rc<super::resources::BlendImage>,
    horiz_image: Rc<super::resources::BlendImage>,
    full_render_pass: vk::RenderPass,
    scene_ops: Vec<FrameOp>,
    scene_clears: Vec<vk::Rect2D>,
    linear_clear: [f32; 4],
    horiz: DownsampleStep,
    vert: DownsampleStep,
}

fn prepare_linear_pass(
    device: &Rc<VulkanDevice>,
    draw: &mut DrawState,
    arena: &mut UniformArena,
    target: &dyn PaintedTarget,
    frame: &RenderFrame<'_>,
    ops: &mut Vec<FrameOp>,
    kept_textures: &mut Vec<Rc<dyn Texture>>,
    foreign_images: &mut Vec<vk::Image>,
    foreign_textures: &mut Vec<Rc<dyn Texture>>,
) -> Result<Option<BlendPass>, RendererError> {
    let Some(output_tf) = frame.linear_blend else {
        return Ok(None);
    };
    if output_tf == crate::color::TransferFunction::ExtLinear {
        return Ok(None);
    }
    let Some(bounds) = RectI::new(0, 0, target.width(), target.height()) else {
        return Ok(None);
    };
    let regions = crate::render::blend::create_regions(&frame.recipe.elements, bounds, true);
    let blend_damage = crate::render::blend::intersect_damage(&regions.blend, frame.damage);
    if blend_damage.is_empty() {
        return Ok(None);
    }
    let output_format = target.attachment_format();
    if let Err(error) = draw.use_attachment(vk::Format::R16G16B16A16_SFLOAT) {
        if device.is_lost() {
            return Err(RendererError::DeviceLost);
        }
        log::warn!("FP16 blend buffer is unavailable ({error}); blending in the output encoding");
        let _ = draw.use_attachment(output_format);
        return Ok(None);
    }
    let blend_image = match draw.ensure_blend_image(target.width(), target.height()) {
        Ok(image) => image,
        Err(error) => {
            if device.is_lost() {
                return Err(RendererError::DeviceLost);
            }
            log::warn!(
                "FP16 blend buffer is unavailable ({error}); blending in the output encoding"
            );
            let _ = draw.use_attachment(output_format);
            return Ok(None);
        }
    };
    let render_pass = draw.active_render_pass();
    let elements = crate::render::blend::retarget_elements(&frame.recipe.elements, output_tf);
    let recipe = OutputFrameRecipe { elements };
    let blend_frame = RenderFrame {
        recipe: &recipe,
        damage: &blend_damage,
        preserve_contents: true,
        presentation_transform: frame.presentation_transform,
        sync_mode: frame.sync_mode,
        clear_color: Some([0.0, 0.0, 0.0, 0.0]),
        blur_reference: frame.blur_reference,
        linear_blend: Some(output_tf),
        supersample: None,
        supersample_damage: None,
    };
    let mut blend_ops = Vec::new();
    append_elements(
        device,
        draw,
        arena,
        target,
        &blend_frame,
        &mut blend_ops,
        kept_textures,
        foreign_images,
        foreign_textures,
        true,
    )?;
    draw.use_attachment(output_format).map_err(|error| {
        log::error!("{error}");
        device.map_error(RendererError::RenderFailed)
    })?;
    let direct = crate::render::blend::intersect_damage(&regions.direct, frame.damage);
    if !direct.is_empty() {
        let direct_frame = RenderFrame {
            recipe: frame.recipe,
            damage: &direct,
            preserve_contents: frame.preserve_contents,
            presentation_transform: frame.presentation_transform,
            sync_mode: frame.sync_mode,
            clear_color: frame.clear_color,
            blur_reference: frame.blur_reference,
            linear_blend: None,
            supersample: None,
            supersample_damage: None,
        };
        append_elements(
            device,
            draw,
            arena,
            target,
            &direct_frame,
            ops,
            kept_textures,
            foreign_images,
            foreign_textures,
            false,
        )?;
    }
    let pass = BlendPass {
        blend_image,
        render_pass,
        ops: blend_ops,
        clears: region_clears(target.height(), &blend_damage, frame.presentation_transform),
        output_tf,
    };
    if let Some(copy) = prepare_blend_copy(
        device,
        draw,
        arena,
        target,
        &pass,
        &blend_damage,
        frame.presentation_transform,
    )? {
        ops.push(FrameOp::Quad(copy));
    }
    Ok(Some(pass))
}

fn prepare_blend_copy(
    device: &Rc<VulkanDevice>,
    draw: &mut DrawState,
    arena: &mut UniformArena,
    target: &dyn PaintedTarget,
    pass: &BlendPass,
    damage: &DamageRegion,
    presentation: OutputPresentationTransform,
) -> Result<Option<QuadDraw>, RendererError> {
    let color = crate::render::blend::encode_from_linear(pass.output_tf);
    let mut key = TexturePipelineKey::from_color(Some(&color), true);
    key.alpha_mode = 0;
    let pipeline = draw.pipeline_for(key).map_err(|error| {
        log::error!("{error}");
        device.map_error(RendererError::RenderFailed)
    })?;
    let frame = RenderFrame {
        recipe: &OutputFrameRecipe { elements: Vec::new() },
        damage,
        preserve_contents: true,
        presentation_transform: presentation,
        sync_mode: RenderSyncMode::BlockingFinishFallback,
        clear_color: None,
        blur_reference: None,
        linear_blend: None,
        supersample: None,
        supersample_damage: None,
    };
    prepare_sampled(
        device,
        draw,
        arena,
        target,
        &frame,
        pipeline,
        pass.blend_image.view(),
        pass.blend_image.view(),
        [target.width() as f32, target.height() as f32],
        crate::color::ColorRepresentation::default().yuv_conversion(false),
        0,
        0,
        target.width(),
        target.height(),
        Mat3::identity(),
        1.0,
        &TextureMask::None,
        damage,
        Some(&color),
    )
}

pub(super) fn record_foreign_texture_sync(
    device_id: crate::render::RenderDeviceId,
    texture: &Rc<dyn Texture>,
    explicit_sync: bool,
    foreign_images: &mut Vec<vk::Image>,
    foreign_textures: &mut Vec<Rc<dyn Texture>>,
) {
    let Some(sampled) = texture::sampled_texture(texture.as_ref(), device_id) else {
        return;
    };
    if !sampled.foreign() {
        return;
    }
    if !foreign_images.contains(&sampled.image()) {
        foreign_images.push(sampled.image());
    }
    if !explicit_sync
        && !foreign_textures.iter().any(|existing| {
            texture::sampled_texture(existing.as_ref(), device_id)
                .is_some_and(|t| t.image() == sampled.image())
        })
    {
        foreign_textures.push(Rc::clone(texture));
    }
}

fn append_elements(
    device: &Rc<VulkanDevice>,
    draw: &mut DrawState,
    arena: &mut UniformArena,
    target: &dyn PaintedTarget,
    frame: &RenderFrame<'_>,
    ops: &mut Vec<FrameOp>,
    kept_textures: &mut Vec<Rc<dyn Texture>>,
    foreign_images: &mut Vec<vk::Image>,
    foreign_textures: &mut Vec<Rc<dyn Texture>>,
    include_effects: bool,
) -> Result<(), RendererError> {
    for element in &frame.recipe.elements {
        match element {
            FrameElement::Texture { element, .. } => {
                if let Some(quad) = prepare_texture(device, draw, arena, target, element, frame)? {
                    record_foreign_texture_sync(
                        device.device_id(),
                        &element.texture,
                        element.explicit_sync,
                        foreign_images,
                        foreign_textures,
                    );
                    kept_textures.push(Rc::clone(&element.texture));
                    ops.push(FrameOp::Quad(quad));
                }
            }
            FrameElement::Effect { .. } if !include_effects => {}
            FrameElement::Effect { element, .. } => {
                if let Some(op) = prepare_effect(device, draw, arena, target, element, frame) {
                    ops.push(op);
                }
            }
        }
    }
    Ok(())
}

fn record_pass_ops(
    vulkan: &ash::Device,
    command: vk::CommandBuffer,
    draw: &DrawState,
    render_pass: vk::RenderPass,
    framebuffer: vk::Framebuffer,
    image: vk::Image,
    width: i32,
    height: i32,
    clears: &[vk::Rect2D],
    clear_color: [f32; 4],
    ops: &[FrameOp],
) {
    let mut cleared = false;
    begin_pass(
        vulkan,
        command,
        draw,
        render_pass,
        framebuffer,
        width,
        height,
        clears,
        clear_color,
        &mut cleared,
    );
    for op in ops {
        match op {
            FrameOp::Quad(quad) => draw_quad(vulkan, command, quad),
            FrameOp::Blur { job, results } => {
                unsafe { vulkan.cmd_end_render_pass(command) };
                let mut layout = vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL;
                job.record(vulkan, command, draw, image, &mut layout);
                cleared = true;
                begin_pass(
                    vulkan,
                    command,
                    draw,
                    render_pass,
                    framebuffer,
                    width,
                    height,
                    clears,
                    clear_color,
                    &mut cleared,
                );
                for result in results {
                    draw_quad(vulkan, command, result);
                }
            }
        }
    }
    unsafe { vulkan.cmd_end_render_pass(command) };
}

fn transition_blend_to_attachment(
    vulkan: &ash::Device,
    command: vk::CommandBuffer,
    image: &super::resources::BlendImage,
) {
    let old = image.layout.get();
    let (src_stage, src_access) = if old == vk::ImageLayout::UNDEFINED {
        (vk::PipelineStageFlags::TOP_OF_PIPE, vk::AccessFlags::empty())
    } else {
        (vk::PipelineStageFlags::FRAGMENT_SHADER, vk::AccessFlags::SHADER_READ)
    };
    command::image_barrier(
        vulkan,
        command,
        image.image(),
        old,
        vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
        src_stage,
        vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
        src_access,
        vk::AccessFlags::COLOR_ATTACHMENT_READ | vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
    );
}

fn transition_attachment_to_shader_read(
    vulkan: &ash::Device,
    command: vk::CommandBuffer,
    image: vk::Image,
) {
    command::image_barrier(
        vulkan,
        command,
        image,
        vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
        vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
        vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
        vk::PipelineStageFlags::FRAGMENT_SHADER,
        vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
        vk::AccessFlags::SHADER_READ,
    );
}

fn record_blend_pass(
    vulkan: &ash::Device,
    command: vk::CommandBuffer,
    draw: &DrawState,
    target: &dyn PaintedTarget,
    pass: &BlendPass,
) {
    transition_blend_to_attachment(vulkan, command, &pass.blend_image);
    record_pass_ops(
        vulkan,
        command,
        draw,
        pass.render_pass,
        pass.blend_image.framebuffer(),
        pass.blend_image.image(),
        target.width(),
        target.height(),
        &pass.clears,
        [0.0, 0.0, 0.0, 0.0],
        &pass.ops,
    );
    transition_attachment_to_shader_read(vulkan, command, pass.blend_image.image());
}

fn write_downsample_set(
    device: &ash::Device,
    set: vk::DescriptorSet,
    sampler: vk::Sampler,
    view: vk::ImageView,
) {
    let image = vk::DescriptorImageInfo {
        sampler,
        image_view: view,
        image_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
    };
    let write = vk::WriteDescriptorSet::default()
        .dst_set(set)
        .dst_binding(0)
        .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
        .image_info(std::slice::from_ref(&image));
    unsafe { device.update_descriptor_sets(std::slice::from_ref(&write), &[]) };
}

fn supersample_pass_damage_and_scissors(
    frame: &RenderFrame<'_>,
    render_width: i32,
    render_height: i32,
    phys_width: i32,
    phys_height: i32,
) -> Option<(DamageRegion, Vec<vk::Rect2D>, Vec<vk::Rect2D>, bool)> {
    let full_bounds = RectI::new(0, 0, render_width, render_height)?;
    let _phys_bounds = RectI::new(0, 0, phys_width, phys_height)?;
    if let Some(ss_damage) = frame.supersample_damage.filter(|_| frame.preserve_contents) {
        let horiz_scissors = ss_damage
            .horiz_damage
            .rects()
            .iter()
            .filter_map(|r| framebuffer_rect(render_height, *r, frame.presentation_transform))
            .filter_map(vulkan_scissor)
            .collect();
        let vert_scissors = ss_damage
            .phys_damage
            .rects()
            .iter()
            .filter_map(|r| framebuffer_rect(phys_height, *r, frame.presentation_transform))
            .filter_map(vulkan_scissor)
            .collect();
        Some((ss_damage.scene_damage.clone(), horiz_scissors, vert_scissors, true))
    } else {
        let horiz_scissors = vec![vk::Rect2D {
            offset: vk::Offset2D::default(),
            extent: vk::Extent2D { width: phys_width as u32, height: render_height as u32 },
        }];
        let vert_scissors = vec![vk::Rect2D {
            offset: vk::Offset2D::default(),
            extent: vk::Extent2D { width: phys_width as u32, height: phys_height as u32 },
        }];
        Some((DamageRegion::from_rect(full_bounds), horiz_scissors, vert_scissors, false))
    }
}

fn prepare_supersample_pass(
    device: &Rc<VulkanDevice>,
    draw: &mut DrawState,
    arena: &mut UniformArena,
    target: &dyn PaintedTarget,
    frame: &RenderFrame<'_>,
    ss: crate::render::GpuSupersampleFrame,
    kept_textures: &mut Vec<Rc<dyn Texture>>,
    foreign_images: &mut Vec<vk::Image>,
    foreign_textures: &mut Vec<Rc<dyn Texture>>,
) -> Result<SupersamplePass, RendererError> {
    let Some((scene_damage, horiz_scissors, vert_scissors, preserve_contents)) =
        supersample_pass_damage_and_scissors(
            frame,
            ss.render_width,
            ss.render_height,
            target.width(),
            target.height(),
        )
    else {
        log::error!("vulkan supersample target has no positive size");
        return Err(RendererError::RenderFailed);
    };
    let output_format = target.attachment_format();
    draw.use_attachment(vk::Format::R16G16B16A16_SFLOAT)
        .map_err(|error| {
            log::error!("{error}");
            device.map_error(RendererError::RenderFailed)
        })?;
    let full_image = draw
        .ensure_blend_image(ss.render_width, ss.render_height)
        .map_err(|error| {
            log::error!("{error}");
            device.map_error(RendererError::RenderFailed)
        })?;
    let horiz_image = draw
        .ensure_blend_image(target.width(), ss.render_height)
        .map_err(|error| {
            log::error!("{error}");
            device.map_error(RendererError::RenderFailed)
        })?;
    let full_render_pass = draw.active_render_pass();
    let h_pipeline = draw.downsample_pipeline().map_err(|error| {
        log::error!("{error}");
        device.map_error(RendererError::RenderFailed)
    })?;
    let [r, g, b, a] = frame.clear_color.unwrap_or_else(|| target.clear_color());
    let linear_clear = [
        ss.output_tf.decode(f64::from(r)) as f32,
        ss.output_tf.decode(f64::from(g)) as f32,
        ss.output_tf.decode(f64::from(b)) as f32,
        a,
    ];
    let full_target = BlendImageTarget {
        image: Rc::clone(&full_image),
        render_pass: full_render_pass,
        clear_color: linear_clear,
    };
    let elements = crate::render::blend::retarget_elements(&frame.recipe.elements, ss.output_tf);
    let recipe = OutputFrameRecipe { elements };
    let scene_frame = RenderFrame {
        recipe: &recipe,
        damage: &scene_damage,
        preserve_contents,
        presentation_transform: frame.presentation_transform,
        sync_mode: frame.sync_mode,
        clear_color: Some(linear_clear),
        blur_reference: frame.blur_reference,
        linear_blend: Some(ss.output_tf),
        supersample: None,
        supersample_damage: None,
    };
    let mut scene_ops = Vec::new();
    append_elements(
        device,
        draw,
        arena,
        &full_target,
        &scene_frame,
        &mut scene_ops,
        kept_textures,
        foreign_images,
        foreign_textures,
        true,
    )?;
    let scene_clears =
        clear_rects(&full_target, &scene_damage, preserve_contents, frame.presentation_transform);
    draw.use_attachment(output_format).map_err(|error| {
        log::error!("{error}");
        device.map_error(RendererError::RenderFailed)
    })?;
    let v_pipeline = draw.downsample_pipeline().map_err(|error| {
        log::error!("{error}");
        device.map_error(RendererError::RenderFailed)
    })?;
    let h_set = draw
        .allocate_set_for(draw.downsample_set_layout())
        .map_err(|error| {
            log::error!("{error}");
            device.map_error(RendererError::RenderFailed)
        })?;
    write_downsample_set(&device.device, h_set, draw.nearest_sampler(), full_image.view());
    let v_set = draw
        .allocate_set_for(draw.downsample_set_layout())
        .map_err(|error| {
            log::error!("{error}");
            device.map_error(RendererError::RenderFailed)
        })?;
    write_downsample_set(&device.device, v_set, draw.nearest_sampler(), horiz_image.view());
    let filter = super::pipeline::downsample_filter_id(ss.filter);
    let encode_tf = crate::render::color_pipeline::shader_tf(ss.output_tf);
    let dst_color = color_uniforms(Some(&crate::render::blend::encode_from_linear(ss.output_tf)));
    Ok(SupersamplePass {
        full_image,
        horiz_image,
        full_render_pass,
        scene_ops,
        scene_clears,
        linear_clear,
        horiz: DownsampleStep {
            pipeline: h_pipeline,
            set: h_set,
            push: super::pipeline::DownsamplePush {
                src_size: [ss.render_width as f32, ss.render_height as f32],
                dst_size: [target.width() as f32, ss.render_height as f32],
                axis: [1.0, 0.0],
                filter,
                encode_tf: 0,
                dst_bt1886_lb_over_lw: 0.0,
                dst_power_exponent: 1.0,
            },
            width: target.width(),
            height: ss.render_height,
            scissors: horiz_scissors,
        },
        vert: DownsampleStep {
            pipeline: v_pipeline,
            set: v_set,
            push: super::pipeline::DownsamplePush {
                src_size: [target.width() as f32, ss.render_height as f32],
                dst_size: [target.width() as f32, target.height() as f32],
                axis: [0.0, 1.0],
                filter,
                encode_tf,
                dst_bt1886_lb_over_lw: dst_color.dst_bt1886_lb_over_lw,
                dst_power_exponent: dst_color.dst_power_exponent,
            },
            width: target.width(),
            height: target.height(),
            scissors: vert_scissors,
        },
    })
}

fn record_downsample_step(
    vulkan: &ash::Device,
    command: vk::CommandBuffer,
    draw: &DrawState,
    render_pass: vk::RenderPass,
    framebuffer: vk::Framebuffer,
    step: &DownsampleStep,
) {
    if step.scissors.is_empty() {
        return;
    }
    let extent = vk::Extent2D { width: step.width as u32, height: step.height as u32 };
    let area = vk::Rect2D { offset: vk::Offset2D::default(), extent };
    let begin = vk::RenderPassBeginInfo::default()
        .render_pass(render_pass)
        .framebuffer(framebuffer)
        .render_area(area);
    let viewport = vk::Viewport {
        x: 0.0,
        y: 0.0,
        width: step.width as f32,
        height: step.height as f32,
        min_depth: 0.0,
        max_depth: 1.0,
    };
    let push_bytes = unsafe {
        std::slice::from_raw_parts(
            (&step.push as *const super::pipeline::DownsamplePush).cast::<u8>(),
            std::mem::size_of::<super::pipeline::DownsamplePush>(),
        )
    };
    unsafe {
        vulkan.cmd_begin_render_pass(command, &begin, vk::SubpassContents::INLINE);
        vulkan.cmd_set_viewport(command, 0, std::slice::from_ref(&viewport));
        vulkan.cmd_bind_pipeline(command, vk::PipelineBindPoint::GRAPHICS, step.pipeline);
        vulkan.cmd_bind_descriptor_sets(
            command,
            vk::PipelineBindPoint::GRAPHICS,
            draw.downsample_pipeline_layout(),
            0,
            std::slice::from_ref(&step.set),
            &[],
        );
        vulkan.cmd_push_constants(
            command,
            draw.downsample_pipeline_layout(),
            vk::ShaderStageFlags::FRAGMENT,
            0,
            push_bytes,
        );
        for &scissor in &step.scissors {
            vulkan.cmd_set_scissor(command, 0, std::slice::from_ref(&scissor));
            vulkan.cmd_draw(command, 3, 1, 0, 0);
        }
        vulkan.cmd_end_render_pass(command);
    }
}

fn record_supersample_pass(
    vulkan: &ash::Device,
    command: vk::CommandBuffer,
    draw: &DrawState,
    target: &dyn PaintedTarget,
    pass: &SupersamplePass,
) {
    transition_blend_to_attachment(vulkan, command, &pass.full_image);
    record_pass_ops(
        vulkan,
        command,
        draw,
        pass.full_render_pass,
        pass.full_image.framebuffer(),
        pass.full_image.image(),
        pass.full_image.width,
        pass.full_image.height,
        &pass.scene_clears,
        pass.linear_clear,
        &pass.scene_ops,
    );
    transition_attachment_to_shader_read(vulkan, command, pass.full_image.image());

    transition_blend_to_attachment(vulkan, command, &pass.horiz_image);
    record_downsample_step(
        vulkan,
        command,
        draw,
        pass.full_render_pass,
        pass.horiz_image.framebuffer(),
        &pass.horiz,
    );
    transition_attachment_to_shader_read(vulkan, command, pass.horiz_image.image());

    record_downsample_step(
        vulkan,
        command,
        draw,
        target.render_pass(),
        target.framebuffer(),
        &pass.vert,
    );
}

fn region_clears(
    height: i32,
    damage: &DamageRegion,
    presentation: OutputPresentationTransform,
) -> Vec<vk::Rect2D> {
    damage
        .rects()
        .iter()
        .copied()
        .filter_map(|rect| framebuffer_rect(height, rect, presentation))
        .filter_map(vulkan_scissor)
        .collect()
}

pub(super) fn paint(
    device: &Rc<VulkanDevice>,
    draw: &mut DrawState,
    target: &dyn PaintedTarget,
    frame: RenderFrame<'_>,
    pending: &mut Vec<PendingFrame>,
    pending_shm_uploads: &mut Vec<texture::PendingShmUpload>,
    acquires: Vec<super::sync::StashedSemaphore>,
) -> Result<RenderCompletion, RendererError> {
    if target.width() <= 0 || target.height() <= 0 {
        log::error!("vulkan render target has no positive size");
        return Err(RendererError::RenderFailed);
    }
    draw.reset_descriptors().map_err(|error| {
        log::error!("{error}");
        device.map_error(RendererError::RenderFailed)
    })?;
    let mut ubo_arena = UniformArena::new(device.min_uniform_buffer_offset_alignment);
    let mut ops = Vec::new();
    let mut kept_textures = Vec::new();
    let mut foreign_images: Vec<vk::Image> = Vec::new();
    let mut foreign_textures = Vec::new();
    let mut blend_pass = None;
    let mut supersample_pass = None;
    let (clear_rects, clear_color) = if let Some(ss) = frame.supersample {
        supersample_pass = Some(prepare_supersample_pass(
            device,
            draw,
            &mut ubo_arena,
            target,
            &frame,
            ss,
            &mut kept_textures,
            &mut foreign_images,
            &mut foreign_textures,
        )?);
        (Vec::new(), [0.0; 4])
    } else {
        draw.use_attachment(target.attachment_format())
            .map_err(|error| {
                log::error!("{error}");
                device.map_error(RendererError::RenderFailed)
            })?;
        let output_bounds =
            RectI::new(0, 0, target.width(), target.height()).ok_or(RendererError::RenderFailed)?;
        let effective_damage = crate::render::effective_frame_damage(
            frame.damage,
            output_bounds,
            frame.preserve_contents,
        );
        let effective_frame = RenderFrame { damage: &effective_damage, ..frame };
        blend_pass = prepare_linear_pass(
            device,
            draw,
            &mut ubo_arena,
            target,
            &effective_frame,
            &mut ops,
            &mut kept_textures,
            &mut foreign_images,
            &mut foreign_textures,
        )?;
        if blend_pass.is_none() {
            append_elements(
                device,
                draw,
                &mut ubo_arena,
                target,
                &effective_frame,
                &mut ops,
                &mut kept_textures,
                &mut foreign_images,
                &mut foreign_textures,
                true,
            )?;
        }
        let clears = clear_rects(
            target,
            &effective_damage,
            frame.preserve_contents,
            frame.presentation_transform,
        );
        let clear = frame.clear_color.unwrap_or_else(|| target.clear_color());
        (clears, clear)
    };
    ubo_arena.flush().map_err(|error| {
        log::error!("{error}");
        device.map_error(RendererError::RenderFailed)
    })?;
    let explicit = frame.sync_mode == RenderSyncMode::ExplicitInFence;
    let foreign_planes = foreign_plane_fds(&foreign_textures, device.device_id());
    let implicit = super::sync::implicit_read_waits(device, &foreign_planes)?;
    let mut acquires = acquires;
    acquires.extend(implicit);
    let waits = OwnedSemaphores::from_stashed(device, acquires);
    let mut flushed: Vec<(Rc<texture::VulkanTexture>, texture::PendingShmUpload)> = Vec::new();
    for upload in std::mem::take(pending_shm_uploads) {
        if let Some(tex) = upload.texture.upgrade() {
            flushed.push((tex, upload));
        }
    }
    let mut sampled_shm_textures: Vec<&texture::VulkanTexture> = Vec::new();
    let mut seen_sampled_images: Vec<vk::Image> = Vec::new();
    for tex in &kept_textures {
        let Some(sampled) = texture::sampled_texture(tex.as_ref(), device.device_id()) else {
            continue;
        };
        if sampled.foreign() || seen_sampled_images.contains(&sampled.image()) {
            continue;
        }
        seen_sampled_images.push(sampled.image());
        sampled_shm_textures.push(sampled);
    }
    let external = target.external();
    let graphics_family = device.graphics_queue_family;
    let distinct_transfer_family = device.distinct_transfer_queue_family;
    let submitted = match device.submit_rendered(explicit, waits.as_slice(), |vulkan, command| {
        if !flushed.is_empty() {
            let mut image_layouts: HashMap<vk::Image, vk::ImageLayout> = HashMap::new();
            for (tex, upload) in &flushed {
                if upload.regions.is_empty() {
                    continue;
                }
                let old_layout = *image_layouts
                    .get(&tex.image())
                    .unwrap_or(&tex.layout().get());
                let (src_stage, src_access) = match old_layout {
                    vk::ImageLayout::UNDEFINED => {
                        (vk::PipelineStageFlags::TOP_OF_PIPE, vk::AccessFlags::empty())
                    }
                    vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL => {
                        (vk::PipelineStageFlags::FRAGMENT_SHADER, vk::AccessFlags::SHADER_READ)
                    }
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL => {
                        (vk::PipelineStageFlags::TRANSFER, vk::AccessFlags::TRANSFER_WRITE)
                    }
                    _ => (vk::PipelineStageFlags::ALL_COMMANDS, vk::AccessFlags::MEMORY_WRITE),
                };
                command::image_barrier(
                    vulkan,
                    command,
                    tex.image(),
                    old_layout,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    src_stage,
                    vk::PipelineStageFlags::TRANSFER,
                    src_access,
                    vk::AccessFlags::TRANSFER_WRITE,
                );
                unsafe {
                    vulkan.cmd_copy_buffer_to_image(
                        command,
                        upload.staging.buffer(),
                        tex.image(),
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        &upload.regions,
                    );
                }
                image_layouts.insert(tex.image(), vk::ImageLayout::TRANSFER_DST_OPTIMAL);
            }
            for &image in image_layouts.keys() {
                command::image_barrier(
                    vulkan,
                    command,
                    image,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::PipelineStageFlags::FRAGMENT_SHADER,
                    vk::AccessFlags::TRANSFER_WRITE,
                    vk::AccessFlags::SHADER_READ,
                );
            }
        }
        if let Some(tf) = distinct_transfer_family {
            for tex in &sampled_shm_textures {
                if tex.ownership().get() == texture::QueueOwnership::ReleasedToGraphics {
                    command::image_ownership_barrier(
                        vulkan,
                        command,
                        tex.image(),
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                        vk::PipelineStageFlags::TOP_OF_PIPE,
                        vk::PipelineStageFlags::FRAGMENT_SHADER,
                        vk::AccessFlags::empty(),
                        vk::AccessFlags::SHADER_READ,
                        tf,
                        graphics_family,
                    );
                }
            }
        }
        let old_layout = target.layout().get();
        if external {
            command::record_barrier(
                vulkan,
                command,
                target.image(),
                command::foreign_acquire(
                    old_layout == vk::ImageLayout::UNDEFINED,
                    vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                    vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                    vk::AccessFlags::COLOR_ATTACHMENT_READ
                        | vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
                    graphics_family,
                ),
            );
        } else {
            let (src_stage, src_access) = if old_layout == vk::ImageLayout::UNDEFINED {
                (vk::PipelineStageFlags::TOP_OF_PIPE, vk::AccessFlags::empty())
            } else {
                (
                    vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                    vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
                )
            };
            command::image_barrier(
                vulkan,
                command,
                target.image(),
                old_layout,
                vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                src_stage,
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                src_access,
                vk::AccessFlags::COLOR_ATTACHMENT_READ | vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
            );
        }
        for image in &foreign_images {
            let spec = command::foreign_acquire(
                false,
                vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                vk::PipelineStageFlags::FRAGMENT_SHADER,
                vk::AccessFlags::SHADER_READ,
                graphics_family,
            );
            command::record_barrier(vulkan, command, *image, spec);
        }
        if let Some(pass) = &supersample_pass {
            record_supersample_pass(vulkan, command, draw, target, pass);
        } else {
            if let Some(pass) = &blend_pass {
                record_blend_pass(vulkan, command, draw, target, pass);
            }
            let mut layout = vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL;
            let mut pass_open = false;
            let mut cleared = false;
            for op in &ops {
                match op {
                    FrameOp::Quad(quad) => {
                        if !pass_open {
                            begin_output_pass(
                                vulkan,
                                command,
                                draw,
                                target,
                                &clear_rects,
                                clear_color,
                                &mut cleared,
                            );
                            pass_open = true;
                        }
                        draw_quad(vulkan, command, quad);
                    }
                    FrameOp::Blur { job, results } => {
                        if !pass_open {
                            begin_output_pass(
                                vulkan,
                                command,
                                draw,
                                target,
                                &clear_rects,
                                clear_color,
                                &mut cleared,
                            );
                        }
                        unsafe { vulkan.cmd_end_render_pass(command) };
                        job.record(vulkan, command, draw, target.image(), &mut layout);
                        begin_output_pass(
                            vulkan,
                            command,
                            draw,
                            target,
                            &clear_rects,
                            clear_color,
                            &mut cleared,
                        );
                        pass_open = true;
                        for result in results {
                            draw_quad(vulkan, command, result);
                        }
                    }
                }
            }
            if !pass_open {
                begin_output_pass(
                    vulkan,
                    command,
                    draw,
                    target,
                    &clear_rects,
                    clear_color,
                    &mut cleared,
                );
            }
            unsafe { vulkan.cmd_end_render_pass(command) };
        }
        for image in &foreign_images {
            let spec = command::foreign_release(
                vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                vk::PipelineStageFlags::FRAGMENT_SHADER,
                vk::AccessFlags::SHADER_READ,
                graphics_family,
            );
            command::record_barrier(vulkan, command, *image, spec);
        }
        if external {
            // Jay's final_barriers releases a direct framebuffer from
            // COLOR_ATTACHMENT_OPTIMAL back to the foreign queue.
            command::record_barrier(
                vulkan,
                command,
                target.image(),
                command::foreign_release(
                    vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                    vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                    vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
                    graphics_family,
                ),
            );
        }
        Ok(())
    }) {
        Ok(submitted) => submitted,
        Err(err) => {
            if !device.is_lost() && !flushed.is_empty() {
                let mut restored: Vec<texture::PendingShmUpload> =
                    flushed.into_iter().map(|(_, upload)| upload).collect();
                restored.append(pending_shm_uploads);
                *pending_shm_uploads = restored;
            }
            return Err(err);
        }
    };
    for (tex, _) in &flushed {
        tex.layout().set(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
    }
    for tex in &sampled_shm_textures {
        if tex.ownership().get() == texture::QueueOwnership::ReleasedToGraphics {
            tex.ownership().set(texture::QueueOwnership::Graphics);
            tex.layout().set(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
        }
    }
    target.layout().set(if external {
        vk::ImageLayout::GENERAL
    } else {
        vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL
    });
    if let Some(pass) = &blend_pass {
        pass.blend_image
            .layout
            .set(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
    }
    if let Some(pass) = &supersample_pass {
        pass.full_image
            .layout
            .set(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
        pass.horiz_image
            .layout
            .set(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
    }
    let mut blur_scratches = Vec::new();
    collect_blur_scratches(&mut ops, &mut blend_pass, &mut supersample_pass, &mut blur_scratches);
    let ubo_buffers = ubo_arena.into_buffers();
    let recycle = FrameRecycle { ubo_buffers, blur_scratches };
    match submitted {
        RenderedSubmit::Blocked => {
            for tex in &sampled_shm_textures {
                tex.set_last_gfx_use(None);
            }
            if !device.is_lost() {
                waits.recycle_into(device);
                draw.recycle_frame(recycle);
            }
            Ok(RenderCompletion::blocking_fallback())
        }
        RenderedSubmit::Explicit(detached) => {
            super::sync::attach_implicit_read_fence(device, &foreign_planes, detached.sync_fd());
            if !sampled_shm_textures.is_empty() {
                match super::memory::duplicate_fd(detached.sync_fd()) {
                    Ok(dup) => {
                        let shared = Rc::new(dup);
                        for tex in &sampled_shm_textures {
                            tex.set_last_gfx_use(Some(Rc::clone(&shared)));
                        }
                    }
                    Err(err) => {
                        log::warn!(
                            "vulkan failed to duplicate explicit render sync_fd for SHM tracking: {err}"
                        );
                        if let Err(wait_err) =
                            crate::sync::wait_sync_file_cpu(detached.sync_fd().as_fd())
                        {
                            log::warn!(
                                "vulkan fallback wait on explicit render sync_fd failed: {wait_err}"
                            );
                        }
                        for tex in &sampled_shm_textures {
                            tex.set_last_gfx_use(None);
                        }
                    }
                }
            }
            let pools = draw.park_pools();
            let target_keep_alive = target.keep_alive();
            let (sync_fd, parked) = detached.into_frame(
                device,
                waits.into_handles(),
                pools,
                Box::new((
                    ops,
                    blend_pass,
                    supersample_pass,
                    kept_textures,
                    target_keep_alive,
                    flushed,
                )),
                Some(Box::new(recycle)),
            );
            if crate::logger::ENABLE_NOISY_LOG {
                log::debug!("vulkan exported explicit render fence fd={}", sync_fd.as_raw_fd());
            }
            pending.push(parked);
            Ok(RenderCompletion::explicit(sync_fd))
        }
    }
}

fn collect_blur_scratches(
    ops: &mut [FrameOp],
    blend_pass: &mut Option<BlendPass>,
    supersample_pass: &mut Option<SupersamplePass>,
    out: &mut Vec<BlurScratch>,
) {
    let mut drain = |list: &mut [FrameOp]| {
        for op in list {
            if let FrameOp::Blur { job, .. } = op {
                if let Some(scratch) = job.take_scratch() {
                    out.push(scratch);
                }
            }
        }
    };
    drain(ops);
    if let Some(pass) = blend_pass {
        drain(&mut pass.ops);
    }
    if let Some(pass) = supersample_pass {
        drain(&mut pass.scene_ops);
    }
}

fn foreign_plane_fds(
    textures: &[Rc<dyn crate::render::Texture>],
    device_id: crate::render::RenderDeviceId,
) -> Vec<&std::os::fd::OwnedFd> {
    textures
        .iter()
        .filter_map(|texture| texture::sampled_texture(texture.as_ref(), device_id))
        .flat_map(|texture| texture.plane_fds().iter())
        .collect()
}

fn yuv_draw(element: &TextureElement, yuv_mode: u32) -> crate::color::YuvConversion {
    if let Some(yuv) = element.yuv {
        return yuv;
    }
    crate::color::ColorRepresentation::default()
        .yuv_conversion(yuv_mode == crate::render::color_pipeline::YUV_BT709_LIMITED_10)
}

fn prepare_texture(
    device: &Rc<VulkanDevice>,
    draw: &mut DrawState,
    arena: &mut UniformArena,
    target: &dyn PaintedTarget,
    element: &TextureElement,
    frame: &RenderFrame<'_>,
) -> Result<Option<QuadDraw>, RendererError> {
    let Some(texture) = texture::sampled_texture(element.texture.as_ref(), device.device_id())
    else {
        return Ok(None);
    };
    let mut key = TexturePipelineKey::from_color(element.color.as_deref(), true);
    key.yuv_mode = texture.yuv_mode();
    if !texture.samples_as_opaque() {
        key.alpha_mode = element.alpha_mode;
    }
    let pipeline = draw.pipeline_for(key).map_err(|error| {
        log::error!("{error}");
        device.map_error(RendererError::RenderFailed)
    })?;
    let chroma =
        if texture.uv_view() == vk::ImageView::null() { texture.view() } else { texture.uv_view() };
    let yuv = yuv_draw(element, texture.yuv_mode());
    prepare_sampled(
        device,
        draw,
        arena,
        target,
        frame,
        pipeline,
        texture.view(),
        chroma,
        texture.yuv_size(),
        yuv,
        element.x,
        element.y,
        element.width,
        element.height,
        element.tex_transform,
        crate::render::effective_alpha(element.alpha, element.alpha_multiplier),
        &element.mask,
        &element.damage,
        element.color.as_deref(),
    )
}

fn prepare_sampled(
    device: &Rc<VulkanDevice>,
    draw: &mut DrawState,
    arena: &mut UniformArena,
    target: &dyn PaintedTarget,
    frame: &RenderFrame<'_>,
    pipeline: vk::Pipeline,
    view: vk::ImageView,
    chroma: vk::ImageView,
    yuv_size: [f32; 2],
    yuv: crate::color::YuvConversion,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    tex_transform: Mat3,
    alpha: f32,
    mask: &TextureMask,
    damage: &DamageRegion,
    color: Option<&ColorTransform>,
) -> Result<Option<QuadDraw>, RendererError> {
    let Some(item_bounds) = RectI::new(x, y, width, height) else {
        return Ok(None);
    };
    let Some(output_bounds) = RectI::new(0, 0, target.width(), target.height()) else {
        return Ok(None);
    };
    let clipped = crate::render::clipped_element_damage(
        frame.damage,
        Some(output_bounds),
        item_bounds,
        damage,
    );
    if clipped.is_empty() {
        return Ok(None);
    }
    let scissors = clipped
        .rects()
        .iter()
        .filter_map(|rect| framebuffer_rect(target.height(), *rect, frame.presentation_transform))
        .filter_map(vulkan_scissor)
        .collect::<Vec<_>>();
    if scissors.is_empty() {
        return Ok(None);
    }
    let projection = transform::output_projection(
        target.width() as f32,
        target.height() as f32,
        frame.presentation_transform,
    );
    let transform = columns(transform::project_box(
        x as f32,
        y as f32,
        width as f32,
        height as f32,
        projection,
    ));
    let tex = columns(tex_transform);
    let clip = clip_uniforms(mask);
    let color = color_uniforms(color);
    let uniforms = DrawUniforms {
        transform_c0: transform[0],
        transform_c1: transform[1],
        transform_c2: transform[2],
        tex_c0: tex[0],
        tex_c1: tex[1],
        tex_c2: tex[2],
        item_size: [width as f32, height as f32],
        alpha,
        clip_mode: clip.mode,
        outer_rect: clip.outer,
        inner_rect: clip.inner,
        outer_radius: clip.outer_radius,
        outer_power: clip.outer_power,
        inner_radius: clip.inner_radius,
        inner_power: clip.inner_power,
        color_matrix_0: color.matrix[0],
        color_matrix_1: color.matrix[1],
        color_matrix_2: color.matrix[2],
        src_bt1886_lb_over_lw: color.src_bt1886_lb_over_lw,
        dst_bt1886_lb_over_lw: color.dst_bt1886_lb_over_lw,
        src_power_exponent: color.src_power_exponent,
        dst_power_exponent: color.dst_power_exponent,
        yuv_size,
        yuv_site: yuv.site,
        yuv_row0: yuv.rows[0],
        yuv_row1: yuv.rows[1],
        yuv_row2: yuv.rows[2],
        tonemap_max: color.tonemap_max,
        tonemap_dst_max: color.tonemap_dst_max,
        tonemap_dst_min: color.tonemap_dst_min,
        tonemap_dst_ref: color.tonemap_dst_ref,
        tonemap_to_lms_0: color.tonemap_to_lms[0],
        tonemap_to_lms_1: color.tonemap_to_lms[1],
        tonemap_to_lms_2: color.tonemap_to_lms[2],
        tonemap_from_lms_0: color.tonemap_from_lms[0],
        tonemap_from_lms_1: color.tonemap_from_lms[1],
        tonemap_from_lms_2: color.tonemap_from_lms[2],
        tonemap_dst_peak: color.tonemap_dst_peak,
        _pad_tonemap: [0.0; 3],
    };
    let (buffer, offset, range) = arena.alloc_uniform(draw, &uniforms)?;
    let set = draw.allocate_set().map_err(|error| {
        log::error!("{error}");
        device.map_error(RendererError::RenderFailed)
    })?;
    write_set(&device.device, set, draw.sampler(), view, chroma, buffer, offset, range);
    Ok(Some(QuadDraw { pipeline, layout: draw.pipeline_layout(), set, scissors }))
}

fn write_set(
    device: &ash::Device,
    set: vk::DescriptorSet,
    sampler: vk::Sampler,
    view: vk::ImageView,
    chroma: vk::ImageView,
    buffer: vk::Buffer,
    offset: u64,
    range: u64,
) {
    let image = vk::DescriptorImageInfo {
        sampler,
        image_view: view,
        image_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
    };
    let chroma_image = vk::DescriptorImageInfo {
        sampler,
        image_view: chroma,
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
        vk::WriteDescriptorSet::default()
            .dst_set(set)
            .dst_binding(2)
            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .image_info(std::slice::from_ref(&chroma_image)),
    ];
    unsafe { device.update_descriptor_sets(&writes, &[]) };
}

fn columns(transform: Mat3) -> [[f32; 4]; 3] {
    let packed = transform.to_gl_array();
    [
        [packed[0], packed[1], packed[2], 0.0],
        [packed[3], packed[4], packed[5], 0.0],
        [packed[6], packed[7], packed[8], 0.0],
    ]
}

struct ClipUniforms {
    mode: i32,
    outer: [f32; 4],
    inner: [f32; 4],
    outer_radius: f32,
    outer_power: f32,
    inner_radius: f32,
    inner_power: f32,
}

fn clip_uniforms(mask: &TextureMask) -> ClipUniforms {
    match mask {
        TextureMask::None => ClipUniforms {
            mode: 0,
            outer: [0.0; 4],
            inner: [0.0; 4],
            outer_radius: 0.0,
            outer_power: 0.0001,
            inner_radius: 0.0,
            inner_power: 0.0001,
        },
        TextureMask::RoundedClip { clip } => ClipUniforms {
            mode: 1,
            outer: rect_vec(clip.outer_rect),
            inner: [0.0; 4],
            outer_radius: clip.corner_radius.max(0) as f32,
            outer_power: clip.rounding_power.get().max(0.0001),
            inner_radius: 0.0,
            inner_power: 0.0001,
        },
        TextureMask::RoundedClipUnderBorder { clip } => ClipUniforms {
            mode: 4,
            outer: rect_vec(clip.outer_rect),
            inner: [0.0; 4],
            outer_radius: clip.corner_radius.max(0) as f32,
            outer_power: clip.rounding_power.get().max(0.0001),
            inner_radius: 0.0,
            inner_power: 0.0001,
        },
        // Corner-only rounding: pixels outside the window box are kept, so
        // client-drawn CSD shadows survive.
        TextureMask::CornerRoundedClip { clip } => ClipUniforms {
            mode: 3,
            outer: rect_vec(clip.outer_rect),
            inner: [0.0; 4],
            outer_radius: clip.corner_radius.max(0) as f32,
            outer_power: clip.rounding_power.get().max(0.0001),
            inner_radius: 0.0,
            inner_power: 0.0001,
        },
        TextureMask::FrameRing { ring } => ClipUniforms {
            mode: 2,
            outer: rect_vec(ring.outer.outer_rect),
            inner: rect_vec(ring.inner.outer_rect),
            outer_radius: ring.outer.corner_radius.max(0) as f32,
            outer_power: ring.outer.rounding_power.get().max(0.0001),
            inner_radius: ring.inner.corner_radius.max(0) as f32,
            inner_power: ring.inner.rounding_power.get().max(0.0001),
        },
    }
}

fn rect_vec(rect: RectI) -> [f32; 4] {
    [rect.x as f32, rect.y as f32, rect.width as f32, rect.height as f32]
}

fn clear_rects(
    target: &dyn PaintedTarget,
    damage: &DamageRegion,
    preserve_contents: bool,
    presentation: OutputPresentationTransform,
) -> Vec<vk::Rect2D> {
    let Some(bounds) = RectI::new(0, 0, target.width(), target.height()) else {
        return Vec::new();
    };
    let effective = crate::render::effective_frame_damage(damage, bounds, preserve_contents);
    if crate::render::should_full_clear(&effective, bounds, preserve_contents) {
        return vec![vk::Rect2D {
            offset: vk::Offset2D::default(),
            extent: vk::Extent2D { width: target.width() as u32, height: target.height() as u32 },
        }];
    }
    effective
        .rects()
        .iter()
        .filter_map(|rect| framebuffer_rect(target.height(), *rect, presentation))
        .filter_map(vulkan_scissor)
        .collect()
}

fn framebuffer_rect(
    target_height: i32,
    rect: RectI,
    presentation: OutputPresentationTransform,
) -> Option<RectI> {
    RectI::new(
        rect.x,
        match presentation {
            OutputPresentationTransform::Normal => target_height - rect.y - rect.height,
            OutputPresentationTransform::FlipY => rect.y,
        },
        rect.width,
        rect.height,
    )
}

fn vulkan_scissor(rect: RectI) -> Option<vk::Rect2D> {
    if rect.width <= 0 || rect.height <= 0 {
        return None;
    }
    Some(vk::Rect2D {
        offset: vk::Offset2D { x: rect.x, y: rect.y },
        extent: vk::Extent2D { width: rect.width as u32, height: rect.height as u32 },
    })
}

fn prepare_effect(
    device: &Rc<VulkanDevice>,
    draw: &mut DrawState,
    arena: &mut UniformArena,
    target: &dyn PaintedTarget,
    element: &EffectElement,
    frame: &RenderFrame<'_>,
) -> Option<FrameOp> {
    match element {
        EffectElement::WindowBorder { ring, gradient, alpha } => {
            prepare_border(device, draw, arena, target, frame, *ring, *gradient, *alpha)
                .map(FrameOp::Quad)
        }
        EffectElement::WindowShadow { clip, style, alpha } => {
            prepare_shadow(device, draw, arena, target, frame, *clip, *style, *alpha)
                .map(FrameOp::Quad)
        }
        EffectElement::DimOverlay { clip, alpha } => {
            prepare_dim(device, draw, arena, target, frame, *clip, *alpha)
        }
        EffectElement::WindowBlurBackdrop { ring, style, alpha } => {
            prepare_blur(device, draw, arena, target, frame, *ring, *style, *alpha)
        }
        EffectElement::SurfaceBlurBackdrop { region, style, alpha } => {
            prepare_surface_blur(device, draw, arena, target, frame, region, *style, *alpha)
        }
        EffectElement::TransparentCutout { clip, grow_under_border } => {
            prepare_cutout(device, draw, arena, target, frame, *clip, *grow_under_border)
                .map(FrameOp::Quad)
        }
    }
}

fn prepare_border(
    device: &Rc<VulkanDevice>,
    draw: &mut DrawState,
    arena: &mut UniformArena,
    target: &dyn PaintedTarget,
    frame: &RenderFrame<'_>,
    ring: RoundedRing,
    gradient: BorderGradient,
    alpha: u8,
) -> Option<QuadDraw> {
    let bounds = ring.outer.outer_rect;
    let scissors = effect_scissors(target, frame, bounds)?;
    let projection = transform::output_projection(
        target.width() as f32,
        target.height() as f32,
        frame.presentation_transform,
    );
    let transform = columns(transform::project_box(
        bounds.x as f32,
        bounds.y as f32,
        bounds.width as f32,
        bounds.height as f32,
        projection,
    ));
    let uniforms = BorderUniforms {
        transform_c0: transform[0],
        transform_c1: transform[1],
        transform_c2: transform[2],
        item_size: [bounds.width as f32, bounds.height as f32],
        outer_radius: ring.outer.corner_radius.max(0) as f32,
        outer_power: ring.outer.rounding_power.get().max(0.0001),
        inner_radius: ring.inner.corner_radius.max(0) as f32,
        inner_power: ring.inner.rounding_power.get().max(0.0001),
        angle: gradient.angle_degrees as f32,
        alpha: f32::from(alpha) / 255.0,
        outer_rect: [0.0, 0.0, bounds.width as f32, bounds.height as f32],
        inner_rect: [
            ring.inner.outer_rect.x.saturating_sub(bounds.x) as f32,
            ring.inner.outer_rect.y.saturating_sub(bounds.y) as f32,
            ring.inner.outer_rect.width as f32,
            ring.inner.outer_rect.height as f32,
        ],
        gradient_start: crate::render::blend::premul_color(
            gradient.start_color,
            frame.linear_blend,
        ),
        gradient_end: crate::render::blend::premul_color(gradient.end_color, frame.linear_blend),
    };
    solid_quad(
        device,
        draw,
        arena,
        draw.border_pipeline(),
        draw.border_layout(),
        draw.border_set_layout(),
        &uniforms,
        scissors,
        "border",
    )
}

fn prepare_shadow(
    device: &Rc<VulkanDevice>,
    draw: &mut DrawState,
    arena: &mut UniformArena,
    target: &dyn PaintedTarget,
    frame: &RenderFrame<'_>,
    clip: RootSurfaceClip,
    style: ShadowVisualStyle,
    alpha: u8,
) -> Option<QuadDraw> {
    let geometry = shadow_geometry(clip, style)?;
    let bounds = geometry.bounds;
    let scissors = effect_scissors(target, frame, bounds)?;
    let projection = transform::output_projection(
        target.width() as f32,
        target.height() as f32,
        frame.presentation_transform,
    );
    let transform = columns(transform::project_box(
        bounds.x as f32,
        bounds.y as f32,
        bounds.width as f32,
        bounds.height as f32,
        projection,
    ));
    let uniforms = ShadowUniforms {
        transform_c0: transform[0],
        transform_c1: transform[1],
        transform_c2: transform[2],
        item_size: [bounds.width as f32, bounds.height as f32],
        corner_radius: clip.corner_radius.max(0) as f32,
        rounding_power: clip.rounding_power.get().max(0.0001),
        shadow_range: geometry.shadow_range as f32,
        shadow_power: style.power.get(),
        _pad: [0.0; 2],
        shadow_color: crate::render::blend::shadow_coverage(style.color, alpha, frame.linear_blend),
        inner_rect: [
            geometry.inner_rect.x as f32,
            geometry.inner_rect.y as f32,
            geometry.inner_rect.width as f32,
            geometry.inner_rect.height as f32,
        ],
    };
    solid_quad(
        device,
        draw,
        arena,
        draw.shadow_pipeline(),
        draw.shadow_layout(),
        draw.shadow_set_layout(),
        &uniforms,
        scissors,
        "shadow",
    )
}

fn prepare_cutout(
    device: &Rc<VulkanDevice>,
    draw: &mut DrawState,
    arena: &mut UniformArena,
    target: &dyn PaintedTarget,
    frame: &RenderFrame<'_>,
    clip: RootSurfaceClip,
    grow_under_border: bool,
) -> Option<QuadDraw> {
    let bounds = clip.outer_rect;
    let scissors = effect_scissors(target, frame, bounds)?;
    let projection = transform::output_projection(
        target.width() as f32,
        target.height() as f32,
        frame.presentation_transform,
    );
    let transform = columns(transform::project_box(
        bounds.x as f32,
        bounds.y as f32,
        bounds.width as f32,
        bounds.height as f32,
        projection,
    ));
    let uniforms = CutoutUniforms {
        transform_c0: transform[0],
        transform_c1: transform[1],
        transform_c2: transform[2],
        item_size: [bounds.width as f32, bounds.height as f32],
        outer_radius: clip.corner_radius.max(0) as f32,
        outer_power: clip.rounding_power.get().max(0.0001),
        outer_rect: [0.0, 0.0, bounds.width as f32, bounds.height as f32],
        grow_under_border: if grow_under_border { 1.0 } else { 0.0 },
        _pad: [0.0; 3],
    };
    solid_quad(
        device,
        draw,
        arena,
        draw.cutout_pipeline(),
        draw.cutout_layout(),
        draw.cutout_set_layout(),
        &uniforms,
        scissors,
        "cutout",
    )
}

fn prepare_dim(
    device: &Rc<VulkanDevice>,
    draw: &mut DrawState,
    arena: &mut UniformArena,
    target: &dyn PaintedTarget,
    frame: &RenderFrame<'_>,
    clip: RootSurfaceClip,
    alpha: u8,
) -> Option<FrameOp> {
    let bounds = clip.outer_rect;
    let Some(local) = RectI::new(0, 0, bounds.width, bounds.height) else {
        return None;
    };
    let element = TextureElement {
        source: TextureSource::Texture,
        texture: draw.dim_texture(),
        x: bounds.x,
        y: bounds.y,
        width: bounds.width,
        height: bounds.height,
        tex_transform: Mat3::identity(),
        damage: frame.damage.clone(),
        blend: true,
        alpha,
        alpha_multiplier: u32::MAX,
        color: None,
        alpha_mode: 0,
        yuv: None,
        mask: TextureMask::RoundedClip {
            clip: RootSurfaceClip::new(local, clip.corner_radius, clip.rounding_power),
        },
        explicit_sync: false,
    };
    match prepare_texture(device, draw, arena, target, &element, frame) {
        Ok(Some(quad)) => Some(FrameOp::Quad(quad)),
        Ok(None) => None,
        Err(_) => {
            log::error!("vulkan skipped dim overlay");
            None
        }
    }
}

fn prepare_blur(
    device: &Rc<VulkanDevice>,
    draw: &mut DrawState,
    arena: &mut UniformArena,
    target: &dyn PaintedTarget,
    frame: &RenderFrame<'_>,
    ring: RoundedRing,
    style: BlurVisualStyle,
    alpha: u8,
) -> Option<FrameOp> {
    let bounds = blur_snapshot_bounds(target, frame.blur_reference, ring.outer, style)?;
    let visible_outer = ring.outer.outer_rect.intersection(bounds)?;
    let _ = effect_scissors(target, frame, visible_outer)?;
    let mask = TextureMask::FrameRing {
        ring: RoundedRing {
            outer: RootSurfaceClip::new(
                ring.outer
                    .outer_rect
                    .translate(bounds.x.saturating_neg(), bounds.y.saturating_neg()),
                ring.outer.corner_radius,
                ring.outer.rounding_power,
            ),
            inner: RootSurfaceClip::new(
                ring.inner
                    .outer_rect
                    .translate(bounds.x.saturating_neg(), bounds.y.saturating_neg()),
                ring.inner.corner_radius,
                ring.inner.rounding_power,
            ),
        },
    };
    let job = blur_framebuffer_rect(device, draw, arena, target, frame, bounds, style)?;
    let result = blur_quad(
        device,
        draw,
        arena,
        target,
        frame,
        job.result_view(),
        bounds,
        Mat3::identity(),
        &mask,
        frame.damage,
        alpha,
    )?;
    Some(FrameOp::Blur { job, results: vec![result] })
}

fn surviving_surface_blur_rects(
    target: &dyn PaintedTarget,
    frame: &RenderFrame<'_>,
    region: &crate::render::BlurRegion,
    style: BlurVisualStyle,
) -> Option<(RectI, Vec<(RectI, Vec<vk::Rect2D>)>)> {
    let bounds = blur_snapshot_bounds_for_rect(target, frame.blur_reference, region.bounds, style)?;
    let mut surviving = Vec::new();
    for raw_rect in region.rects.iter().copied() {
        let Some(rect) = raw_rect
            .intersection(region.bounds)
            .and_then(|r| r.intersection(bounds))
        else {
            continue;
        };
        let Some(scissors) = effect_scissors(target, frame, rect) else {
            continue;
        };
        surviving.push((rect, scissors));
    }
    if surviving.is_empty() {
        None
    } else {
        Some((bounds, surviving))
    }
}

fn prepare_surface_blur(
    device: &Rc<VulkanDevice>,
    draw: &mut DrawState,
    arena: &mut UniformArena,
    target: &dyn PaintedTarget,
    frame: &RenderFrame<'_>,
    region: &crate::render::BlurRegion,
    style: BlurVisualStyle,
    alpha: u8,
) -> Option<FrameOp> {
    let (bounds, surviving) = surviving_surface_blur_rects(target, frame, region, style)?;
    let job = blur_framebuffer_rect(device, draw, arena, target, frame, bounds, style)?;
    let view = job.result_view();
    let mut results = Vec::new();
    for (rect, scissors) in surviving {
        let Some(mut quad) = blur_quad(
            device,
            draw,
            arena,
            target,
            frame,
            view,
            rect,
            crate::render::blur_source_transform(bounds, rect),
            &TextureMask::None,
            &DamageRegion::from_rect(rect),
            alpha,
        ) else {
            continue;
        };
        quad.scissors = scissors;
        results.push(quad);
    }
    if results.is_empty() {
        return None;
    }
    Some(FrameOp::Blur { job, results })
}

/// Copy `bounds` out of the framebuffer and blur it. A window passes its padded
/// ring box; a client region passes `BlurRegion::bounds`.
fn blur_framebuffer_rect(
    device: &Rc<VulkanDevice>,
    draw: &mut DrawState,
    arena: &mut UniformArena,
    target: &dyn PaintedTarget,
    frame: &RenderFrame<'_>,
    bounds: RectI,
    style: BlurVisualStyle,
) -> Option<BlurJob> {
    if bounds.is_empty() {
        return None;
    }
    let copy = framebuffer_rect(target.height(), bounds, frame.presentation_transform)
        .and_then(vulkan_scissor)?;
    BlurJob::new(
        device,
        draw,
        arena,
        bounds.width,
        bounds.height,
        style.radius.max(1) as f32,
        style.passes.max(1),
        frame.presentation_transform,
        copy,
    )
}

fn blur_quad(
    device: &Rc<VulkanDevice>,
    draw: &mut DrawState,
    arena: &mut UniformArena,
    target: &dyn PaintedTarget,
    frame: &RenderFrame<'_>,
    view: vk::ImageView,
    bounds: RectI,
    tex_transform: Mat3,
    mask: &TextureMask,
    damage: &DamageRegion,
    alpha: u8,
) -> Option<QuadDraw> {
    match prepare_sampled(
        device,
        draw,
        arena,
        target,
        frame,
        draw.pipeline(),
        view,
        view,
        [0.0, 0.0],
        crate::color::ColorRepresentation::default().yuv_conversion(false),
        bounds.x,
        bounds.y,
        bounds.width,
        bounds.height,
        tex_transform,
        f32::from(alpha) / 255.0,
        mask,
        damage,
        None,
    ) {
        Ok(quad) => quad,
        Err(_) => {
            log::error!("vulkan skipped blur");
            None
        }
    }
}

fn blur_snapshot_bounds_for_rect(
    target: &dyn PaintedTarget,
    reference: Option<(i32, i32)>,
    rect: RectI,
    style: BlurVisualStyle,
) -> Option<RectI> {
    let (reference_width, reference_height) =
        reference.unwrap_or((target.width(), target.height()));
    let reference_bounds = RectI::new(0, 0, reference_width, reference_height)?;
    let target_bounds = RectI::new(0, 0, target.width(), target.height())?;
    crate::render::padded_blur_rect(rect, style)?
        .intersection(reference_bounds)?
        .intersection(target_bounds)
}

fn blur_snapshot_bounds(
    target: &dyn PaintedTarget,
    reference: Option<(i32, i32)>,
    clip: RootSurfaceClip,
    style: BlurVisualStyle,
) -> Option<RectI> {
    blur_snapshot_bounds_for_rect(target, reference, clip.outer_rect, style)
}

fn effect_scissors(
    target: &dyn PaintedTarget,
    frame: &RenderFrame<'_>,
    bounds: RectI,
) -> Option<Vec<vk::Rect2D>> {
    let output_bounds = RectI::new(0, 0, target.width(), target.height())?;
    let mut clipped = frame.damage.clone();
    clipped.intersect_rect(output_bounds);
    clipped.intersect_rect(bounds);
    if clipped.is_empty() {
        return None;
    }
    let scissors = clipped
        .rects()
        .iter()
        .filter_map(|rect| framebuffer_rect(target.height(), *rect, frame.presentation_transform))
        .filter_map(vulkan_scissor)
        .collect::<Vec<_>>();
    if scissors.is_empty() {
        None
    } else {
        Some(scissors)
    }
}

fn solid_quad<T>(
    device: &Rc<VulkanDevice>,
    draw: &mut DrawState,
    arena: &mut UniformArena,
    pipeline: vk::Pipeline,
    layout: vk::PipelineLayout,
    set_layout: vk::DescriptorSetLayout,
    uniforms: &T,
    scissors: Vec<vk::Rect2D>,
    label: &str,
) -> Option<QuadDraw> {
    let (buffer, offset, range) = match arena.alloc_uniform(draw, uniforms) {
        Ok(alloc) => alloc,
        Err(error) => {
            log::error!("vulkan skipped {label}: {error:?}");
            return None;
        }
    };
    let set = match draw.allocate_set_for(set_layout) {
        Ok(set) => set,
        Err(error) => {
            log::error!("vulkan skipped {label}: {error}");
            return None;
        }
    };
    let info = vk::DescriptorBufferInfo { buffer, offset, range };
    let write = vk::WriteDescriptorSet::default()
        .dst_set(set)
        .dst_binding(0)
        .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
        .buffer_info(std::slice::from_ref(&info));
    unsafe {
        device
            .device
            .update_descriptor_sets(std::slice::from_ref(&write), &[])
    };
    Some(QuadDraw { pipeline, layout, set, scissors })
}

fn begin_output_pass(
    vulkan: &ash::Device,
    command: vk::CommandBuffer,
    draw: &DrawState,
    target: &dyn PaintedTarget,
    clear_rects: &[vk::Rect2D],
    clear_color: [f32; 4],
    cleared: &mut bool,
) {
    begin_pass(
        vulkan,
        command,
        draw,
        target.render_pass(),
        target.framebuffer(),
        target.width(),
        target.height(),
        clear_rects,
        clear_color,
        cleared,
    );
}

fn begin_pass(
    vulkan: &ash::Device,
    command: vk::CommandBuffer,
    draw: &DrawState,
    render_pass: vk::RenderPass,
    framebuffer: vk::Framebuffer,
    width: i32,
    height: i32,
    clear_rects: &[vk::Rect2D],
    clear_color: [f32; 4],
    cleared: &mut bool,
) {
    let begin = vk::RenderPassBeginInfo::default()
        .render_pass(render_pass)
        .framebuffer(framebuffer)
        .render_area(vk::Rect2D {
            offset: vk::Offset2D::default(),
            extent: vk::Extent2D { width: width as u32, height: height as u32 },
        });
    unsafe {
        vulkan.cmd_begin_render_pass(command, &begin, vk::SubpassContents::INLINE);
        if !*cleared {
            if !clear_rects.is_empty() {
                let attachment = vk::ClearAttachment::default()
                    .aspect_mask(vk::ImageAspectFlags::COLOR)
                    .color_attachment(0)
                    .clear_value(vk::ClearValue {
                        color: vk::ClearColorValue { float32: clear_color },
                    });
                let regions: Vec<vk::ClearRect> = clear_rects
                    .iter()
                    .copied()
                    .map(|rect| vk::ClearRect { rect, base_array_layer: 0, layer_count: 1 })
                    .collect();
                vulkan.cmd_clear_attachments(command, std::slice::from_ref(&attachment), &regions);
            }
            *cleared = true;
        }
        let viewport = vk::Viewport {
            x: 0.0,
            y: 0.0,
            width: width as f32,
            height: height as f32,
            min_depth: 0.0,
            max_depth: 1.0,
        };
        vulkan.cmd_set_viewport(command, 0, std::slice::from_ref(&viewport));
        vulkan.cmd_bind_vertex_buffers(command, 0, std::slice::from_ref(&draw.vertices()), &[0]);
    }
}

fn draw_quad(vulkan: &ash::Device, command: vk::CommandBuffer, quad: &QuadDraw) {
    unsafe {
        vulkan.cmd_bind_pipeline(command, vk::PipelineBindPoint::GRAPHICS, quad.pipeline);
        vulkan.cmd_bind_descriptor_sets(
            command,
            vk::PipelineBindPoint::GRAPHICS,
            quad.layout,
            0,
            std::slice::from_ref(&quad.set),
            &[],
        );
        for scissor in &quad.scissors {
            vulkan.cmd_set_scissor(command, 0, std::slice::from_ref(scissor));
            vulkan.cmd_draw(command, 4, 1, 0, 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use {
        super::{
            clear_rects, supersample_pass_damage_and_scissors, surviving_surface_blur_rects,
            PaintedTarget,
        },
        crate::{
            region::{DamageRegion, RectI},
            render::{
                backend::supersample_damage_plan, BlurRegion, BlurVisualStyle, OutputFrameRecipe,
                RenderFrame, RenderSyncMode, SupersampleDamagePlan,
            },
            transform::OutputPresentationTransform,
        },
        ash::vk,
        std::{any::Any, cell::Cell, rc::Rc},
    };

    struct TestTarget {
        width: i32,
        height: i32,
        layout: Cell<vk::ImageLayout>,
    }

    impl TestTarget {
        fn new(width: i32, height: i32) -> Self {
            Self { width, height, layout: Cell::new(vk::ImageLayout::UNDEFINED) }
        }
    }

    impl PaintedTarget for TestTarget {
        fn image(&self) -> vk::Image {
            vk::Image::null()
        }

        fn framebuffer(&self) -> vk::Framebuffer {
            vk::Framebuffer::null()
        }

        fn render_pass(&self) -> vk::RenderPass {
            vk::RenderPass::null()
        }

        fn width(&self) -> i32 {
            self.width
        }

        fn height(&self) -> i32 {
            self.height
        }

        fn layout(&self) -> &Cell<vk::ImageLayout> {
            &self.layout
        }

        fn clear_color(&self) -> [f32; 4] {
            [0.0; 4]
        }

        fn can_readback(&self) -> bool {
            false
        }

        fn external(&self) -> bool {
            false
        }

        fn attachment_format(&self) -> vk::Format {
            vk::Format::B8G8R8A8_UNORM
        }

        fn readback_opaque(&self) -> bool {
            true
        }

        fn keep_alive(&self) -> Rc<dyn Any> {
            Rc::new(())
        }
    }

    #[test]
    fn clear_rects_does_not_full_clear_disjoint_corners_with_full_extents() {
        let target = TestTarget::new(100, 100);
        let mut damage = DamageRegion::new();
        damage.add_rect(RectI::new(0, 0, 10, 10).unwrap());
        damage.add_rect(RectI::new(90, 90, 10, 10).unwrap());
        assert_eq!(damage.extents(), RectI::new(0, 0, 100, 100));

        let rects = clear_rects(&target, &damage, true, OutputPresentationTransform::FlipY);
        assert_eq!(
            rects,
            vec![
                vk::Rect2D {
                    offset: vk::Offset2D { x: 0, y: 0 },
                    extent: vk::Extent2D { width: 10, height: 10 },
                },
                vk::Rect2D {
                    offset: vk::Offset2D { x: 90, y: 90 },
                    extent: vk::Extent2D { width: 10, height: 10 },
                },
            ]
        );
    }

    #[test]
    fn clear_rects_full_clears_when_region_covers_target_or_not_preserving() {
        let target = TestTarget::new(100, 100);
        let full_rect = vk::Rect2D {
            offset: vk::Offset2D::default(),
            extent: vk::Extent2D { width: 100, height: 100 },
        };

        let mut halves = DamageRegion::new();
        halves.add_rect(RectI::new(0, 0, 50, 100).unwrap());
        halves.add_rect(RectI::new(50, 0, 50, 100).unwrap());
        assert_eq!(
            clear_rects(&target, &halves, true, OutputPresentationTransform::FlipY),
            vec![full_rect]
        );

        let partial = DamageRegion::from_rect(RectI::new(0, 0, 10, 10).unwrap());
        assert_eq!(
            clear_rects(&target, &partial, false, OutputPresentationTransform::FlipY),
            vec![full_rect]
        );
    }

    #[test]
    fn surviving_surface_blur_rects_pads_clamps_and_skips_disjoint_damage() {
        let target = TestTarget::new(100, 100);
        let bounds = RectI::new(10, 10, 30, 30).unwrap();
        let region = BlurRegion { bounds, rects: Rc::from([bounds]) };
        let style = BlurVisualStyle { radius: 4, passes: 1 };
        let recipe = OutputFrameRecipe::default();

        let overlapping_damage = DamageRegion::from_rect(bounds);
        let overlapping_frame = RenderFrame {
            recipe: &recipe,
            damage: &overlapping_damage,
            preserve_contents: true,
            presentation_transform: OutputPresentationTransform::FlipY,
            sync_mode: RenderSyncMode::BlockingFinishFallback,
            clear_color: None,
            blur_reference: Some((55, 50)),
            linear_blend: None,
            supersample: None,
            supersample_damage: None,
        };
        let (padded_bounds, surviving) =
            surviving_surface_blur_rects(&target, &overlapping_frame, &region, style)
                .expect("overlapping damage survives");
        assert_eq!(padded_bounds, RectI::new(0, 0, 55, 50).unwrap());
        assert_eq!(surviving.len(), 1);
        assert_eq!(surviving[0].0, bounds);
        assert!(!surviving[0].1.is_empty());

        let disjoint_damage = DamageRegion::from_rect(RectI::new(80, 80, 10, 10).unwrap());
        let disjoint_frame = RenderFrame {
            recipe: &recipe,
            damage: &disjoint_damage,
            preserve_contents: true,
            presentation_transform: OutputPresentationTransform::FlipY,
            sync_mode: RenderSyncMode::BlockingFinishFallback,
            clear_color: None,
            blur_reference: Some((55, 50)),
            linear_blend: None,
            supersample: None,
            supersample_damage: None,
        };
        assert!(surviving_surface_blur_rects(&target, &disjoint_frame, &region, style).is_none());
    }

    #[test]
    fn supersample_pass_damage_and_scissors_uses_partial_regions_and_skips_empty_or_unpreserved() {
        let recipe = OutputFrameRecipe::default();
        let accumulated = DamageRegion::from_rect(RectI::new(100, 100, 40, 40).unwrap());
        let ss_plan = supersample_damage_plan(&accumulated, (400, 200), (250, 125));
        let empty_damage = DamageRegion::new();

        // Preserved partial frame -> scissored horiz and vert steps.
        let partial_frame = RenderFrame {
            recipe: &recipe,
            damage: &empty_damage,
            preserve_contents: true,
            presentation_transform: OutputPresentationTransform::Normal,
            sync_mode: RenderSyncMode::BlockingFinishFallback,
            clear_color: None,
            blur_reference: None,
            linear_blend: None,
            supersample: None,
            supersample_damage: Some(&ss_plan),
        };
        let (scene_dmg, horiz_scissors, vert_scissors, preserve) =
            supersample_pass_damage_and_scissors(&partial_frame, 400, 200, 250, 125).unwrap();
        assert!(preserve);
        assert_eq!(scene_dmg, ss_plan.scene_damage);
        assert_eq!(horiz_scissors.len(), ss_plan.horiz_damage.rects().len());
        assert_eq!(vert_scissors.len(), ss_plan.phys_damage.rects().len());
        assert!(horiz_scissors[0].extent.width < 250);
        assert!(vert_scissors[0].extent.width < 250);
        assert!(vert_scissors[0].extent.height < 125);

        // Empty supersample damage with preserve_contents = true -> empty scissor lists (skip draws).
        let empty_ss = SupersampleDamagePlan {
            phys_damage: DamageRegion::new(),
            horiz_damage: DamageRegion::new(),
            scene_damage: DamageRegion::new(),
        };
        let empty_frame = RenderFrame { supersample_damage: Some(&empty_ss), ..partial_frame };
        let (scene_dmg, horiz_scissors, vert_scissors, preserve) =
            supersample_pass_damage_and_scissors(&empty_frame, 400, 200, 250, 125).unwrap();
        assert!(preserve);
        assert!(scene_dmg.is_empty());
        assert!(horiz_scissors.is_empty());
        assert!(vert_scissors.is_empty());

        // preserve_contents = false -> falls back to full bounds and single fullscreen scissor.
        let unpreserved_frame = RenderFrame {
            preserve_contents: false,
            supersample_damage: Some(&ss_plan),
            ..partial_frame
        };
        let (scene_dmg, horiz_scissors, vert_scissors, preserve) =
            supersample_pass_damage_and_scissors(&unpreserved_frame, 400, 200, 250, 125).unwrap();
        assert!(!preserve);
        assert_eq!(scene_dmg, DamageRegion::from_rect(RectI::new(0, 0, 400, 200).unwrap()));
        assert_eq!(
            horiz_scissors,
            vec![vk::Rect2D {
                offset: vk::Offset2D::default(),
                extent: vk::Extent2D { width: 250, height: 200 },
            }]
        );
        assert_eq!(
            vert_scissors,
            vec![vk::Rect2D {
                offset: vk::Offset2D::default(),
                extent: vk::Extent2D { width: 250, height: 125 },
            }]
        );
    }
}
