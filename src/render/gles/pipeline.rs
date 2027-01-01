use std::{
    cell::RefCell,
    os::fd::{AsRawFd, OwnedFd},
    rc::Rc,
};

use khronos_types::{egl, gl};

use {
    super::{
        context::EglContextHandle,
        import::{gl_chroma_name, gl_texture_binding, GlTexture},
        offscreen::{TextureBufferFormat, TextureFrameBuffer},
        readback::read_flip_y_framebuffer,
        resources::{
            BlurProgram, BlurScratchKey, BlurScratchPyramid, BorderProgram, DownsampleProgram,
            EglFrameBuffer, GlesPrograms, GlesTextureProgramKey, LinearBlendSlot,
            LinearBlendTarget, ShadowProgram, SupersampleTargets, TextureProgram,
        },
        sync::EGL_SYNC_NATIVE_FENCE_ANDROID,
        RenderItemMask,
    },
    crate::{
        drm::{FormatKind, RenderSyncMode},
        region::{DamageRegion, RectI},
        render::{
            shadow_geometry, BlurVisualStyle, DualKawasePlan, EffectElement, FrameElement,
            GpuSupersampleFrame, OutputFrameRecipe, RenderCompletion, RenderDeviceId, RenderFrame,
            RendererError, Texture,
        },
        state::RootSurfaceClip,
        transform::{Mat3, OutputPresentationTransform},
    },
};

const TEXTURE_ATTR_POSITION: gl::Uint = 0;
const TEXTURE_ATTR_TEXCOORD: gl::Uint = 1;

struct TextureDrawRef<'a> {
    texture: &'a dyn Texture,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    tex_transform: Mat3,
    /// `None` means the draw is clipped only by `frame_damage ∩ output_bounds ∩ item_bounds`
    /// (used for synthetic blend-copy, blur, and dim draws with zero `DamageRegion` clone).
    item_damage: Option<&'a DamageRegion>,
    blend: bool,
    dst_out: bool,
    alpha: u8,
    alpha_multiplier: u32,
    color: Option<crate::color::ColorTransform>,
    alpha_mode: u32,
    yuv: Option<crate::color::YuvConversion>,
    mask: crate::render::TextureMask,
}

enum ItemClippedDamage {
    BoundsOnly,
    SingleRect(RectI),
    Multi(DamageRegion),
}

pub(super) struct GlesDraw<'a> {
    pub(super) context: Rc<EglContextHandle>,
    pub(super) programs: &'a GlesPrograms,
    pub(super) device_id: RenderDeviceId,
    pub(super) width: i32,
    pub(super) height: i32,
    /// Decodes effect colors out of this output transfer while drawing into the linear buffer.
    pub(super) linear_blend: Option<crate::color::TransferFunction>,
    pub(super) blur_format: TextureBufferFormat,
    pub(super) skip_effects: bool,
}

impl EglFrameBuffer {
    pub(super) fn blur_format(&self) -> TextureBufferFormat {
        if self.render_buffer.format.kind == FormatKind::Rgb10 {
            TextureBufferFormat::Rgb10A2
        } else {
            TextureBufferFormat::Rgba8
        }
    }

    pub fn clear(&self) {
        unsafe {
            gl::BindFramebuffer(gl::FRAMEBUFFER as _, self.framebuffer_object);
            gl::Viewport(0, 0, self.width, self.height);
            set_output_clear_color();
            gl::Clear(gl::COLOR_BUFFER_BIT as _);
            gl::BlendFunc(gl::ONE as _, gl::ONE_MINUS_SRC_ALPHA as _);
        }
        unsafe {
            gl::Flush();
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn render_target_framebuffer(
    context: &Rc<EglContextHandle>,
    programs: &Rc<GlesPrograms>,
    device_id: RenderDeviceId,
    framebuffer_object: gl::GLuint,
    width: i32,
    height: i32,
    linear_blend_slot: &RefCell<LinearBlendSlot>,
    target_blur_format: TextureBufferFormat,
    default_clear_color: [f32; 4],
    frame: &RenderFrame<'_>,
) -> Result<RenderCompletion, RendererError> {
    if let Some(ss) = frame.supersample {
        return render_supersample_framebuffer(
            context,
            programs,
            device_id,
            framebuffer_object,
            width,
            height,
            default_clear_color,
            frame,
            ss,
        );
    }

    let Some(target_bounds) = RectI::new(0, 0, width, height) else {
        return Err(RendererError::RenderFailed);
    };
    let effective_damage =
        crate::render::effective_frame_damage(frame.damage, target_bounds, frame.preserve_contents);
    clear_target_damage(
        framebuffer_object,
        width,
        height,
        target_bounds,
        &effective_damage,
        frame.preserve_contents,
        frame.presentation_transform,
        frame.clear_color.unwrap_or(default_clear_color),
    );

    if frame.recipe.is_empty() {
        return finish_render(context, frame.sync_mode);
    }

    let projection = crate::transform::output_projection(
        width as f32,
        height as f32,
        frame.presentation_transform,
    );
    if let Some(output_tf) = frame.linear_blend {
        if render_linear_blend(
            context,
            programs,
            device_id,
            linear_blend_slot,
            framebuffer_object,
            width,
            height,
            frame.recipe,
            projection,
            &effective_damage,
            frame.presentation_transform,
            output_tf,
            frame.blur_reference,
            target_blur_format,
        ) {
            return finish_render(context, frame.sync_mode);
        }
    }

    let (ref_w, ref_h) = frame.blur_reference.unwrap_or((width, height));
    let draw = GlesDraw {
        context: Rc::clone(context),
        programs,
        device_id,
        width: ref_w,
        height: ref_h,
        linear_blend: None,
        blur_format: target_blur_format,
        skip_effects: false,
    };
    draw.render_frame_elements_to_target(
        framebuffer_object,
        width,
        height,
        &frame.recipe.elements,
        projection,
        &effective_damage,
        frame.presentation_transform,
    );

    finish_render(context, frame.sync_mode)
}

#[allow(clippy::too_many_arguments)]
fn render_supersample_framebuffer(
    context: &Rc<EglContextHandle>,
    programs: &Rc<GlesPrograms>,
    device_id: RenderDeviceId,
    framebuffer_object: gl::GLuint,
    width: i32,
    height: i32,
    default_clear_color: [f32; 4],
    frame: &RenderFrame<'_>,
    ss: GpuSupersampleFrame,
) -> Result<RenderCompletion, RendererError> {
    let Some(phys_bounds) = RectI::new(0, 0, width, height) else {
        return Err(RendererError::RenderFailed);
    };
    let Some(full_bounds) = RectI::new(0, 0, ss.render_width, ss.render_height) else {
        return Err(RendererError::RenderFailed);
    };
    let Some(horiz_bounds) = RectI::new(0, 0, width, ss.render_height) else {
        return Err(RendererError::RenderFailed);
    };

    let dst_tf_id = crate::render::color_pipeline::shader_tf(ss.output_tf);
    let h_program = downsample_program(programs, 0).map_err(|error| {
        log::error!("downsample H shader is unavailable: {error}");
        RendererError::RenderFailed
    })?;
    let v_program = downsample_program(programs, dst_tf_id).map_err(|error| {
        log::error!("downsample V shader is unavailable: {error}");
        RendererError::RenderFailed
    })?;
    let Some(((full_fbo, full_tex), (horiz_fbo, horiz_tex))) =
        acquire_supersample_targets(context, programs, ss.render_width, ss.render_height, width)
    else {
        log::error!(
            "supersample FP16 targets unavailable ({}x{} -> {}x{})",
            ss.render_width,
            ss.render_height,
            width,
            height
        );
        return Err(RendererError::RenderFailed);
    };

    let full_scene_damage;
    let full_horiz_damage;
    let full_phys_damage;
    let (scene_damage, horiz_damage, phys_damage, partial) =
        if let Some(ss_damage) = frame.supersample_damage.filter(|_| frame.preserve_contents) {
            (&ss_damage.scene_damage, &ss_damage.horiz_damage, &ss_damage.phys_damage, true)
        } else {
            full_scene_damage = DamageRegion::from_rect(full_bounds);
            full_horiz_damage = DamageRegion::from_rect(horiz_bounds);
            full_phys_damage = DamageRegion::from_rect(phys_bounds);
            (&full_scene_damage, &full_horiz_damage, &full_phys_damage, false)
        };
    let projection = crate::transform::output_projection(
        ss.render_width as f32,
        ss.render_height as f32,
        frame.presentation_transform,
    );
    let [r, g, b, a] = frame.clear_color.unwrap_or(default_clear_color);
    let linear_clear = [
        ss.output_tf.decode(f64::from(r)) as f32,
        ss.output_tf.decode(f64::from(g)) as f32,
        ss.output_tf.decode(f64::from(b)) as f32,
        a,
    ];
    clear_target_damage(
        full_fbo,
        ss.render_width,
        ss.render_height,
        full_bounds,
        scene_damage,
        partial,
        frame.presentation_transform,
        linear_clear,
    );

    let (ref_w, ref_h) = frame
        .blur_reference
        .unwrap_or((ss.render_width, ss.render_height));
    let draw = GlesDraw {
        context: Rc::clone(context),
        programs,
        device_id,
        width: ref_w,
        height: ref_h,
        linear_blend: Some(ss.output_tf),
        blur_format: TextureBufferFormat::Rgba16f,
        skip_effects: false,
    };
    if !frame.recipe.is_empty() && !scene_damage.is_empty() {
        draw.render_frame_elements_to_target(
            full_fbo,
            ss.render_width,
            ss.render_height,
            &frame.recipe.elements,
            projection,
            scene_damage,
            frame.presentation_transform,
        );
    }

    let filter_id = downsample_filter_id(ss.filter);
    draw_downsample_pass(
        horiz_fbo,
        full_tex,
        h_program,
        ss.render_width,
        ss.render_height,
        width,
        ss.render_height,
        [1.0, 0.0],
        filter_id,
        false,
        0.0,
        1.0,
        partial.then_some(horiz_damage),
        frame.presentation_transform,
    );

    let encode_xform = crate::render::blend::encode_from_linear(ss.output_tf);
    let color_u = crate::render::color_pipeline::color_uniforms(Some(&encode_xform));
    draw_downsample_pass(
        framebuffer_object,
        horiz_tex,
        v_program,
        width,
        ss.render_height,
        width,
        height,
        [0.0, 1.0],
        filter_id,
        true,
        color_u.dst_bt1886_lb_over_lw,
        color_u.dst_power_exponent,
        partial.then_some(phys_damage),
        frame.presentation_transform,
    );

    finish_render(context, frame.sync_mode)
}

fn acquire_supersample_targets(
    context: &Rc<EglContextHandle>,
    programs: &GlesPrograms,
    src_width: i32,
    src_height: i32,
    dst_width: i32,
) -> Option<((gl::GLuint, gl::GLuint), (gl::GLuint, gl::GLuint))> {
    let mut slot = programs.supersample_targets.borrow_mut();
    let matches = slot.as_ref().is_some_and(|targets| {
        targets.full.width == src_width
            && targets.full.height == src_height
            && targets.horiz.width == dst_width
            && targets.horiz.height == src_height
    });
    if !matches {
        *slot = None;
        let full = LinearBlendTarget::new(Rc::clone(context), src_width, src_height)?;
        let horiz = LinearBlendTarget::new(Rc::clone(context), dst_width, src_height)?;
        *slot = Some(SupersampleTargets { full, horiz });
    }
    let targets = slot.as_ref()?;
    Some((
        (targets.full.framebuffer_object, targets.full.texture),
        (targets.horiz.framebuffer_object, targets.horiz.texture),
    ))
}

fn downsample_program(
    programs: &GlesPrograms,
    dst_tf_id: u32,
) -> Result<DownsampleProgram, String> {
    if let Some(cached) = programs.downsample_programs.borrow().get(&dst_tf_id) {
        return cached.clone();
    }
    let compiled = create_downsample_program(dst_tf_id);
    programs
        .downsample_programs
        .borrow_mut()
        .insert(dst_tf_id, compiled.clone());
    compiled
}

fn downsample_filter_id(filter: crate::config::SupersampleFilter) -> gl::GLint {
    match filter {
        crate::config::SupersampleFilter::Catmull => 0,
        crate::config::SupersampleFilter::Lanczos2 => 1,
        crate::config::SupersampleFilter::Mitchell => 2,
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_downsample_pass(
    target_fbo: gl::GLuint,
    src_tex: gl::GLuint,
    program: DownsampleProgram,
    src_width: i32,
    src_height: i32,
    dst_width: i32,
    dst_height: i32,
    axis: [f32; 2],
    filter_id: gl::GLint,
    encode_tf: bool,
    dst_bt1886_lb_over_lw: f32,
    dst_power_exponent: f32,
    damage: Option<&DamageRegion>,
    presentation_transform: OutputPresentationTransform,
) {
    let quad: [f32; 8] = [0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 1.0, 1.0];
    let stride = (2 * std::mem::size_of::<f32>()) as i32;
    unsafe {
        gl::BindFramebuffer(gl::FRAMEBUFFER as _, target_fbo);
        gl::Disable(gl::BLEND as _);
        gl::Viewport(0, 0, dst_width, dst_height);
        gl::UseProgram(program.program);
        gl::ActiveTexture(gl::TEXTURE0 as _);
        gl::BindTexture(gl::TEXTURE_2D as _, src_tex);
        gl::Uniform1i(program.tex_location, 0);
        gl::Uniform2f(program.src_size_location, src_width as f32, src_height as f32);
        gl::Uniform2f(program.dst_size_location, dst_width as f32, dst_height as f32);
        gl::Uniform2f(program.axis_location, axis[0], axis[1]);
        gl::Uniform1i(program.filter_location, filter_id);
        gl::Uniform1i(program.encode_tf_location, i32::from(encode_tf));
        if encode_tf {
            gl::Uniform1f(program.dst_bt1886_lb_over_lw, dst_bt1886_lb_over_lw);
            gl::Uniform1f(program.dst_power_exponent, dst_power_exponent);
        }
        gl::EnableVertexAttribArray(program.position_location);
        gl::VertexAttribPointer(
            program.position_location,
            2,
            gl::FLOAT as _,
            0,
            stride,
            quad.as_ptr().cast(),
        );
        if let Some(dmg) = damage {
            gl::Enable(gl::SCISSOR_TEST as _);
            for rect in dmg.rects() {
                if let Some(fb_rect) =
                    framebuffer_rect_for_target(dst_height, *rect, presentation_transform)
                {
                    gl::Scissor(fb_rect.x, fb_rect.y, fb_rect.width, fb_rect.height);
                    gl::DrawArrays(gl::TRIANGLE_STRIP as _, 0, 4);
                }
            }
            gl::Disable(gl::SCISSOR_TEST as _);
        } else {
            gl::Disable(gl::SCISSOR_TEST as _);
            gl::DrawArrays(gl::TRIANGLE_STRIP as _, 0, 4);
        }
        gl::BindTexture(gl::TEXTURE_2D as _, 0);
        gl::DisableVertexAttribArray(program.position_location);
        gl::UseProgram(0);
    }
}

#[allow(clippy::too_many_arguments)]
fn clear_target_damage(
    framebuffer_object: gl::GLuint,
    width: i32,
    height: i32,
    target_bounds: RectI,
    effective_damage: &DamageRegion,
    preserve_contents: bool,
    output_transform: OutputPresentationTransform,
    clear_color: [f32; 4],
) {
    unsafe {
        gl::BindFramebuffer(gl::FRAMEBUFFER as _, framebuffer_object);
        gl::Viewport(0, 0, width, height);
        let [red, green, blue, alpha] = clear_color;
        gl::ClearColor(red, green, blue, alpha);
        gl::BlendFunc(gl::ONE as _, gl::ONE_MINUS_SRC_ALPHA as _);
    }

    if crate::render::should_full_clear(effective_damage, target_bounds, preserve_contents) {
        unsafe {
            gl::Disable(gl::SCISSOR_TEST as _);
            gl::Clear(gl::COLOR_BUFFER_BIT as _);
            gl::Flush();
        }
        return;
    }

    unsafe {
        gl::Enable(gl::SCISSOR_TEST as _);
        for rect in effective_damage.rects() {
            gl::Scissor(
                rect.x,
                scissor_y(height, *rect, output_transform),
                rect.width,
                rect.height,
            );
            gl::Clear(gl::COLOR_BUFFER_BIT as _);
        }
        gl::Disable(gl::SCISSOR_TEST as _);
        gl::Flush();
    }
}

fn finish_render(
    context: &EglContextHandle,
    render_sync_mode: RenderSyncMode,
) -> Result<RenderCompletion, RendererError> {
    match render_sync_mode {
        RenderSyncMode::ExplicitInFence => match export_native_render_fence(context) {
            Ok(in_fence_fd) => {
                if crate::logger::ENABLE_NOISY_LOG {
                    log::debug!(
                        "egl finish_render: exported explicit render fence fd={}",
                        in_fence_fd.as_raw_fd()
                    );
                }
                Ok(RenderCompletion::explicit(in_fence_fd))
            }
            Err(error) => {
                if context.note_egl_error(&error) {
                    return Err(RendererError::DeviceLost);
                }
                log::warn!(
                    "egl finish_render: explicit fence export failed, falling back to glFinish: {:?}",
                    error
                );
                unsafe { gl::Finish() };
                Ok(RenderCompletion::blocking_fallback())
            }
        },
        RenderSyncMode::BlockingFinishFallback => {
            unsafe { gl::Finish() };
            Ok(RenderCompletion::blocking_fallback())
        }
    }
}

fn export_native_render_fence(context: &EglContextHandle) -> Result<OwnedFd, egl::Error> {
    let sync = context.egl.create_sync_khr(
        context.display,
        EGL_SYNC_NATIVE_FENCE_ANDROID,
        &[egl::NONE],
    )?;
    unsafe { gl::Flush() };
    let fence_fd = context
        .egl
        .dup_native_fence_fd_android(context.display, sync);
    let destroy_result = context.egl.destroy_sync_khr(context.display, sync);
    if let Err(destroy_error) = destroy_result {
        if context.note_egl_error(&destroy_error) {
            if let Err(dup_error) = &fence_fd {
                context.note_egl_error(dup_error);
            }
            return Err(destroy_error);
        }
        log::warn!("egl destroy_sync_khr failed after fence export: {:?}", destroy_error);
    }
    fence_fd
}

/// Draw translucent pixels into an FP16 linear buffer, then encode them onto
/// `framebuffer`. Returns false when the intermediate is unused or cannot be
/// created, so the caller draws the frame in the output encoding instead.
#[allow(clippy::too_many_arguments)]
pub(super) fn render_linear_blend(
    context: &Rc<EglContextHandle>,
    programs: &GlesPrograms,
    device_id: RenderDeviceId,
    blend_slot: &std::cell::RefCell<LinearBlendSlot>,
    framebuffer: gl::GLuint,
    width: i32,
    height: i32,
    recipe: &OutputFrameRecipe,
    projection: Mat3,
    damage: &DamageRegion,
    output_transform: OutputPresentationTransform,
    output_tf: crate::color::TransferFunction,
    blur_reference: Option<(i32, i32)>,
    target_blur_format: TextureBufferFormat,
) -> bool {
    let Some(bounds) = RectI::new(0, 0, width, height) else {
        return false;
    };
    let regions = crate::render::blend::create_regions(&recipe.elements, bounds, true);
    let blend_damage = crate::render::blend::intersect_damage(&regions.blend, damage);
    if blend_damage.is_empty() {
        return false;
    }
    let Some((blend_fbo, blend_texture)) = linear_blend_target(context, blend_slot, width, height)
    else {
        return false;
    };
    let (ref_width, ref_height) = blur_reference.unwrap_or((width, height));
    let draw = |linear_blend, blur_format, skip_effects| GlesDraw {
        context: Rc::clone(context),
        programs,
        device_id,
        width: ref_width,
        height: ref_height,
        linear_blend,
        blur_format,
        skip_effects,
    };
    unsafe {
        gl::BindFramebuffer(gl::FRAMEBUFFER as _, blend_fbo);
        gl::Viewport(0, 0, width, height);
        gl::ClearColor(0.0, 0.0, 0.0, 0.0);
        gl::Enable(gl::SCISSOR_TEST as _);
        for rect in blend_damage.rects() {
            gl::Scissor(
                rect.x,
                scissor_y(height, *rect, output_transform),
                rect.width,
                rect.height,
            );
            gl::Clear(gl::COLOR_BUFFER_BIT as _);
        }
        gl::Disable(gl::SCISSOR_TEST as _);
    }
    draw(Some(output_tf), TextureBufferFormat::Rgba16f, false).render_frame_elements_to_target(
        blend_fbo,
        width,
        height,
        &recipe.elements,
        projection,
        &blend_damage,
        output_transform,
    );
    let direct = crate::render::blend::intersect_damage(&regions.direct, damage);
    if !direct.is_empty() {
        draw(None, target_blur_format, true).render_frame_elements_to_target(
            framebuffer,
            width,
            height,
            &recipe.elements,
            projection,
            &direct,
            output_transform,
        );
    }
    let copy_draw = draw(None, target_blur_format, false);
    let copy_texture = copy_draw.borrowed_texture(blend_texture);
    let copy = TextureDrawRef {
        texture: &copy_texture,
        x: 0,
        y: 0,
        width,
        height,
        tex_transform: Mat3::identity(),
        item_damage: None,
        blend: true,
        dst_out: false,
        alpha: u8::MAX,
        alpha_multiplier: u32::MAX,
        color: Some(crate::render::blend::encode_from_linear(output_tf)),
        alpha_mode: 0,
        yuv: None,
        mask: RenderItemMask::None,
    };
    copy_draw.render_texture_draw_items(
        framebuffer,
        width,
        height,
        std::iter::once(copy),
        projection,
        &blend_damage,
        output_transform,
    );
    true
}

fn linear_blend_target(
    context: &Rc<EglContextHandle>,
    blend_slot: &std::cell::RefCell<LinearBlendSlot>,
    width: i32,
    height: i32,
) -> Option<(gl::GLuint, gl::GLuint)> {
    let mut slot = blend_slot.borrow_mut();
    match &*slot {
        LinearBlendSlot::Ready(target) if target.width == width && target.height == height => {
            return Some((target.framebuffer_object, target.texture));
        }
        LinearBlendSlot::Unavailable { width: w, height: h } if *w == width && *h == height => {
            return None;
        }
        _ => {}
    }
    match LinearBlendTarget::new(Rc::clone(context), width, height) {
        Some(target) => {
            let ids = (target.framebuffer_object, target.texture);
            *slot = LinearBlendSlot::Ready(target);
            Some(ids)
        }
        None => {
            log::warn!("FP16 blend buffer is unavailable; blending in the output encoding");
            *slot = LinearBlendSlot::Unavailable { width, height };
            None
        }
    }
}

impl GlesDraw<'_> {
    fn texture_program(&self) -> Result<TextureProgram, String> {
        self.texture_program_for(
            crate::render::color_pipeline::TexturePipelineKey::identity(),
            false,
        )
    }

    fn texture_program_for(
        &self,
        key: crate::render::color_pipeline::TexturePipelineKey,
        external: bool,
    ) -> Result<TextureProgram, String> {
        if !key.is_admitted() {
            return Err("texture pipeline key is outside the finite color space".to_string());
        }
        if external && key.yuv_mode != crate::render::color_pipeline::YUV_NONE {
            return Err("external textures cannot use multi-plane YUV sampling".to_string());
        }
        let cache_key = GlesTextureProgramKey { pipeline: key, external };
        if let Some(cached) = self.programs.texture.borrow().get(&cache_key) {
            return cached.clone();
        }
        let compiled = create_texture_program_from(
            &crate::render::color_pipeline::gles_fragment_source_for(key, external),
        );
        self.programs
            .texture
            .borrow_mut()
            .insert(cache_key, compiled.clone());
        compiled
    }

    fn blur_down_program(&self) -> Result<BlurProgram, String> {
        if let Some(cached) = self.programs.blur_down.borrow().as_ref() {
            return cached.clone();
        }
        let compiled =
            create_blur_program(include_str!("../../shaders/blur_down.frag"), "blur_down program");
        *self.programs.blur_down.borrow_mut() = Some(compiled.clone());
        compiled
    }

    fn blur_up_program(&self) -> Result<BlurProgram, String> {
        if let Some(cached) = self.programs.blur_up.borrow().as_ref() {
            return cached.clone();
        }
        let compiled =
            create_blur_program(include_str!("../../shaders/blur_up.frag"), "blur_up program");
        *self.programs.blur_up.borrow_mut() = Some(compiled.clone());
        compiled
    }

    fn border_program(&self) -> Result<BorderProgram, String> {
        if let Some(cached) = self.programs.border.borrow().as_ref() {
            return cached.clone();
        }
        let compiled = create_border_program();
        *self.programs.border.borrow_mut() = Some(compiled.clone());
        compiled
    }

    fn shadow_program(&self) -> Result<ShadowProgram, String> {
        if let Some(cached) = self.programs.shadow.borrow().as_ref() {
            return cached.clone();
        }
        let compiled = create_shadow_program();
        *self.programs.shadow.borrow_mut() = Some(compiled.clone());
        compiled
    }

    fn dim_texture(&self) -> Option<Rc<dyn Texture>> {
        if let Some(texture) = self.programs.dim.borrow().as_ref() {
            return Some(Rc::clone(texture) as Rc<dyn Texture>);
        }
        let texture = GlTexture::from_rgba(
            &[0, 0, 0, u8::MAX],
            1,
            1,
            self.device_id,
            Rc::clone(&self.context),
        )
        .ok()
        .map(Rc::new)?;
        *self.programs.dim.borrow_mut() = Some(Rc::clone(&texture));
        Some(texture)
    }

    fn borrowed_texture(&self, name: gl::Uint) -> GlTexture {
        GlTexture {
            context: None,
            image: None,
            texture: name,
            target: gl::TEXTURE_2D as _,
            delete_on_drop: false,
            device_id: self.device_id,
            samples_as_opaque: false,
            chroma: None,
            yuv_mode: 0,
            yuv_size: [0.0, 0.0],
        }
    }

    fn render_texture_draw_items<'b>(
        &self,
        framebuffer_object: gl::GLuint,
        target_width: i32,
        target_height: i32,
        items: impl IntoIterator<Item = TextureDrawRef<'b>>,
        projection: Mat3,
        damage: &DamageRegion,
        output_transform: OutputPresentationTransform,
    ) {
        let Some(output_bounds) = RectI::new(0, 0, target_width, target_height) else {
            return;
        };
        let mut items = items.into_iter().peekable();
        if items.peek().is_none() {
            return;
        }
        let identity = match self.texture_program() {
            Ok(program) => program,
            Err(error) => {
                log::error!("texture shader is unavailable: {error}");
                return;
            }
        };
        let vertices: [f32; 16] =
            [0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 1.0, 0.0, 0.0, 1.0, 0.0, 1.0, 1.0, 1.0, 1.0, 1.0];
        let stride = (4 * std::mem::size_of::<f32>()) as i32;

        unsafe {
            gl::BindFramebuffer(gl::FRAMEBUFFER as _, framebuffer_object);
            gl::Viewport(0, 0, target_width, target_height);
            gl::UseProgram(identity.program);
            gl::BlendFunc(gl::ONE as _, gl::ONE_MINUS_SRC_ALPHA as _);
            gl::Uniform1i(identity.sampler_location, 0);
            gl::ActiveTexture(gl::TEXTURE0 as _);
            gl::EnableVertexAttribArray(TEXTURE_ATTR_POSITION);
            gl::EnableVertexAttribArray(TEXTURE_ATTR_TEXCOORD);
        }
        let mut bound_external = false;
        let mut current_dst_out = false;

        for item in items {
            let Some(item_bounds) = RectI::new(item.x, item.y, item.width, item.height) else {
                continue;
            };
            let clipped_damage = match item.item_damage {
                None => {
                    if !damage.rects().iter().any(|r| {
                        r.intersection(output_bounds)
                            .and_then(|r| r.intersection(item_bounds))
                            .is_some()
                    }) {
                        continue;
                    }
                    ItemClippedDamage::BoundsOnly
                }
                Some(d) if d.is_empty() => continue,
                Some(d) if d.rects().len() == 1 => {
                    let item_rect = d.rects()[0];
                    if !damage.rects().iter().any(|r| {
                        r.intersection(output_bounds)
                            .and_then(|r| r.intersection(item_bounds))
                            .and_then(|r| r.intersection(item_rect))
                            .is_some()
                    }) {
                        continue;
                    }
                    ItemClippedDamage::SingleRect(item_rect)
                }
                Some(d) => {
                    let clipped = crate::render::clipped_element_damage(
                        damage,
                        Some(output_bounds),
                        item_bounds,
                        d,
                    );
                    if clipped.is_empty() {
                        continue;
                    }
                    ItemClippedDamage::Multi(clipped)
                }
            };
            let Some((texture_target, texture_name)) =
                gl_texture_binding(item.texture, self.device_id)
            else {
                continue;
            };
            let is_external = texture_target == gl::TEXTURE_EXTERNAL_OES as gl::Enum;
            let mut key = crate::render::color_pipeline::TexturePipelineKey::from_color(
                item.color.as_ref(),
                true,
            );
            key.yuv_mode = item.texture.yuv_mode();
            if !item.texture.samples_as_opaque() {
                key.alpha_mode = item.alpha_mode;
            }
            let program = if !is_external && key.selects_current_shader() {
                identity
            } else {
                match self.texture_program_for(key, is_external) {
                    Ok(program) => program,
                    Err(error) => {
                        log::error!("color texture shader is unavailable: {error}");
                        continue;
                    }
                }
            };
            let transform = crate::transform::project_box(
                item.x as f32,
                item.y as f32,
                item.width as f32,
                item.height as f32,
                projection,
            )
            .to_gl_array();
            let tex_transform = item.tex_transform.to_gl_array();
            unsafe {
                // A rounded mask fades its edge pixels, so even an opaque texture blends.
                if item.blend
                    || item.alpha < u8::MAX
                    || item.alpha_multiplier < u32::MAX
                    || !matches!(item.mask, RenderItemMask::None)
                    || item.dst_out
                {
                    gl::Enable(gl::BLEND as _);
                } else {
                    gl::Disable(gl::BLEND as _);
                }
                if item.dst_out != current_dst_out {
                    if item.dst_out {
                        gl::BlendFunc(gl::ZERO as _, gl::ONE_MINUS_SRC_ALPHA as _);
                    } else {
                        gl::BlendFunc(gl::ONE as _, gl::ONE_MINUS_SRC_ALPHA as _);
                    }
                    current_dst_out = item.dst_out;
                }
                gl::BindTexture(texture_target, texture_name);
                bound_external |= is_external;
                if key.yuv_mode != 0 {
                    let Some(chroma) = gl_chroma_name(item.texture, self.device_id) else {
                        log::error!("yuv texture is missing its chroma plane");
                        continue;
                    };
                    gl::ActiveTexture(gl::TEXTURE1 as _);
                    gl::BindTexture(gl::TEXTURE_2D as _, chroma);
                    gl::ActiveTexture(gl::TEXTURE0 as _);
                }
                if program.program != identity.program {
                    gl::UseProgram(program.program);
                    gl::Uniform1i(program.sampler_location, 0);
                    if !key.selects_current_shader() {
                        let color =
                            crate::render::color_pipeline::color_uniforms(item.color.as_ref());
                        gl::Uniform4fv(program.color_matrix_0, 1, color.matrix[0].as_ptr());
                        gl::Uniform4fv(program.color_matrix_1, 1, color.matrix[1].as_ptr());
                        gl::Uniform4fv(program.color_matrix_2, 1, color.matrix[2].as_ptr());
                        gl::Uniform1f(program.src_bt1886_lb_over_lw, color.src_bt1886_lb_over_lw);
                        gl::Uniform1f(program.dst_bt1886_lb_over_lw, color.dst_bt1886_lb_over_lw);
                        gl::Uniform1f(program.src_power_exponent, color.src_power_exponent);
                        gl::Uniform1f(program.dst_power_exponent, color.dst_power_exponent);
                        if key.yuv_mode != 0 {
                            let size = item.texture.yuv_size();
                            let yuv = if let Some(yuv) = item.yuv {
                                yuv
                            } else {
                                crate::color::ColorRepresentation::default().yuv_conversion(
                                    key.yuv_mode
                                        == crate::render::color_pipeline::YUV_BT709_LIMITED_10,
                                )
                            };
                            gl::Uniform1i(program.uv_sampler_location, 1);
                            gl::Uniform2f(program.yuv_size_location, size[0], size[1]);
                            gl::Uniform2f(program.yuv_site_location, yuv.site[0], yuv.site[1]);
                            gl::Uniform4fv(program.yuv_row0, 1, yuv.rows[0].as_ptr());
                            gl::Uniform4fv(program.yuv_row1, 1, yuv.rows[1].as_ptr());
                            gl::Uniform4fv(program.yuv_row2, 1, yuv.rows[2].as_ptr());
                        }
                        gl::Uniform1f(program.tonemap_max, color.tonemap_max);
                        gl::Uniform1f(program.tonemap_dst_max, color.tonemap_dst_max);
                        gl::Uniform1f(program.tonemap_dst_peak, color.tonemap_dst_peak);
                        gl::Uniform1f(program.tonemap_dst_min, color.tonemap_dst_min);
                        gl::Uniform1f(program.tonemap_dst_ref, color.tonemap_dst_ref);
                        gl::Uniform4fv(
                            program.tonemap_to_lms_0,
                            1,
                            color.tonemap_to_lms[0].as_ptr(),
                        );
                        gl::Uniform4fv(
                            program.tonemap_to_lms_1,
                            1,
                            color.tonemap_to_lms[1].as_ptr(),
                        );
                        gl::Uniform4fv(
                            program.tonemap_to_lms_2,
                            1,
                            color.tonemap_to_lms[2].as_ptr(),
                        );
                        gl::Uniform4fv(
                            program.tonemap_from_lms_0,
                            1,
                            color.tonemap_from_lms[0].as_ptr(),
                        );
                        gl::Uniform4fv(
                            program.tonemap_from_lms_1,
                            1,
                            color.tonemap_from_lms[1].as_ptr(),
                        );
                        gl::Uniform4fv(
                            program.tonemap_from_lms_2,
                            1,
                            color.tonemap_from_lms[2].as_ptr(),
                        );
                    }
                }
                gl::UniformMatrix3fv(program.transform_location, 1, 0, transform.as_ptr());
                gl::UniformMatrix3fv(program.tex_transform_location, 1, 0, tex_transform.as_ptr());
                gl::Uniform2f(program.item_size_location, item.width as f32, item.height as f32);
                gl::Uniform1f(
                    program.alpha_location,
                    crate::render::effective_alpha(item.alpha, item.alpha_multiplier),
                );
                gl::Uniform1i(
                    program.opaque_sample_location,
                    i32::from(item.texture.samples_as_opaque()),
                );
                match &item.mask {
                    RenderItemMask::None => {
                        gl::Uniform1i(program.clip_mode_location, 0);
                    }
                    RenderItemMask::RoundedClipUnderBorder { clip } => {
                        gl::Uniform1i(program.clip_mode_location, 4);
                        gl::Uniform4f(
                            program.clip_outer_rect_location,
                            clip.outer_rect.x as f32,
                            clip.outer_rect.y as f32,
                            clip.outer_rect.width as f32,
                            clip.outer_rect.height as f32,
                        );
                        gl::Uniform4f(program.clip_inner_rect_location, 0.0, 0.0, 0.0, 0.0);
                        gl::Uniform1f(
                            program.outer_corner_radius_location,
                            clip.corner_radius.max(0) as f32,
                        );
                        gl::Uniform1f(
                            program.outer_rounding_power_location,
                            clip.rounding_power.get().max(0.0001),
                        );
                        gl::Uniform1f(program.inner_corner_radius_location, 0.0);
                        gl::Uniform1f(program.inner_rounding_power_location, 0.0001);
                    }
                    RenderItemMask::RoundedClip { clip } => {
                        gl::Uniform1i(program.clip_mode_location, 1);
                        gl::Uniform4f(
                            program.clip_outer_rect_location,
                            clip.outer_rect.x as f32,
                            clip.outer_rect.y as f32,
                            clip.outer_rect.width as f32,
                            clip.outer_rect.height as f32,
                        );
                        gl::Uniform4f(program.clip_inner_rect_location, 0.0, 0.0, 0.0, 0.0);
                        gl::Uniform1f(
                            program.outer_corner_radius_location,
                            clip.corner_radius.max(0) as f32,
                        );
                        gl::Uniform1f(
                            program.outer_rounding_power_location,
                            clip.rounding_power.get().max(0.0001),
                        );
                        gl::Uniform1f(program.inner_corner_radius_location, 0.0);
                        gl::Uniform1f(program.inner_rounding_power_location, 0.0001);
                    }
                    // Corner-only rounding: pixels outside the window box are kept, so
                    // client-drawn CSD shadows survive.
                    RenderItemMask::CornerRoundedClip { clip } => {
                        gl::Uniform1i(program.clip_mode_location, 3);
                        gl::Uniform4f(
                            program.clip_outer_rect_location,
                            clip.outer_rect.x as f32,
                            clip.outer_rect.y as f32,
                            clip.outer_rect.width as f32,
                            clip.outer_rect.height as f32,
                        );
                        gl::Uniform4f(program.clip_inner_rect_location, 0.0, 0.0, 0.0, 0.0);
                        gl::Uniform1f(
                            program.outer_corner_radius_location,
                            clip.corner_radius.max(0) as f32,
                        );
                        gl::Uniform1f(
                            program.outer_rounding_power_location,
                            clip.rounding_power.get().max(0.0001),
                        );
                        gl::Uniform1f(program.inner_corner_radius_location, 0.0);
                        gl::Uniform1f(program.inner_rounding_power_location, 0.0001);
                    }
                    RenderItemMask::FrameRing { ring } => {
                        gl::Uniform1i(program.clip_mode_location, 2);
                        gl::Uniform4f(
                            program.clip_outer_rect_location,
                            ring.outer.outer_rect.x as f32,
                            ring.outer.outer_rect.y as f32,
                            ring.outer.outer_rect.width as f32,
                            ring.outer.outer_rect.height as f32,
                        );
                        gl::Uniform4f(
                            program.clip_inner_rect_location,
                            ring.inner.outer_rect.x as f32,
                            ring.inner.outer_rect.y as f32,
                            ring.inner.outer_rect.width as f32,
                            ring.inner.outer_rect.height as f32,
                        );
                        gl::Uniform1f(
                            program.outer_corner_radius_location,
                            ring.outer.corner_radius.max(0) as f32,
                        );
                        gl::Uniform1f(
                            program.outer_rounding_power_location,
                            ring.outer.rounding_power.get().max(0.0001),
                        );
                        gl::Uniform1f(
                            program.inner_corner_radius_location,
                            ring.inner.corner_radius.max(0) as f32,
                        );
                        gl::Uniform1f(
                            program.inner_rounding_power_location,
                            ring.inner.rounding_power.get().max(0.0001),
                        );
                    }
                }
                gl::VertexAttribPointer(
                    TEXTURE_ATTR_POSITION,
                    2,
                    gl::FLOAT as _,
                    0,
                    stride,
                    vertices.as_ptr().cast(),
                );
                gl::VertexAttribPointer(
                    TEXTURE_ATTR_TEXCOORD,
                    2,
                    gl::FLOAT as _,
                    0,
                    stride,
                    vertices.as_ptr().add(2).cast(),
                );
                gl::Enable(gl::SCISSOR_TEST as _);
                let draw_rect = |rect: RectI| {
                    gl::Scissor(
                        rect.x,
                        scissor_y(target_height, rect, output_transform),
                        rect.width,
                        rect.height,
                    );
                    gl::DrawArrays(gl::TRIANGLE_STRIP as _, 0, 4);
                };
                match &clipped_damage {
                    ItemClippedDamage::BoundsOnly => {
                        for rect in damage.rects().iter().filter_map(|r| {
                            r.intersection(output_bounds)?.intersection(item_bounds)
                        }) {
                            draw_rect(rect);
                        }
                    }
                    ItemClippedDamage::SingleRect(item_rect) => {
                        for rect in damage.rects().iter().filter_map(|r| {
                            r.intersection(output_bounds)?
                                .intersection(item_bounds)?
                                .intersection(*item_rect)
                        }) {
                            draw_rect(rect);
                        }
                    }
                    ItemClippedDamage::Multi(clipped) => {
                        for rect in clipped.rects() {
                            draw_rect(*rect);
                        }
                    }
                }
                gl::Disable(gl::SCISSOR_TEST as _);
                if program.program != identity.program {
                    gl::UseProgram(identity.program);
                }
            }
        }

        unsafe {
            if current_dst_out {
                gl::BlendFunc(gl::ONE as _, gl::ONE_MINUS_SRC_ALPHA as _);
            }
            gl::BindTexture(gl::TEXTURE_2D as _, 0);
            if bound_external {
                gl::BindTexture(gl::TEXTURE_EXTERNAL_OES as _, 0);
            }
            gl::Disable(gl::BLEND as _);
            gl::DisableVertexAttribArray(TEXTURE_ATTR_POSITION);
            gl::DisableVertexAttribArray(TEXTURE_ATTR_TEXCOORD);
            gl::UseProgram(0);
        }
    }

    fn blur_snapshot_bounds_for_rect(
        &self,
        target_width: i32,
        target_height: i32,
        rect: RectI,
        blur_style: BlurVisualStyle,
    ) -> Option<RectI> {
        let reference_bounds = RectI::new(0, 0, self.width, self.height)?;
        let target_bounds = RectI::new(0, 0, target_width, target_height)?;
        crate::render::padded_blur_rect(rect, blur_style)?
            .intersection(reference_bounds)?
            .intersection(target_bounds)
    }

    fn blur_snapshot_bounds(
        &self,
        target_width: i32,
        target_height: i32,
        clip: crate::state::RootSurfaceClip,
        blur_style: BlurVisualStyle,
    ) -> Option<RectI> {
        self.blur_snapshot_bounds_for_rect(target_width, target_height, clip.outer_rect, blur_style)
    }

    fn allocate_blur_buffer(&self, width: i32, height: i32) -> Option<TextureFrameBuffer> {
        TextureFrameBuffer::new_with_format(
            Rc::clone(&self.context),
            width,
            height,
            self.blur_format,
        )
        .or_else(|| {
            if self.blur_format == TextureBufferFormat::Rgb10A2 {
                TextureFrameBuffer::new_with_format(
                    Rc::clone(&self.context),
                    width,
                    height,
                    TextureBufferFormat::Rgba8,
                )
            } else {
                None
            }
        })
    }

    /// Copy `blur_bounds` out of the framebuffer and blur it. The caller masks
    /// the result: a window passes its padded ring box, a client region passes
    /// `BlurRegion::bounds`.
    fn build_blurred_backdrop(
        &self,
        framebuffer_object: gl::GLuint,
        target_height: i32,
        blur_bounds: RectI,
        blur_style: BlurVisualStyle,
        output_transform: OutputPresentationTransform,
    ) -> Option<(BlurScratchKey, BlurScratchPyramid, RectI)> {
        if blur_bounds.is_empty() {
            return None;
        }
        let plan =
            DualKawasePlan::new(blur_bounds.width as u32, blur_bounds.height as u32, blur_style)?;
        let copy_rect = framebuffer_rect_for_target(target_height, blur_bounds, output_transform)?;
        let key = BlurScratchKey {
            format: self.blur_format,
            width: blur_bounds.width,
            height: blur_bounds.height,
            iterations: plan.iterations,
        };
        let mut pyramid = match self.programs.take_blur_scratch(key) {
            Some(pyramid) => pyramid,
            None => {
                let mut levels = Vec::with_capacity(plan.levels.len());
                for &(w, h) in &plan.levels {
                    levels.push(self.allocate_blur_buffer(w as i32, h as i32)?);
                }
                BlurScratchPyramid { levels }
            }
        };
        let copy_error = unsafe {
            super::drain_gl_errors();
            gl::BindFramebuffer(gl::FRAMEBUFFER as _, framebuffer_object);
            gl::BindTexture(gl::TEXTURE_2D as _, pyramid.levels[0].texture);
            gl::CopyTexSubImage2D(
                gl::TEXTURE_2D as _,
                0,
                0,
                0,
                copy_rect.x,
                copy_rect.y,
                copy_rect.width,
                copy_rect.height,
            );
            let error = gl::GetError();
            gl::BindTexture(gl::TEXTURE_2D as _, 0);
            error
        };
        if copy_error != gl::NO_ERROR as gl::Enum {
            super::drain_gl_errors();
            return None;
        }
        self.blur_texture(&mut pyramid, &plan, output_transform);
        Some((key, pyramid, blur_bounds))
    }

    fn blur_texture(
        &self,
        pyramid: &mut BlurScratchPyramid,
        plan: &DualKawasePlan,
        output_transform: OutputPresentationTransform,
    ) {
        let down = match self.blur_down_program() {
            Ok(program) => program,
            Err(error) => {
                log::error!("blur_down shader is unavailable: {error}");
                return;
            }
        };
        let up = match self.blur_up_program() {
            Ok(program) => program,
            Err(error) => {
                log::error!("blur_up shader is unavailable: {error}");
                return;
            }
        };
        let vertices: [f32; 16] =
            [0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 1.0, 0.0, 0.0, 1.0, 0.0, 1.0, 1.0, 1.0, 1.0, 1.0];
        let stride = (4 * std::mem::size_of::<f32>()) as i32;
        let first_tex_transform = match output_transform {
            OutputPresentationTransform::FlipY => Mat3::identity().to_gl_array(),
            OutputPresentationTransform::Normal => {
                crate::transform::normalized_texcoord_flip_y().to_gl_array()
            }
        };
        let identity_tex_transform = Mat3::identity().to_gl_array();
        unsafe {
            gl::Disable(gl::BLEND as _);
            gl::Disable(gl::SCISSOR_TEST as _);
            gl::ActiveTexture(gl::TEXTURE0 as _);
        }
        let mut active_program: Option<BlurProgram> = None;
        for (index, pass) in plan.passes.iter().enumerate() {
            let program = if pass.is_up { up } else { down };
            if active_program.is_none_or(|prev| prev.program != program.program) {
                if let Some(prev) = active_program {
                    unsafe {
                        gl::DisableVertexAttribArray(prev.position_location);
                        gl::DisableVertexAttribArray(prev.texcoord_location);
                    }
                }
                unsafe {
                    gl::UseProgram(program.program);
                    gl::Uniform1i(program.sampler_location, 0);
                    gl::EnableVertexAttribArray(program.position_location);
                    gl::EnableVertexAttribArray(program.texcoord_location);
                    gl::VertexAttribPointer(
                        program.position_location,
                        2,
                        gl::FLOAT as _,
                        0,
                        stride,
                        vertices.as_ptr().cast(),
                    );
                    gl::VertexAttribPointer(
                        program.texcoord_location,
                        2,
                        gl::FLOAT as _,
                        0,
                        stride,
                        vertices.as_ptr().add(2).cast(),
                    );
                }
                active_program = Some(program);
            }
            let src_texture = pyramid.levels[pass.src_level].texture;
            let dst_fbo = pyramid.levels[pass.dst_level].framebuffer_object;
            let dst_w = pass.dst_width as f32;
            let dst_h = pass.dst_height as f32;
            let projection = crate::transform::output_projection(
                dst_w,
                dst_h,
                OutputPresentationTransform::FlipY,
            );
            let transform =
                crate::transform::project_box(0.0, 0.0, dst_w, dst_h, projection).to_gl_array();
            let tex_transform =
                if index == 0 { &first_tex_transform } else { &identity_tex_transform };
            unsafe {
                gl::BindTexture(gl::TEXTURE_2D as _, src_texture);
                gl::BindFramebuffer(gl::FRAMEBUFFER as _, dst_fbo);
                gl::Viewport(0, 0, pass.dst_width as i32, pass.dst_height as i32);
                gl::UniformMatrix3fv(program.transform_location, 1, 0, transform.as_ptr());
                gl::UniformMatrix3fv(program.tex_transform_location, 1, 0, tex_transform.as_ptr());
                gl::Uniform2f(program.item_size_location, dst_w, dst_h);
                gl::Uniform2f(program.halfpixel_location, pass.halfpixel[0], pass.halfpixel[1]);
                gl::Uniform1f(program.offset_location, pass.offset);
                gl::DrawArrays(gl::TRIANGLE_STRIP as _, 0, 4);
            }
        }
        unsafe {
            gl::BindTexture(gl::TEXTURE_2D as _, 0);
            if let Some(prev) = active_program {
                gl::DisableVertexAttribArray(prev.position_location);
                gl::DisableVertexAttribArray(prev.texcoord_location);
            }
            gl::UseProgram(0);
        }
    }
}

impl EglFrameBuffer {
    pub(crate) fn read_top_left(
        &self,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        dst_stride: usize,
        dst: &mut [u8],
        supports_read_format_bgra: bool,
    ) -> bool {
        read_flip_y_framebuffer(
            self.framebuffer_object,
            x,
            y,
            width,
            height,
            dst_stride,
            dst,
            supports_read_format_bgra,
        )
    }
}

impl GlesDraw<'_> {
    pub(super) fn capture_transparent(
        &self,
        elements: &[FrameElement],
        width: i32,
        height: i32,
        presentation_transform: OutputPresentationTransform,
    ) -> Option<GlTexture> {
        let framebuffer = TextureFrameBuffer::new(Rc::clone(&self.context), width, height)?;
        let damage = DamageRegion::from_rect(RectI::new(0, 0, width, height)?);
        let projection = crate::transform::output_projection(
            width as f32,
            height as f32,
            presentation_transform,
        );
        unsafe {
            gl::BindFramebuffer(gl::FRAMEBUFFER as _, framebuffer.framebuffer_object);
            gl::Viewport(0, 0, width, height);
            gl::Disable(gl::SCISSOR_TEST as _);
            gl::ClearColor(0.0, 0.0, 0.0, 0.0);
            gl::Clear(gl::COLOR_BUFFER_BIT as _);
        }
        self.render_frame_elements_to_target(
            framebuffer.framebuffer_object,
            width,
            height,
            elements,
            projection,
            &damage,
            presentation_transform,
        );
        Some(framebuffer.into_texture(self.device_id))
    }

    fn render_frame_elements_to_target(
        &self,
        framebuffer_object: gl::GLuint,
        target_width: i32,
        target_height: i32,
        elements: &[FrameElement],
        projection: Mat3,
        damage: &DamageRegion,
        output_transform: OutputPresentationTransform,
    ) {
        let mut next_index = 0usize;
        while next_index < elements.len() {
            match &elements[next_index] {
                FrameElement::Texture { .. } => {
                    let batch_start = next_index;
                    next_index += 1;
                    while next_index < elements.len()
                        && matches!(elements[next_index], FrameElement::Texture { .. })
                    {
                        next_index += 1;
                    }
                    self.render_texture_draw_items(
                        framebuffer_object,
                        target_width,
                        target_height,
                        elements[batch_start..next_index].iter().filter_map(
                            |element| match element {
                                FrameElement::Texture { element, .. } => Some(TextureDrawRef {
                                    texture: element.texture.as_ref(),
                                    x: element.x,
                                    y: element.y,
                                    width: element.width,
                                    height: element.height,
                                    tex_transform: element.tex_transform,
                                    item_damage: Some(&element.damage),
                                    blend: element.blend,
                                    dst_out: false,
                                    alpha: element.alpha,
                                    alpha_multiplier: element.alpha_multiplier,
                                    color: match self.linear_blend {
                                        Some(output_tf) => crate::render::blend::retarget_color(
                                            element.color.as_deref().copied(),
                                            output_tf,
                                        ),
                                        None => element.color.as_deref().copied(),
                                    },
                                    alpha_mode: element.alpha_mode,
                                    yuv: element.yuv,
                                    mask: element.mask.clone(),
                                }),
                                FrameElement::Effect { .. } => None,
                            },
                        ),
                        projection,
                        damage,
                        output_transform,
                    );
                }
                FrameElement::Effect { element: effect, .. } => {
                    next_index += 1;
                    if self.skip_effects {
                        continue;
                    }
                    match effect {
                        EffectElement::WindowBlurBackdrop { ring, style, alpha } => {
                            let Some(target_bounds) = RectI::new(0, 0, target_width, target_height)
                            else {
                                continue;
                            };
                            let Some(blur_bounds) = self.blur_snapshot_bounds(
                                target_width,
                                target_height,
                                ring.outer,
                                *style,
                            ) else {
                                continue;
                            };
                            let Some(visible_outer) =
                                ring.outer.outer_rect.intersection(blur_bounds)
                            else {
                                continue;
                            };
                            if !damage.rects().iter().any(|d| {
                                d.intersection(target_bounds)
                                    .and_then(|r| r.intersection(visible_outer))
                                    .is_some()
                            }) {
                                continue;
                            }
                            let Some((key, pyramid, blur_bounds)) = self.build_blurred_backdrop(
                                framebuffer_object,
                                target_height,
                                blur_bounds,
                                *style,
                                output_transform,
                            ) else {
                                continue;
                            };
                            let borrowed = self.borrowed_texture(pyramid.levels[0].texture);
                            let item = TextureDrawRef {
                                texture: &borrowed,
                                x: blur_bounds.x,
                                y: blur_bounds.y,
                                width: blur_bounds.width,
                                height: blur_bounds.height,
                                tex_transform: Mat3::identity(),
                                item_damage: None,
                                blend: true,
                                dst_out: false,
                                alpha: *alpha,
                                alpha_multiplier: u32::MAX,
                                color: None,
                                alpha_mode: 0,
                                yuv: None,
                                mask: RenderItemMask::FrameRing {
                                    ring: crate::render::RoundedRing {
                                        outer: RootSurfaceClip::new(
                                            ring.outer.outer_rect.translate(
                                                blur_bounds.x.saturating_neg(),
                                                blur_bounds.y.saturating_neg(),
                                            ),
                                            ring.outer.corner_radius,
                                            ring.outer.rounding_power,
                                        ),
                                        inner: RootSurfaceClip::new(
                                            ring.inner.outer_rect.translate(
                                                blur_bounds.x.saturating_neg(),
                                                blur_bounds.y.saturating_neg(),
                                            ),
                                            ring.inner.corner_radius,
                                            ring.inner.rounding_power,
                                        ),
                                    },
                                },
                            };
                            self.render_texture_draw_items(
                                framebuffer_object,
                                target_width,
                                target_height,
                                std::iter::once(item),
                                projection,
                                damage,
                                output_transform,
                            );
                            self.programs.return_blur_scratch(key, pyramid);
                        }
                        EffectElement::WindowBorder { ring, gradient, alpha } => {
                            self.render_border_element_to_target(
                                framebuffer_object,
                                target_width,
                                target_height,
                                projection,
                                damage,
                                output_transform,
                                *ring,
                                *gradient,
                                *alpha,
                            );
                        }
                        EffectElement::WindowShadow { clip, style, alpha } => {
                            self.render_shadow_element_to_target(
                                framebuffer_object,
                                target_width,
                                target_height,
                                projection,
                                damage,
                                output_transform,
                                *clip,
                                *style,
                                *alpha,
                            );
                        }
                        EffectElement::SurfaceBlurBackdrop { region, style, alpha } => {
                            let Some(target_bounds) = RectI::new(0, 0, target_width, target_height)
                            else {
                                continue;
                            };
                            let Some(blur_bounds) = self.blur_snapshot_bounds_for_rect(
                                target_width,
                                target_height,
                                region.bounds,
                                *style,
                            ) else {
                                continue;
                            };
                            let surviving: Vec<_> = region
                                .rects
                                .iter()
                                .copied()
                                .filter_map(|rect| {
                                    let r = rect
                                        .intersection(region.bounds)
                                        .and_then(|r| r.intersection(blur_bounds))?;
                                    damage
                                        .rects()
                                        .iter()
                                        .any(|d| {
                                            d.intersection(target_bounds)
                                                .and_then(|d| d.intersection(r))
                                                .is_some()
                                        })
                                        .then_some(r)
                                })
                                .collect();
                            if surviving.is_empty() {
                                continue;
                            }
                            let Some((key, pyramid, blur_bounds)) = self.build_blurred_backdrop(
                                framebuffer_object,
                                target_height,
                                blur_bounds,
                                *style,
                                output_transform,
                            ) else {
                                continue;
                            };
                            let borrowed = self.borrowed_texture(pyramid.levels[0].texture);
                            self.render_texture_draw_items(
                                framebuffer_object,
                                target_width,
                                target_height,
                                surviving.iter().copied().map(|rect| TextureDrawRef {
                                    texture: &borrowed,
                                    x: rect.x,
                                    y: rect.y,
                                    width: rect.width,
                                    height: rect.height,
                                    tex_transform: crate::render::blur_source_transform(
                                        blur_bounds,
                                        rect,
                                    ),
                                    item_damage: None,
                                    blend: true,
                                    dst_out: false,
                                    alpha: *alpha,
                                    alpha_multiplier: u32::MAX,
                                    color: None,
                                    alpha_mode: 0,
                                    yuv: None,
                                    mask: RenderItemMask::None,
                                }),
                                projection,
                                damage,
                                output_transform,
                            );
                            self.programs.return_blur_scratch(key, pyramid);
                        }
                        EffectElement::DimOverlay { clip, alpha } => {
                            let Some(texture) = self.dim_texture() else {
                                continue;
                            };
                            let item = TextureDrawRef {
                                texture: texture.as_ref(),
                                x: clip.outer_rect.x,
                                y: clip.outer_rect.y,
                                width: clip.outer_rect.width,
                                height: clip.outer_rect.height,
                                tex_transform: Mat3::identity(),
                                item_damage: None,
                                blend: true,
                                dst_out: false,
                                alpha: *alpha,
                                alpha_multiplier: u32::MAX,
                                color: None,
                                alpha_mode: 0,
                                yuv: None,
                                mask: RenderItemMask::RoundedClip {
                                    clip: RootSurfaceClip::new(
                                        RectI::new(
                                            0,
                                            0,
                                            clip.outer_rect.width,
                                            clip.outer_rect.height,
                                        )
                                        .expect("dim overlay bounds should stay valid"),
                                        clip.corner_radius,
                                        clip.rounding_power,
                                    ),
                                },
                            };
                            self.render_texture_draw_items(
                                framebuffer_object,
                                target_width,
                                target_height,
                                std::iter::once(item),
                                projection,
                                damage,
                                output_transform,
                            );
                        }
                        EffectElement::TransparentCutout { clip, grow_under_border } => {
                            let Some(texture) = self.dim_texture() else {
                                continue;
                            };
                            let local_clip = RootSurfaceClip::new(
                                RectI::new(0, 0, clip.outer_rect.width, clip.outer_rect.height)
                                    .expect("transparent cutout bounds should stay valid"),
                                clip.corner_radius,
                                clip.rounding_power,
                            );
                            let mask = if *grow_under_border {
                                RenderItemMask::RoundedClipUnderBorder { clip: local_clip }
                            } else {
                                RenderItemMask::RoundedClip { clip: local_clip }
                            };
                            let item = TextureDrawRef {
                                texture: texture.as_ref(),
                                x: clip.outer_rect.x,
                                y: clip.outer_rect.y,
                                width: clip.outer_rect.width,
                                height: clip.outer_rect.height,
                                tex_transform: Mat3::identity(),
                                item_damage: None,
                                blend: true,
                                dst_out: true,
                                alpha: u8::MAX,
                                alpha_multiplier: u32::MAX,
                                color: None,
                                alpha_mode: 0,
                                yuv: None,
                                mask,
                            };
                            self.render_texture_draw_items(
                                framebuffer_object,
                                target_width,
                                target_height,
                                std::iter::once(item),
                                projection,
                                damage,
                                output_transform,
                            );
                        }
                    }
                }
            }
        }
    }

    fn render_border_element_to_target(
        &self,
        framebuffer_object: gl::GLuint,
        target_width: i32,
        target_height: i32,
        projection: Mat3,
        damage: &DamageRegion,
        output_transform: OutputPresentationTransform,
        ring: crate::render::RoundedRing,
        gradient: crate::render::BorderGradient,
        alpha: u8,
    ) {
        let bounds = ring.outer.outer_rect;
        let Some(output_bounds) = RectI::new(0, 0, target_width, target_height) else {
            return;
        };
        if !damage.rects().iter().any(|r| {
            r.intersection(output_bounds)
                .and_then(|r| r.intersection(bounds))
                .is_some()
        }) {
            return;
        }

        let program = match self.border_program() {
            Ok(program) => program,
            Err(error) => {
                log::error!("border shader is unavailable: {error}");
                return;
            }
        };
        let vertices: [f32; 8] = [0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 1.0, 1.0];
        let stride = (2 * std::mem::size_of::<f32>()) as i32;
        let transform = crate::transform::project_box(
            bounds.x as f32,
            bounds.y as f32,
            bounds.width as f32,
            bounds.height as f32,
            projection,
        )
        .to_gl_array();
        let start = crate::render::blend::premul_color(gradient.start_color, self.linear_blend);
        let end = crate::render::blend::premul_color(gradient.end_color, self.linear_blend);

        unsafe {
            gl::BindFramebuffer(gl::FRAMEBUFFER as _, framebuffer_object);
            gl::Viewport(0, 0, target_width, target_height);
            gl::UseProgram(program.program);
            gl::Enable(gl::BLEND as _);
            gl::BlendFunc(gl::ONE as _, gl::ONE_MINUS_SRC_ALPHA as _);
            gl::EnableVertexAttribArray(program.position_location);
            gl::UniformMatrix3fv(program.transform_location, 1, 0, transform.as_ptr());
            gl::Uniform2f(program.item_size_location, bounds.width as f32, bounds.height as f32);
            gl::Uniform4f(
                program.outer_rect_location,
                0.0,
                0.0,
                bounds.width as f32,
                bounds.height as f32,
            );
            gl::Uniform4f(
                program.inner_rect_location,
                ring.inner.outer_rect.x.saturating_sub(bounds.x) as f32,
                ring.inner.outer_rect.y.saturating_sub(bounds.y) as f32,
                ring.inner.outer_rect.width as f32,
                ring.inner.outer_rect.height as f32,
            );
            gl::Uniform1f(
                program.outer_corner_radius_location,
                ring.outer.corner_radius.max(0) as f32,
            );
            gl::Uniform1f(
                program.outer_rounding_power_location,
                ring.outer.rounding_power.get().max(0.0001),
            );
            gl::Uniform1f(
                program.inner_corner_radius_location,
                ring.inner.corner_radius.max(0) as f32,
            );
            gl::Uniform1f(
                program.inner_rounding_power_location,
                ring.inner.rounding_power.get().max(0.0001),
            );
            gl::Uniform4f(program.start_color_location, start[0], start[1], start[2], start[3]);
            gl::Uniform4f(program.end_color_location, end[0], end[1], end[2], end[3]);
            gl::Uniform1f(program.angle_location, gradient.angle_degrees as f32);
            gl::Uniform1f(program.alpha_location, f32::from(alpha) / 255.0);
            gl::VertexAttribPointer(
                program.position_location,
                2,
                gl::FLOAT as _,
                0,
                stride,
                vertices.as_ptr().cast(),
            );
            gl::Enable(gl::SCISSOR_TEST as _);
            for rect in damage
                .rects()
                .iter()
                .filter_map(|r| r.intersection(output_bounds)?.intersection(bounds))
            {
                gl::Scissor(
                    rect.x,
                    scissor_y(target_height, rect, output_transform),
                    rect.width,
                    rect.height,
                );
                gl::DrawArrays(gl::TRIANGLE_STRIP as _, 0, 4);
            }
            gl::Disable(gl::SCISSOR_TEST as _);
            gl::DisableVertexAttribArray(program.position_location);
            gl::Disable(gl::BLEND as _);
            gl::UseProgram(0);
        }
    }

    fn render_shadow_element_to_target(
        &self,
        framebuffer_object: gl::GLuint,
        target_width: i32,
        target_height: i32,
        projection: Mat3,
        damage: &DamageRegion,
        output_transform: OutputPresentationTransform,
        clip: crate::state::RootSurfaceClip,
        style: crate::render::ShadowVisualStyle,
        alpha: u8,
    ) {
        let Some(shadow_geometry) = shadow_geometry(clip, style) else {
            return;
        };
        let bounds = shadow_geometry.bounds;

        let Some(output_bounds) = RectI::new(0, 0, target_width, target_height) else {
            return;
        };
        if !damage.rects().iter().any(|r| {
            r.intersection(output_bounds)
                .and_then(|r| r.intersection(bounds))
                .is_some()
        }) {
            return;
        }

        let program = match self.shadow_program() {
            Ok(program) => program,
            Err(error) => {
                log::error!("shadow shader is unavailable: {error}");
                return;
            }
        };
        let vertices: [f32; 8] = [0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 1.0, 1.0];
        let stride = (2 * std::mem::size_of::<f32>()) as i32;
        let transform = crate::transform::project_box(
            bounds.x as f32,
            bounds.y as f32,
            bounds.width as f32,
            bounds.height as f32,
            projection,
        )
        .to_gl_array();
        let color = crate::render::blend::shadow_coverage(style.color, alpha, self.linear_blend);

        unsafe {
            gl::BindFramebuffer(gl::FRAMEBUFFER as _, framebuffer_object);
            gl::Viewport(0, 0, target_width, target_height);
            gl::UseProgram(program.program);
            gl::Enable(gl::BLEND as _);
            gl::BlendFunc(gl::ONE as _, gl::ONE_MINUS_SRC_ALPHA as _);
            gl::EnableVertexAttribArray(program.position_location);
            gl::UniformMatrix3fv(program.transform_location, 1, 0, transform.as_ptr());
            gl::Uniform2f(program.item_size_location, bounds.width as f32, bounds.height as f32);
            gl::Uniform4f(program.shadow_color_location, color[0], color[1], color[2], color[3]);
            gl::Uniform4f(
                program.inner_rect_location,
                shadow_geometry.inner_rect.x as f32,
                shadow_geometry.inner_rect.y as f32,
                shadow_geometry.inner_rect.width as f32,
                shadow_geometry.inner_rect.height as f32,
            );
            gl::Uniform1f(program.corner_radius_location, clip.corner_radius.max(0) as f32);
            gl::Uniform1f(program.rounding_power_location, clip.rounding_power.get().max(0.0001));
            gl::Uniform1f(program.shadow_range_location, shadow_geometry.shadow_range as f32);
            gl::Uniform1f(program.shadow_power_location, style.power.get());
            gl::VertexAttribPointer(
                program.position_location,
                2,
                gl::FLOAT as _,
                0,
                stride,
                vertices.as_ptr().cast(),
            );
            gl::Enable(gl::SCISSOR_TEST as _);
            for rect in damage
                .rects()
                .iter()
                .filter_map(|r| r.intersection(output_bounds)?.intersection(bounds))
            {
                gl::Scissor(
                    rect.x,
                    scissor_y(target_height, rect, output_transform),
                    rect.width,
                    rect.height,
                );
                gl::DrawArrays(gl::TRIANGLE_STRIP as _, 0, 4);
            }
            gl::Disable(gl::SCISSOR_TEST as _);
            gl::DisableVertexAttribArray(program.position_location);
            gl::Disable(gl::BLEND as _);
            gl::UseProgram(0);
        }
    }
}

fn create_texture_program_from(fragment_source: &str) -> Result<TextureProgram, String> {
    let vertex_source = include_str!("../../shaders/texture_clip.vert");
    let vertex_shader = compile_shader(gl::VERTEX_SHADER as _, vertex_source)?;
    let fragment_shader = match compile_shader(gl::FRAGMENT_SHADER as _, fragment_source) {
        Ok(shader) => shader,
        Err(error) => {
            unsafe { gl::DeleteShader(vertex_shader) };
            return Err(error);
        }
    };
    let program = link_program_with_attribs(
        vertex_shader,
        fragment_shader,
        "texture program",
        &[(TEXTURE_ATTR_POSITION, c"a_position"), (TEXTURE_ATTR_TEXCOORD, c"a_texcoord")],
    )?;
    Ok(TextureProgram {
        program,
        sampler_location: unsafe {
            gl::GetUniformLocation(program, b"u_texture\0".as_ptr().cast())
        },
        transform_location: unsafe {
            gl::GetUniformLocation(program, b"u_transform\0".as_ptr().cast())
        },
        tex_transform_location: unsafe {
            gl::GetUniformLocation(program, b"u_tex_transform\0".as_ptr().cast())
        },
        item_size_location: unsafe {
            gl::GetUniformLocation(program, b"u_item_size\0".as_ptr().cast())
        },
        clip_mode_location: unsafe {
            gl::GetUniformLocation(program, b"u_clip_mode\0".as_ptr().cast())
        },
        clip_outer_rect_location: unsafe {
            gl::GetUniformLocation(program, b"u_clip_outer_rect\0".as_ptr().cast())
        },
        clip_inner_rect_location: unsafe {
            gl::GetUniformLocation(program, b"u_clip_inner_rect\0".as_ptr().cast())
        },
        outer_corner_radius_location: unsafe {
            gl::GetUniformLocation(program, b"u_clip_outer_corner_radius\0".as_ptr().cast())
        },
        outer_rounding_power_location: unsafe {
            gl::GetUniformLocation(program, b"u_clip_outer_rounding_power\0".as_ptr().cast())
        },
        inner_corner_radius_location: unsafe {
            gl::GetUniformLocation(program, b"u_clip_inner_corner_radius\0".as_ptr().cast())
        },
        inner_rounding_power_location: unsafe {
            gl::GetUniformLocation(program, b"u_clip_inner_rounding_power\0".as_ptr().cast())
        },
        alpha_location: unsafe { gl::GetUniformLocation(program, b"u_alpha\0".as_ptr().cast()) },
        opaque_sample_location: unsafe {
            gl::GetUniformLocation(program, b"u_opaque_sample\0".as_ptr().cast())
        },
        color_matrix_0: unsafe {
            gl::GetUniformLocation(program, b"u_color_matrix_0\0".as_ptr().cast())
        },
        color_matrix_1: unsafe {
            gl::GetUniformLocation(program, b"u_color_matrix_1\0".as_ptr().cast())
        },
        color_matrix_2: unsafe {
            gl::GetUniformLocation(program, b"u_color_matrix_2\0".as_ptr().cast())
        },
        src_bt1886_lb_over_lw: unsafe {
            gl::GetUniformLocation(program, b"u_src_bt1886_lb_over_lw\0".as_ptr().cast())
        },
        dst_bt1886_lb_over_lw: unsafe {
            gl::GetUniformLocation(program, b"u_dst_bt1886_lb_over_lw\0".as_ptr().cast())
        },
        src_power_exponent: unsafe {
            gl::GetUniformLocation(program, b"u_src_power_exponent\0".as_ptr().cast())
        },
        dst_power_exponent: unsafe {
            gl::GetUniformLocation(program, b"u_dst_power_exponent\0".as_ptr().cast())
        },
        uv_sampler_location: unsafe {
            gl::GetUniformLocation(program, b"u_texture_uv\0".as_ptr().cast())
        },
        yuv_size_location: unsafe {
            gl::GetUniformLocation(program, b"u_yuv_size\0".as_ptr().cast())
        },
        yuv_site_location: unsafe {
            gl::GetUniformLocation(program, b"u_yuv_site\0".as_ptr().cast())
        },
        yuv_row0: unsafe { gl::GetUniformLocation(program, b"u_yuv_row0\0".as_ptr().cast()) },
        yuv_row1: unsafe { gl::GetUniformLocation(program, b"u_yuv_row1\0".as_ptr().cast()) },
        yuv_row2: unsafe { gl::GetUniformLocation(program, b"u_yuv_row2\0".as_ptr().cast()) },
        tonemap_max: unsafe { gl::GetUniformLocation(program, b"u_tonemap_max\0".as_ptr().cast()) },
        tonemap_dst_max: unsafe {
            gl::GetUniformLocation(program, b"u_tonemap_dst_max\0".as_ptr().cast())
        },
        tonemap_dst_peak: unsafe {
            gl::GetUniformLocation(program, b"u_tonemap_dst_peak\0".as_ptr().cast())
        },
        tonemap_dst_min: unsafe {
            gl::GetUniformLocation(program, b"u_tonemap_dst_min\0".as_ptr().cast())
        },
        tonemap_dst_ref: unsafe {
            gl::GetUniformLocation(program, b"u_tonemap_dst_ref\0".as_ptr().cast())
        },
        tonemap_to_lms_0: unsafe {
            gl::GetUniformLocation(program, b"u_tonemap_to_lms_0\0".as_ptr().cast())
        },
        tonemap_to_lms_1: unsafe {
            gl::GetUniformLocation(program, b"u_tonemap_to_lms_1\0".as_ptr().cast())
        },
        tonemap_to_lms_2: unsafe {
            gl::GetUniformLocation(program, b"u_tonemap_to_lms_2\0".as_ptr().cast())
        },
        tonemap_from_lms_0: unsafe {
            gl::GetUniformLocation(program, b"u_tonemap_from_lms_0\0".as_ptr().cast())
        },
        tonemap_from_lms_1: unsafe {
            gl::GetUniformLocation(program, b"u_tonemap_from_lms_1\0".as_ptr().cast())
        },
        tonemap_from_lms_2: unsafe {
            gl::GetUniformLocation(program, b"u_tonemap_from_lms_2\0".as_ptr().cast())
        },
    })
}

fn create_border_program() -> Result<BorderProgram, String> {
    let vertex_source = include_str!("../../shaders/shadow.vert");
    let fragment_source = crate::render::shader_source::expand_gles_includes(include_str!(
        "../../shaders/border.frag"
    ));
    let vertex_shader = compile_shader(gl::VERTEX_SHADER as _, vertex_source)?;
    let fragment_shader = compile_shader(gl::FRAGMENT_SHADER as _, &fragment_source)?;
    let program = link_program(vertex_shader, fragment_shader, "border program")?;

    Ok(BorderProgram {
        program,
        position_location: unsafe {
            gl::GetAttribLocation(program, b"a_position\0".as_ptr().cast()) as gl::Uint
        },
        transform_location: unsafe {
            gl::GetUniformLocation(program, b"u_transform\0".as_ptr().cast())
        },
        item_size_location: unsafe {
            gl::GetUniformLocation(program, b"u_item_size\0".as_ptr().cast())
        },
        outer_rect_location: unsafe {
            gl::GetUniformLocation(program, b"u_outer_rect\0".as_ptr().cast())
        },
        inner_rect_location: unsafe {
            gl::GetUniformLocation(program, b"u_inner_rect\0".as_ptr().cast())
        },
        outer_corner_radius_location: unsafe {
            gl::GetUniformLocation(program, b"u_outer_corner_radius\0".as_ptr().cast())
        },
        outer_rounding_power_location: unsafe {
            gl::GetUniformLocation(program, b"u_outer_rounding_power\0".as_ptr().cast())
        },
        inner_corner_radius_location: unsafe {
            gl::GetUniformLocation(program, b"u_inner_corner_radius\0".as_ptr().cast())
        },
        inner_rounding_power_location: unsafe {
            gl::GetUniformLocation(program, b"u_inner_rounding_power\0".as_ptr().cast())
        },
        start_color_location: unsafe {
            gl::GetUniformLocation(program, b"u_gradient_start\0".as_ptr().cast())
        },
        end_color_location: unsafe {
            gl::GetUniformLocation(program, b"u_gradient_end\0".as_ptr().cast())
        },
        angle_location: unsafe {
            gl::GetUniformLocation(program, b"u_gradient_angle_degrees\0".as_ptr().cast())
        },
        alpha_location: unsafe { gl::GetUniformLocation(program, b"u_alpha\0".as_ptr().cast()) },
    })
}

fn create_shadow_program() -> Result<ShadowProgram, String> {
    let vertex_source = include_str!("../../shaders/shadow.vert");
    let fragment_source = crate::render::shader_source::expand_gles_includes(include_str!(
        "../../shaders/shadow.frag"
    ));
    let vertex_shader = compile_shader(gl::VERTEX_SHADER as _, vertex_source)?;
    let fragment_shader = compile_shader(gl::FRAGMENT_SHADER as _, &fragment_source)?;
    let program = link_program(vertex_shader, fragment_shader, "shadow program")?;

    Ok(ShadowProgram {
        program,
        position_location: unsafe {
            gl::GetAttribLocation(program, b"a_position\0".as_ptr().cast()) as gl::Uint
        },
        transform_location: unsafe {
            gl::GetUniformLocation(program, b"u_transform\0".as_ptr().cast())
        },
        item_size_location: unsafe {
            gl::GetUniformLocation(program, b"u_item_size\0".as_ptr().cast())
        },
        shadow_color_location: unsafe {
            gl::GetUniformLocation(program, b"u_shadow_color\0".as_ptr().cast())
        },
        inner_rect_location: unsafe {
            gl::GetUniformLocation(program, b"u_inner_rect\0".as_ptr().cast())
        },
        corner_radius_location: unsafe {
            gl::GetUniformLocation(program, b"u_corner_radius\0".as_ptr().cast())
        },
        rounding_power_location: unsafe {
            gl::GetUniformLocation(program, b"u_rounding_power\0".as_ptr().cast())
        },
        shadow_range_location: unsafe {
            gl::GetUniformLocation(program, b"u_shadow_range\0".as_ptr().cast())
        },
        shadow_power_location: unsafe {
            gl::GetUniformLocation(program, b"u_shadow_power\0".as_ptr().cast())
        },
    })
}

fn set_output_clear_color() {
    let [red, green, blue, alpha] = crate::render::OUTPUT_BACKGROUND;
    unsafe {
        gl::ClearColor(red, green, blue, alpha);
    }
}

fn create_downsample_program(dst_tf_id: u32) -> Result<DownsampleProgram, String> {
    const COLOR_GLSL: &str = include_str!("../shaders_common/color.glsl");
    const DOWNSAMPLE_VERT: &str = include_str!("../../shaders/downsample.vert");
    const DOWNSAMPLE_FRAG: &str = include_str!("../../shaders/downsample.frag");

    let body = DOWNSAMPLE_FRAG
        .strip_prefix("precision highp float;\n")
        .unwrap_or(DOWNSAMPLE_FRAG);
    let fragment_source = format!(
        "precision highp float;\n#define DST_TF {dst_tf_id}\n#define COLOR_LOOSE_UNIFORMS 1\n{COLOR_GLSL}{body}"
    );
    let vertex_shader = compile_shader(gl::VERTEX_SHADER as _, DOWNSAMPLE_VERT)?;
    let fragment_shader = match compile_shader(gl::FRAGMENT_SHADER as _, &fragment_source) {
        Ok(shader) => shader,
        Err(error) => {
            unsafe { gl::DeleteShader(vertex_shader) };
            return Err(error);
        }
    };
    let program = link_program(vertex_shader, fragment_shader, "downsample program")?;
    Ok(DownsampleProgram {
        program,
        position_location: unsafe {
            gl::GetAttribLocation(program, b"a_pos\0".as_ptr().cast()) as gl::Uint
        },
        tex_location: unsafe { gl::GetUniformLocation(program, b"u_tex\0".as_ptr().cast()) },
        src_size_location: unsafe {
            gl::GetUniformLocation(program, b"u_src_size\0".as_ptr().cast())
        },
        dst_size_location: unsafe {
            gl::GetUniformLocation(program, b"u_dst_size\0".as_ptr().cast())
        },
        axis_location: unsafe { gl::GetUniformLocation(program, b"u_axis\0".as_ptr().cast()) },
        filter_location: unsafe { gl::GetUniformLocation(program, b"u_filter\0".as_ptr().cast()) },
        encode_tf_location: unsafe {
            gl::GetUniformLocation(program, b"u_encode_tf\0".as_ptr().cast())
        },
        dst_bt1886_lb_over_lw: unsafe {
            gl::GetUniformLocation(program, b"u_dst_bt1886_lb_over_lw\0".as_ptr().cast())
        },
        dst_power_exponent: unsafe {
            gl::GetUniformLocation(program, b"u_dst_power_exponent\0".as_ptr().cast())
        },
    })
}

fn create_blur_program(fragment_source: &str, label: &str) -> Result<BlurProgram, String> {
    let vertex_source = include_str!("../../shaders/blur.vert");
    let vertex_shader = compile_shader(gl::VERTEX_SHADER as _, vertex_source)?;
    let fragment_shader = compile_shader(gl::FRAGMENT_SHADER as _, fragment_source)?;
    let program = link_program(vertex_shader, fragment_shader, label)?;
    Ok(BlurProgram {
        program,
        position_location: unsafe {
            gl::GetAttribLocation(program, b"a_position\0".as_ptr().cast()) as gl::Uint
        },
        texcoord_location: unsafe {
            gl::GetAttribLocation(program, b"a_texcoord\0".as_ptr().cast()) as gl::Uint
        },
        sampler_location: unsafe {
            gl::GetUniformLocation(program, b"u_texture\0".as_ptr().cast())
        },
        halfpixel_location: unsafe {
            gl::GetUniformLocation(program, b"u_halfpixel\0".as_ptr().cast())
        },
        offset_location: unsafe { gl::GetUniformLocation(program, b"u_offset\0".as_ptr().cast()) },
        transform_location: unsafe {
            gl::GetUniformLocation(program, b"u_transform\0".as_ptr().cast())
        },
        tex_transform_location: unsafe {
            gl::GetUniformLocation(program, b"u_tex_transform\0".as_ptr().cast())
        },
        item_size_location: unsafe {
            gl::GetUniformLocation(program, b"u_item_size\0".as_ptr().cast())
        },
    })
}

fn compile_shader(kind: gl::Enum, source: &str) -> Result<gl::Uint, String> {
    let shader = unsafe { gl::CreateShader(kind) };
    // `string` and `length` are parallel arrays of `count` elements (here count == 1).
    let strings: [*const gl::GLchar; 1] = [source.as_ptr().cast::<gl::GLchar>()];
    let lengths: [gl::GLint; 1] = [source.len() as gl::GLint];

    unsafe {
        gl::ShaderSource(shader, 1, strings.as_ptr(), lengths.as_ptr());
        gl::CompileShader(shader);
    }

    let mut status = 0;
    unsafe { gl::GetShaderiv(shader, gl::COMPILE_STATUS as _, &mut status) };
    if status == 0 {
        let log = shader_info_log(shader, true);
        unsafe { gl::DeleteShader(shader) };
        return Err(format!("could not compile shader: {log}"));
    }

    Ok(shader)
}

fn link_program(
    vertex_shader: gl::Uint,
    fragment_shader: gl::Uint,
    label: &str,
) -> Result<gl::Uint, String> {
    link_program_with_attribs(vertex_shader, fragment_shader, label, &[])
}

fn link_program_with_attribs(
    vertex_shader: gl::Uint,
    fragment_shader: gl::Uint,
    label: &str,
    attribs: &[(gl::Uint, &std::ffi::CStr)],
) -> Result<gl::Uint, String> {
    let program = unsafe { gl::CreateProgram() };
    unsafe {
        gl::AttachShader(program, vertex_shader);
        gl::AttachShader(program, fragment_shader);
        for &(location, name) in attribs {
            gl::BindAttribLocation(program, location, name.as_ptr());
        }
        gl::LinkProgram(program);
        gl::DeleteShader(vertex_shader);
        gl::DeleteShader(fragment_shader);
    }

    let mut status = 0;
    unsafe { gl::GetProgramiv(program, gl::LINK_STATUS as _, &mut status) };
    if status == 0 {
        let log = shader_info_log(program, false);
        unsafe { gl::DeleteProgram(program) };
        return Err(format!("could not link {label}: {log}"));
    }
    Ok(program)
}

fn shader_info_log(object: gl::Uint, shader: bool) -> String {
    let mut length = 0;
    unsafe {
        if shader {
            gl::GetShaderiv(object, gl::INFO_LOG_LENGTH as _, &mut length);
        } else {
            gl::GetProgramiv(object, gl::INFO_LOG_LENGTH as _, &mut length);
        }
    }
    if length <= 1 {
        return String::new();
    }
    let mut bytes = vec![0_u8; length as usize];
    unsafe {
        if shader {
            gl::GetShaderInfoLog(object, length, std::ptr::null_mut(), bytes.as_mut_ptr().cast());
        } else {
            gl::GetProgramInfoLog(object, length, std::ptr::null_mut(), bytes.as_mut_ptr().cast());
        }
    }
    String::from_utf8_lossy(&bytes)
        .trim_end_matches('\0')
        .trim()
        .to_string()
}

fn scissor_y(
    target_height: i32,
    rect: RectI,
    output_transform: OutputPresentationTransform,
) -> i32 {
    framebuffer_rect_for_target(target_height, rect, output_transform)
        .map(|framebuffer_rect| framebuffer_rect.y)
        .unwrap_or(0)
}

fn framebuffer_rect_for_target(
    target_height: i32,
    rect: RectI,
    output_transform: OutputPresentationTransform,
) -> Option<RectI> {
    RectI::new(
        rect.x,
        match output_transform {
            OutputPresentationTransform::Normal => target_height - rect.y - rect.height,
            OutputPresentationTransform::FlipY => rect.y,
        },
        rect.width,
        rect.height,
    )
}

fn shadow_color_with_alpha(color: crate::config::RgbaColor, alpha: u8) -> [f32; 4] {
    let premultiplied = color.to_premultiplied_rgba_bytes();
    let global_alpha = f32::from(alpha) / 255.0;
    [
        (f32::from(premultiplied[0]) / 255.0) * global_alpha,
        (f32::from(premultiplied[1]) / 255.0) * global_alpha,
        (f32::from(premultiplied[2]) / 255.0) * global_alpha,
        (f32::from(premultiplied[3]) / 255.0) * global_alpha,
    ]
}

#[cfg(test)]
mod tests {
    use {
        super::{downsample_filter_id, framebuffer_rect_for_target, shadow_color_with_alpha},
        crate::{
            config::{RgbaColor, SupersampleFilter},
            region::RectI,
            render::blur_source_transform,
            transform::{Mat3, OutputPresentationTransform},
        },
    };

    #[test]
    fn blur_shader_uses_radius_in_sample_offsets() {
        let down = include_str!("../../shaders/blur_down.frag");
        let up = include_str!("../../shaders/blur_up.frag");

        assert!(down.contains("u_halfpixel * u_offset"));
        assert!(down.contains("sum * 0.125"));
        assert!(up.contains("u_halfpixel * u_offset"));
        assert!(up.contains("sum / 12.0"));
    }

    #[test]
    fn blur_backdrop_is_built_from_in_stream_framebuffer_snapshot() {
        let source = include_str!("pipeline.rs");

        assert!(source.contains("self.build_blurred_backdrop("));
        assert!(source.contains("gl::CopyTexSubImage2D("));
        assert!(source
            .contains("framebuffer_rect_for_target(target_height, blur_bounds, output_transform)"));
    }

    #[test]
    fn blur_source_transform_selects_the_rect_inside_the_blurred_bounds() {
        let bounds = RectI::new(10, 20, 40, 20).unwrap();
        let whole = blur_source_transform(bounds, bounds);
        assert_eq!(whole.transform_point(0.0, 0.0), (0.0, 0.0));
        assert_eq!(whole.transform_point(1.0, 1.0), (1.0, 1.0));

        let rect = RectI::new(30, 20, 20, 10).unwrap();
        let source = blur_source_transform(bounds, rect);
        assert_eq!(source.transform_point(0.0, 0.0), (0.5, 0.0));
        assert_eq!(source.transform_point(1.0, 1.0), (1.0, 0.5));
        assert_ne!(source, Mat3::identity());
    }

    #[test]
    fn framebuffer_rect_helper_uses_the_active_render_target_height() {
        let rect = RectI::new(10, 20, 30, 40).unwrap();

        assert_eq!(
            framebuffer_rect_for_target(100, rect, OutputPresentationTransform::Normal),
            RectI::new(10, 40, 30, 40)
        );
        assert_eq!(
            framebuffer_rect_for_target(100, rect, OutputPresentationTransform::FlipY),
            RectI::new(10, 20, 30, 40)
        );
    }

    #[test]
    fn texture_and_border_shaders_use_rounded_inner_cutouts_without_texture_dim() {
        let texture_source = include_str!("../../shaders/texture_clip.frag");
        let border_source = include_str!("../../shaders/border.frag");

        assert!(texture_source.contains("roundedRectCoverage("));
        assert!(texture_source.contains("u_clip_inner_rect,"));
        assert!(!texture_source.contains("u_dim_amount"));
        assert!(!texture_source.contains("color.rgb *= (1.0 - u_dim_amount)"));
        assert!(border_source.contains("roundedRectCoverage("));
        assert!(border_source.contains("u_inner_rect,"));
        assert!(!border_source.contains("pointInRect(v_local_position, u_inner_rect)"));
    }

    #[test]
    fn shadow_alpha_scales_premultiplied_rgb_and_alpha() {
        let color = shadow_color_with_alpha(RgbaColor::new(255, 128, 0, 128), 128);

        assert!((color[0] - 0.25196466).abs() < 0.0001);
        assert!((color[1] - 0.12598233).abs() < 0.0001);
        assert_eq!(color[2], 0.0);
        assert!((color[3] - 0.25196466).abs() < 0.0001);
    }

    #[test]
    fn gl_texture_name_rejects_another_backend_and_another_drm_device() {
        let device_id = crate::render::RenderDeviceId::next();
        let texture = super::super::import::GlTexture {
            context: None,
            image: None,
            texture: 7,
            target: khronos_types::gl::TEXTURE_2D as _,
            delete_on_drop: false,
            device_id,
            samples_as_opaque: false,
            chroma: None,
            yuv_mode: 0,
            yuv_size: [0.0, 0.0],
        };

        assert_eq!(super::super::import::gl_texture_name(&texture, device_id), Some(7));
        assert!(super::super::import::gl_texture_name(
            &texture,
            crate::render::RenderDeviceId::next()
        )
        .is_none());
        assert!(super::super::import::gl_texture_name(
            crate::render::inert_texture().as_ref(),
            device_id
        )
        .is_none());
    }

    #[test]
    fn clipped_element_damage_skips_empty_and_respects_disjoint_region() {
        let target_bounds = RectI::new(0, 0, 100, 100).unwrap();
        let item_bounds = RectI::new(0, 0, 100, 100).unwrap();
        let full_frame = crate::region::DamageRegion::from_rect(target_bounds);
        let empty_item = crate::region::DamageRegion::new();
        assert!(crate::render::clipped_element_damage(
            &full_frame,
            Some(target_bounds),
            item_bounds,
            &empty_item,
        )
        .is_empty());

        let mut l_shape = crate::region::DamageRegion::new();
        l_shape.add_rect(RectI::new(0, 0, 100, 20).unwrap());
        l_shape.add_rect(RectI::new(0, 20, 20, 80).unwrap());
        let hollow_corner =
            crate::region::DamageRegion::from_rect(RectI::new(50, 50, 30, 30).unwrap());
        assert!(crate::render::clipped_element_damage(
            &hollow_corner,
            Some(target_bounds),
            item_bounds,
            &l_shape,
        )
        .is_empty());
    }

    #[test]
    fn blur_snapshot_bounds_clamps_to_target_when_target_smaller_than_reference() {
        let programs = super::GlesPrograms::new();
        let draw = super::GlesDraw {
            context: super::super::context::EglContextHandle::dummy_for_tests(),
            programs: &programs,
            device_id: crate::render::RenderDeviceId::next(),
            width: 200,
            height: 200,
            linear_blend: None,
            blur_format: super::TextureBufferFormat::Rgba8,
            skip_effects: false,
        };
        let style = crate::render::BlurVisualStyle { radius: 4, passes: 2 };
        let rect = RectI::new(10, 10, 40, 30).unwrap();
        let clip =
            crate::state::RootSurfaceClip::new(rect, 0, crate::config::RoundingPower::default());
        let expected = RectI::new(0, 0, 45, 35);
        assert_eq!(draw.blur_snapshot_bounds(45, 35, clip, style), expected);
        assert_eq!(draw.blur_snapshot_bounds_for_rect(45, 35, rect, style), expected);
    }

    #[test]
    fn downsample_filter_id_maps_all_variants() {
        assert_eq!(downsample_filter_id(SupersampleFilter::Catmull), 0);
        assert_eq!(downsample_filter_id(SupersampleFilter::Lanczos2), 1);
        assert_eq!(downsample_filter_id(SupersampleFilter::Mitchell), 2);
    }
}
