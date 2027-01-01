use std::{cell::RefCell, collections::HashMap, rc::Rc};

use khronos_types::gl;

use {
    super::{
        context::EglContextHandle,
        import::{EglImage, GlTexture},
    },
    crate::{
        drm::Format,
        render::{color_pipeline::TexturePipelineKey, RenderDeviceId, RendererError},
    },
};

#[derive(Debug)]
pub struct EglRenderBuffer {
    pub(super) context: Rc<EglContextHandle>,
    pub(super) width: i32,
    pub(super) height: i32,
    pub(super) format: &'static Format,
    pub(super) device_id: RenderDeviceId,
    pub renderbuffer_object: gl::GLuint,
}

impl Drop for EglRenderBuffer {
    fn drop(&mut self) {
        let renderbuffer_object = self.renderbuffer_object;
        if renderbuffer_object != 0 {
            self.context.with_current(|| unsafe {
                gl::DeleteRenderbuffers(1, &renderbuffer_object);
            });
            self.renderbuffer_object = 0;
        }
    }
}

impl EglRenderBuffer {
    pub(super) fn make_framebuffer(
        self,
        programs: Rc<GlesPrograms>,
    ) -> Result<EglFrameBuffer, RendererError> {
        let mut framebuffer_object = 0;
        let status = unsafe {
            gl::GenFramebuffers(1, &mut framebuffer_object);
            gl::BindFramebuffer(gl::FRAMEBUFFER as _, framebuffer_object);
            gl::FramebufferRenderbuffer(
                gl::FRAMEBUFFER as _,
                gl::COLOR_ATTACHMENT0 as _,
                gl::RENDERBUFFER as _,
                self.renderbuffer_object,
            );
            let status = gl::CheckFramebufferStatus(gl::FRAMEBUFFER as _);
            gl::BindFramebuffer(gl::FRAMEBUFFER as _, 0);
            status
        };
        if status != gl::FRAMEBUFFER_COMPLETE as gl::Enum {
            log::warn!("GLES framebuffer of an imported buffer is incomplete: {status:#x}");
            unsafe { gl::DeleteFramebuffers(1, &framebuffer_object) };
            // `self` is dropped on return and deletes the renderbuffer.
            return Err(RendererError::TargetFailed);
        }

        Ok(EglFrameBuffer {
            context: Rc::clone(&self.context),
            width: self.width,
            height: self.height,
            device_id: self.device_id,
            render_buffer: self,
            framebuffer_object,
            programs,
            linear_blend: RefCell::new(LinearBlendSlot::Empty),
            imported_image: None,
        })
    }
}

#[derive(Debug)]
pub struct EglFrameBuffer {
    pub(super) context: Rc<EglContextHandle>,
    pub width: i32,
    pub height: i32,
    pub(super) device_id: RenderDeviceId,
    pub(super) render_buffer: EglRenderBuffer,
    pub framebuffer_object: gl::GLuint,
    /// Shader programs and the dim texture shared with every framebuffer on this device.
    pub(super) programs: Rc<GlesPrograms>,
    /// FP16 intermediate for translucent HDR pixels. Reused while the size matches.
    pub(super) linear_blend: RefCell<LinearBlendSlot>,
    /// Keeps the imported output image alive for the renderbuffer created from it.
    /// Jay and Smithay store the EGL image the same way. It is not also bound as a texture.
    pub(super) imported_image: Option<EglImage>,
}

impl Drop for EglFrameBuffer {
    fn drop(&mut self) {
        let framebuffer_object = self.framebuffer_object;
        if framebuffer_object != 0 {
            self.context.with_current(|| unsafe {
                gl::DeleteFramebuffers(1, &framebuffer_object);
            });
            self.framebuffer_object = 0;
        }
    }
}

#[derive(Debug, Default)]
pub(super) enum LinearBlendSlot {
    #[default]
    Empty,
    Ready(LinearBlendTarget),
    Unavailable {
        width: i32,
        height: i32,
    },
}

/// RGBA16F color buffer. Sampling is nearest: ES 3.0 does not filter this format.
#[derive(Debug)]
pub(super) struct LinearBlendTarget {
    pub(super) context: Rc<EglContextHandle>,
    pub(super) width: i32,
    pub(super) height: i32,
    pub(super) framebuffer_object: gl::GLuint,
    pub(super) texture: gl::GLuint,
}

impl LinearBlendTarget {
    pub(super) fn new(context: Rc<EglContextHandle>, width: i32, height: i32) -> Option<Self> {
        if width <= 0 || height <= 0 {
            return None;
        }
        let mut texture = 0;
        let mut framebuffer_object = 0;
        unsafe {
            gl::GenTextures(1, &mut texture);
            gl::BindTexture(gl::TEXTURE_2D as _, texture);
            gl::TexParameteri(gl::TEXTURE_2D as _, gl::TEXTURE_WRAP_S as _, gl::CLAMP_TO_EDGE);
            gl::TexParameteri(gl::TEXTURE_2D as _, gl::TEXTURE_WRAP_T as _, gl::CLAMP_TO_EDGE);
            gl::TexParameteri(gl::TEXTURE_2D as _, gl::TEXTURE_MIN_FILTER as _, gl::NEAREST as _);
            gl::TexParameteri(gl::TEXTURE_2D as _, gl::TEXTURE_MAG_FILTER as _, gl::NEAREST as _);
            super::drain_gl_errors();
            gl::TexImage2D(
                gl::TEXTURE_2D as _,
                0,
                gl::RGBA16F as _,
                width,
                height,
                0,
                gl::RGBA as _,
                gl::HALF_FLOAT as _,
                std::ptr::null(),
            );
            let tex_error = gl::GetError();
            gl::BindTexture(gl::TEXTURE_2D as _, 0);
            if tex_error != gl::NO_ERROR as gl::Enum {
                gl::DeleteTextures(1, &texture);
                super::drain_gl_errors();
                return None;
            }
            gl::GenFramebuffers(1, &mut framebuffer_object);
            gl::BindFramebuffer(gl::FRAMEBUFFER as _, framebuffer_object);
            gl::FramebufferTexture2D(
                gl::FRAMEBUFFER as _,
                gl::COLOR_ATTACHMENT0 as _,
                gl::TEXTURE_2D as _,
                texture,
                0,
            );
            let status = gl::CheckFramebufferStatus(gl::FRAMEBUFFER as _);
            gl::BindFramebuffer(gl::FRAMEBUFFER as _, 0);
            if status != gl::FRAMEBUFFER_COMPLETE as gl::GLenum {
                gl::DeleteFramebuffers(1, &framebuffer_object);
                gl::DeleteTextures(1, &texture);
                super::drain_gl_errors();
                return None;
            }
        }
        Some(Self { context, width, height, framebuffer_object, texture })
    }
}

impl Drop for LinearBlendTarget {
    fn drop(&mut self) {
        let framebuffer_object = self.framebuffer_object;
        let texture = self.texture;
        if framebuffer_object != 0 || texture != 0 {
            self.context.with_current(|| unsafe {
                if framebuffer_object != 0 {
                    gl::DeleteFramebuffers(1, &framebuffer_object);
                }
                if texture != 0 {
                    gl::DeleteTextures(1, &texture);
                }
            });
            self.framebuffer_object = 0;
            self.texture = 0;
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct TextureProgram {
    pub(super) program: gl::Uint,
    pub(super) sampler_location: gl::Int,
    pub(super) transform_location: gl::Int,
    pub(super) tex_transform_location: gl::Int,
    pub(super) item_size_location: gl::Int,
    pub(super) clip_mode_location: gl::Int,
    pub(super) clip_outer_rect_location: gl::Int,
    pub(super) clip_inner_rect_location: gl::Int,
    pub(super) outer_corner_radius_location: gl::Int,
    pub(super) outer_rounding_power_location: gl::Int,
    pub(super) inner_corner_radius_location: gl::Int,
    pub(super) inner_rounding_power_location: gl::Int,
    pub(super) alpha_location: gl::Int,
    pub(super) opaque_sample_location: gl::Int,
    pub(super) color_matrix_0: gl::Int,
    pub(super) color_matrix_1: gl::Int,
    pub(super) color_matrix_2: gl::Int,
    pub(super) src_bt1886_lb_over_lw: gl::Int,
    pub(super) dst_bt1886_lb_over_lw: gl::Int,
    pub(super) src_power_exponent: gl::Int,
    pub(super) dst_power_exponent: gl::Int,
    pub(super) uv_sampler_location: gl::Int,
    pub(super) yuv_size_location: gl::Int,
    pub(super) yuv_site_location: gl::Int,
    pub(super) yuv_row0: gl::Int,
    pub(super) yuv_row1: gl::Int,
    pub(super) yuv_row2: gl::Int,
    pub(super) tonemap_max: gl::Int,
    pub(super) tonemap_dst_max: gl::Int,
    pub(super) tonemap_dst_peak: gl::Int,
    pub(super) tonemap_dst_min: gl::Int,
    pub(super) tonemap_dst_ref: gl::Int,
    pub(super) tonemap_to_lms_0: gl::Int,
    pub(super) tonemap_to_lms_1: gl::Int,
    pub(super) tonemap_to_lms_2: gl::Int,
    pub(super) tonemap_from_lms_0: gl::Int,
    pub(super) tonemap_from_lms_1: gl::Int,
    pub(super) tonemap_from_lms_2: gl::Int,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct BlurProgram {
    pub(super) program: gl::Uint,
    pub(super) position_location: gl::Uint,
    pub(super) texcoord_location: gl::Uint,
    pub(super) sampler_location: gl::Int,
    pub(super) halfpixel_location: gl::Int,
    pub(super) offset_location: gl::Int,
    pub(super) transform_location: gl::Int,
    pub(super) tex_transform_location: gl::Int,
    pub(super) item_size_location: gl::Int,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct BorderProgram {
    pub(super) program: gl::Uint,
    pub(super) position_location: gl::Uint,
    pub(super) transform_location: gl::Int,
    pub(super) item_size_location: gl::Int,
    pub(super) outer_rect_location: gl::Int,
    pub(super) inner_rect_location: gl::Int,
    pub(super) outer_corner_radius_location: gl::Int,
    pub(super) outer_rounding_power_location: gl::Int,
    pub(super) inner_corner_radius_location: gl::Int,
    pub(super) inner_rounding_power_location: gl::Int,
    pub(super) start_color_location: gl::Int,
    pub(super) end_color_location: gl::Int,
    pub(super) angle_location: gl::Int,
    pub(super) alpha_location: gl::Int,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct ShadowProgram {
    pub(super) program: gl::Uint,
    pub(super) position_location: gl::Uint,
    pub(super) transform_location: gl::Int,
    pub(super) item_size_location: gl::Int,
    pub(super) shadow_color_location: gl::Int,
    pub(super) inner_rect_location: gl::Int,
    pub(super) corner_radius_location: gl::Int,
    pub(super) rounding_power_location: gl::Int,
    pub(super) shadow_range_location: gl::Int,
    pub(super) shadow_power_location: gl::Int,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct DownsampleProgram {
    pub(super) program: gl::Uint,
    pub(super) position_location: gl::Uint,
    pub(super) tex_location: gl::Int,
    pub(super) src_size_location: gl::Int,
    pub(super) dst_size_location: gl::Int,
    pub(super) axis_location: gl::Int,
    pub(super) filter_location: gl::Int,
    pub(super) encode_tf_location: gl::Int,
    pub(super) dst_bt1886_lb_over_lw: gl::Int,
    pub(super) dst_power_exponent: gl::Int,
}

#[derive(Debug)]
pub(super) struct SupersampleTargets {
    pub(super) full: LinearBlendTarget,
    pub(super) horiz: LinearBlendTarget,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub(super) struct GlesTextureProgramKey {
    pub(super) pipeline: TexturePipelineKey,
    pub(super) external: bool,
}

pub(super) const MAX_GLES_BLUR_POOL_ENTRIES: usize = 16;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) struct BlurScratchKey {
    pub(super) format: super::offscreen::TextureBufferFormat,
    pub(super) width: i32,
    pub(super) height: i32,
    pub(super) iterations: u8,
}

#[derive(Debug)]
pub(super) struct BlurScratchPyramid {
    pub(super) levels: Vec<super::offscreen::TextureFrameBuffer>,
}

/// Programs compiled once per GLES device and shared by that device's swapchain buffers.
#[derive(Debug)]
pub(super) struct GlesPrograms {
    pub(super) texture: RefCell<HashMap<GlesTextureProgramKey, Result<TextureProgram, String>>>,
    pub(super) blur_down: RefCell<Option<Result<BlurProgram, String>>>,
    pub(super) blur_up: RefCell<Option<Result<BlurProgram, String>>>,
    pub(super) border: RefCell<Option<Result<BorderProgram, String>>>,
    pub(super) shadow: RefCell<Option<Result<ShadowProgram, String>>>,
    pub(super) downsample_programs: RefCell<HashMap<u32, Result<DownsampleProgram, String>>>,
    pub(super) supersample_targets: RefCell<Option<SupersampleTargets>>,
    pub(super) dim: RefCell<Option<Rc<GlTexture>>>,
    pub(super) blur_targets:
        RefCell<crate::render::BoundedLruCache<BlurScratchKey, BlurScratchPyramid>>,
}

impl GlesPrograms {
    pub(super) fn new() -> Self {
        Self {
            texture: RefCell::new(HashMap::new()),
            blur_down: RefCell::new(None),
            blur_up: RefCell::new(None),
            border: RefCell::new(None),
            shadow: RefCell::new(None),
            downsample_programs: RefCell::new(HashMap::new()),
            supersample_targets: RefCell::new(None),
            dim: RefCell::new(None),
            blur_targets: RefCell::new(crate::render::BoundedLruCache::new(
                MAX_GLES_BLUR_POOL_ENTRIES,
            )),
        }
    }

    pub(super) fn take_blur_scratch(&self, key: BlurScratchKey) -> Option<BlurScratchPyramid> {
        self.blur_targets.borrow_mut().remove(&key)
    }

    pub(super) fn return_blur_scratch(&self, key: BlurScratchKey, pyramid: BlurScratchPyramid) {
        self.blur_targets.borrow_mut().insert(key, pyramid);
    }

    pub(super) fn clear_blur_targets(&self) {
        self.blur_targets.borrow_mut().clear();
    }

    /// Delete GL objects while this device's context is current.
    pub(super) fn destroy_gl(&self) {
        for program in self.texture.borrow_mut().drain() {
            if let (_, Ok(program)) = program {
                unsafe { gl::DeleteProgram(program.program) };
            }
        }
        if let Some(Ok(program)) = self.blur_down.borrow_mut().take() {
            unsafe { gl::DeleteProgram(program.program) };
        }
        if let Some(Ok(program)) = self.blur_up.borrow_mut().take() {
            unsafe { gl::DeleteProgram(program.program) };
        }
        if let Some(Ok(program)) = self.border.borrow_mut().take() {
            unsafe { gl::DeleteProgram(program.program) };
        }
        if let Some(Ok(program)) = self.shadow.borrow_mut().take() {
            unsafe { gl::DeleteProgram(program.program) };
        }
        for (_, program) in self.downsample_programs.borrow_mut().drain() {
            if let Ok(program) = program {
                unsafe { gl::DeleteProgram(program.program) };
            }
        }
        self.supersample_targets.borrow_mut().take();
        self.dim.borrow_mut().take();
        self.clear_blur_targets();
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashSet, rc::Rc};

    use super::{super::offscreen::TextureBufferFormat, BlurScratchKey, GlesPrograms};

    #[test]
    fn one_device_shares_its_program_cache_across_swapchain_buffers() {
        let programs = Rc::new(GlesPrograms::new());
        let first_buffer = Rc::clone(&programs);
        let second_buffer = Rc::clone(&programs);

        assert!(Rc::ptr_eq(&first_buffer, &second_buffer));
    }

    #[test]
    fn blur_scratch_key_distinguishes_format_and_dimensions() {
        let k_rgba8 = BlurScratchKey {
            format: TextureBufferFormat::Rgba8,
            width: 100,
            height: 50,
            iterations: 1,
        };
        let k_rgba8_same = BlurScratchKey {
            format: TextureBufferFormat::Rgba8,
            width: 100,
            height: 50,
            iterations: 1,
        };
        let k_rgb10 = BlurScratchKey {
            format: TextureBufferFormat::Rgb10A2,
            width: 100,
            height: 50,
            iterations: 1,
        };
        let k_rgba16f = BlurScratchKey {
            format: TextureBufferFormat::Rgba16f,
            width: 100,
            height: 50,
            iterations: 1,
        };
        let k_diff_w = BlurScratchKey {
            format: TextureBufferFormat::Rgba8,
            width: 101,
            height: 50,
            iterations: 1,
        };
        let k_diff_h = BlurScratchKey {
            format: TextureBufferFormat::Rgba8,
            width: 100,
            height: 51,
            iterations: 1,
        };
        let k_diff_iter = BlurScratchKey {
            format: TextureBufferFormat::Rgba8,
            width: 100,
            height: 50,
            iterations: 2,
        };

        assert_eq!(k_rgba8, k_rgba8_same);
        let mut set = HashSet::new();
        for key in [k_rgba8, k_rgba8_same, k_rgb10, k_rgba16f, k_diff_w, k_diff_h, k_diff_iter] {
            set.insert(key);
        }
        assert_eq!(set.len(), 6);
    }
}
