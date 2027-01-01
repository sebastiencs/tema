use std::{cell::Cell, ffi::CStr, os::fd::AsRawFd, rc::Rc, sync::Mutex};

use khronos_types::{egl, gl};

use {
    super::gbm::{GbmAllocator, GbmBo, GbmError},
    crate::wayland::proto::DRM_FORMAT_MOD_INVALID,
};

const EGL_PLATFORM_GBM_KHR: egl::EGLenum = 0x31D7;
const MAX_DMABUF_PLANES: usize = 4;

static PROCS_LOADED: Mutex<bool> = Mutex::new(false);

#[derive(Debug, thiserror::Error)]
pub enum EglError {
    #[error("failed to load EGL/GL entry point: {0}")]
    LoadProc(&'static str),
    #[error("EGL {op} failed: {error:?}")]
    EglCall { op: &'static str, error: egl::Error },
    #[error("missing required EGL extension: {0}")]
    MissingExtension(&'static str),
    #[error("no suitable EGL config for GLES 3.0")]
    NoConfig,
    #[error("GBM error during EGL import: {0}")]
    Gbm(#[from] GbmError),
    #[error("DMA-BUF buffer has {0} planes (max {MAX_DMABUF_PLANES})")]
    TooManyPlanes(usize),
    #[error("invalid render target dimensions {width}x{height}")]
    InvalidDimensions { width: u32, height: u32 },
    #[error("GL {op} failed with error {code:#x}")]
    GlCall { op: &'static str, code: gl::GLenum },
    #[error("EGLImage framebuffer incomplete: {0:#x}")]
    FramebufferIncomplete(gl::GLenum),
    #[error("EGL context is no longer alive")]
    ContextNotAlive,
}

fn has_extension_token(extensions: &str, wanted: &str) -> bool {
    extensions
        .split_ascii_whitespace()
        .any(|token| token == wanted)
}

fn egl_vendor_supports_implicit_sync_flush(vendor: &str) -> bool {
    vendor.contains("Mesa")
}

fn last_egl_error() -> egl::Error {
    match unsafe { egl::GetError() as _ } {
        egl::SUCCESS | egl::BAD_PARAMETER => egl::Error::BadParameter,
        egl::NOT_INITIALIZED => egl::Error::NotInitialized,
        egl::BAD_ACCESS => egl::Error::BadAccess,
        egl::BAD_ALLOC => egl::Error::BadAlloc,
        egl::BAD_ATTRIBUTE => egl::Error::BadAttribute,
        egl::BAD_CONTEXT => egl::Error::BadContext,
        egl::BAD_CONFIG => egl::Error::BadConfig,
        egl::BAD_CURRENT_SURFACE => egl::Error::BadCurrentSurface,
        egl::BAD_DISPLAY => egl::Error::BadDisplay,
        egl::BAD_SURFACE => egl::Error::BadSurface,
        egl::BAD_MATCH => egl::Error::BadMatch,
        egl::BAD_NATIVE_PIXMAP => egl::Error::BadNativePixmap,
        egl::BAD_NATIVE_WINDOW => egl::Error::BadNativeWindow,
        egl::CONTEXT_LOST => egl::Error::ContextLost,
        _ => egl::Error::BadParameter,
    }
}

fn drain_gl_errors() {
    for _ in 0..16 {
        if unsafe { gl::GetError() } == gl::NO_ERROR as gl::GLenum {
            break;
        }
    }
}

fn load_procs() -> Result<(), EglError> {
    let mut loaded = PROCS_LOADED.lock().expect("EGL proc loader lock");
    if *loaded {
        return Ok(());
    }

    let get_addr = |s: &CStr| unsafe {
        let ptr = egl::GetProcAddress(s.as_ptr());
        if ptr.is_null() {
            None
        } else {
            Some(ptr)
        }
    };

    type LoaderFn =
        unsafe fn(fn(&CStr) -> Option<*mut std::ffi::c_void>) -> Option<*mut std::ffi::c_void>;
    let loaders: [(&'static str, LoaderFn); 17] = [
        ("eglCreateImageKHR", egl::load::CreateImageKHR),
        ("eglDestroyImageKHR", egl::load::DestroyImageKHR),
        ("glEGLImageTargetRenderbufferStorageOES", gl::load::EGLImageTargetRenderbufferStorageOES),
        ("glEGLImageTargetTexture2DOES", gl::load::EGLImageTargetTexture2DOES),
        ("glGenFramebuffers", gl::load::GenFramebuffers),
        ("glBindFramebuffer", gl::load::BindFramebuffer),
        ("glFramebufferRenderbuffer", gl::load::FramebufferRenderbuffer),
        ("glFramebufferTexture2D", gl::load::FramebufferTexture2D),
        ("glCheckFramebufferStatus", gl::load::CheckFramebufferStatus),
        ("glDeleteFramebuffers", gl::load::DeleteFramebuffers),
        ("glGenRenderbuffers", gl::load::GenRenderbuffers),
        ("glBindRenderbuffer", gl::load::BindRenderbuffer),
        ("glDeleteRenderbuffers", gl::load::DeleteRenderbuffers),
        ("glGenVertexArrays", gl::load::GenVertexArrays),
        ("glBindVertexArray", gl::load::BindVertexArray),
        ("glDeleteVertexArrays", gl::load::DeleteVertexArrays),
        ("glBlendEquation", gl::load::BlendEquation),
    ];

    for (name, loader) in loaders {
        let entry = unsafe { loader(get_addr) };
        if entry.is_none() {
            return Err(EglError::LoadProc(name));
        }
    }

    *loaded = true;
    Ok(())
}

#[derive(Debug)]
pub(crate) struct EglContextHandle {
    display: egl::EGLDisplay,
    context: egl::EGLContext,
    alive: Cell<bool>,
    // Declared last so `Drop::drop` runs `eglDestroyContext` + `eglTerminate`
    // BEFORE `GbmAllocator` calls `gbm_device_destroy`.
    _gbm: Rc<GbmAllocator>,
}

impl EglContextHandle {
    pub(crate) fn is_alive(&self) -> bool {
        self.alive.get()
    }

    pub(crate) fn destroy_image(&self, image: egl::EGLImageKHR) {
        if !image.is_null() && self.is_alive() {
            unsafe {
                let _ = egl::DestroyImageKHR(self.display, image);
            }
        }
    }

    pub(crate) fn make_current(&self) -> Result<(), EglError> {
        if !self.alive.get() || self.display == egl::NO_DISPLAY || self.context == egl::NO_CONTEXT {
            return Err(EglError::ContextNotAlive);
        }
        let cur_ctx = unsafe { egl::GetCurrentContext() };
        let cur_disp = unsafe { egl::GetCurrentDisplay() };
        if cur_ctx == self.context && cur_disp == self.display {
            return Ok(());
        }
        let ok = unsafe {
            egl::MakeCurrent(self.display, egl::NO_SURFACE, egl::NO_SURFACE, self.context)
        };
        if ok != egl::TRUE as egl::EGLBoolean {
            return Err(EglError::EglCall { op: "eglMakeCurrent", error: last_egl_error() });
        }
        Ok(())
    }

    pub(crate) fn with_current(&self, f: impl FnOnce()) {
        if !self.alive.get() || self.display == egl::NO_DISPLAY || self.context == egl::NO_CONTEXT {
            return;
        }
        let prev_ctx = unsafe { egl::GetCurrentContext() };
        let prev_display = unsafe { egl::GetCurrentDisplay() };
        if prev_ctx == self.context && prev_display == self.display {
            f();
            return;
        }
        let prev_draw = if prev_ctx != egl::NO_CONTEXT {
            unsafe { egl::GetCurrentSurface(egl::DRAW) }
        } else {
            egl::NO_SURFACE
        };
        let prev_read = if prev_ctx != egl::NO_CONTEXT {
            unsafe { egl::GetCurrentSurface(egl::READ) }
        } else {
            egl::NO_SURFACE
        };
        if self.make_current().is_ok() {
            f();
            unsafe {
                if prev_display != egl::NO_DISPLAY && prev_ctx != egl::NO_CONTEXT {
                    let _ = egl::MakeCurrent(prev_display, prev_draw, prev_read, prev_ctx);
                } else {
                    let _ = egl::MakeCurrent(
                        self.display,
                        egl::NO_SURFACE,
                        egl::NO_SURFACE,
                        egl::NO_CONTEXT,
                    );
                }
            }
        }
    }
}

impl Drop for EglContextHandle {
    fn drop(&mut self) {
        self.alive.set(false);
        let own_display = self.display;
        if own_display == egl::NO_DISPLAY {
            self.context = egl::NO_CONTEXT;
            return;
        }

        let cur_ctx = unsafe { egl::GetCurrentContext() };
        let cur_disp = unsafe { egl::GetCurrentDisplay() };
        if cur_disp == own_display || (self.context != egl::NO_CONTEXT && cur_ctx == self.context) {
            unsafe {
                let _ = egl::MakeCurrent(
                    own_display,
                    egl::NO_SURFACE,
                    egl::NO_SURFACE,
                    egl::NO_CONTEXT,
                );
            }
        }
        if self.context != egl::NO_CONTEXT {
            unsafe {
                let _ = egl::DestroyContext(own_display, self.context);
            }
            self.context = egl::NO_CONTEXT;
        }
        unsafe {
            let _ = egl::Terminate(own_display);
        }
        self.display = egl::NO_DISPLAY;
        unsafe {
            let _ = egl::ReleaseThread();
        }
    }
}

#[derive(Debug)]
pub struct EglContext {
    handle: Rc<EglContextHandle>,
    supports_dmabuf_modifiers: bool,
    prefer_implicit_sync_flush: bool,
}

impl EglContext {
    pub fn new(gbm: Rc<GbmAllocator>) -> Result<Self, EglError> {
        if unsafe { egl::BindAPI(egl::OPENGL_ES_API as egl::EGLenum) }
            != egl::TRUE as egl::EGLBoolean
        {
            return Err(EglError::EglCall { op: "eglBindAPI", error: last_egl_error() });
        }

        let attrib_list = [egl::NONE as egl::EGLAttrib];
        let display = unsafe {
            egl::GetPlatformDisplay(EGL_PLATFORM_GBM_KHR, gbm.raw_device(), attrib_list.as_ptr())
        };
        if display == egl::NO_DISPLAY {
            return Err(EglError::EglCall { op: "eglGetPlatformDisplay", error: last_egl_error() });
        }

        let (mut major, mut minor) = (0, 0);
        if unsafe { egl::Initialize(display, &mut major, &mut minor) }
            != egl::TRUE as egl::EGLBoolean
        {
            return Err(EglError::EglCall { op: "eglInitialize", error: last_egl_error() });
        }

        // Owned immediately so any early `?` runs `eglDestroyContext` + `eglTerminate`
        // before `gbm` is dropped.
        let mut handle = EglContextHandle {
            display,
            context: egl::NO_CONTEXT,
            alive: Cell::new(false),
            _gbm: gbm,
        };

        let ext_ptr = unsafe { egl::QueryString(display, egl::EXTENSIONS) };
        if ext_ptr.is_null() {
            return Err(EglError::EglCall { op: "eglQueryString", error: last_egl_error() });
        }
        let exts = unsafe { CStr::from_ptr(ext_ptr) }.to_string_lossy();

        for required in
            ["EGL_KHR_surfaceless_context", "EGL_KHR_image_base", "EGL_EXT_image_dma_buf_import"]
        {
            if !has_extension_token(&exts, required) {
                return Err(EglError::MissingExtension(required));
            }
        }

        let supports_dmabuf_modifiers =
            has_extension_token(&exts, "EGL_EXT_image_dma_buf_import_modifiers");
        let vendor_ptr = unsafe { egl::QueryString(display, egl::VENDOR) };
        let prefer_implicit_sync_flush = if vendor_ptr.is_null() {
            false
        } else {
            egl_vendor_supports_implicit_sync_flush(
                &unsafe { CStr::from_ptr(vendor_ptr) }.to_string_lossy(),
            )
        };

        let config = if has_extension_token(&exts, "EGL_KHR_no_config_context") {
            egl::NO_CONFIG_KHR
        } else {
            Self::find_gles3_config(display)?
        };

        let ctx_attribs = [egl::CONTEXT_CLIENT_VERSION, 3, egl::NONE];
        let context =
            unsafe { egl::CreateContext(display, config, egl::NO_CONTEXT, ctx_attribs.as_ptr()) };
        if context == egl::NO_CONTEXT {
            return Err(EglError::EglCall { op: "eglCreateContext", error: last_egl_error() });
        }
        handle.context = context;

        if unsafe { egl::MakeCurrent(display, egl::NO_SURFACE, egl::NO_SURFACE, context) }
            != egl::TRUE as egl::EGLBoolean
        {
            return Err(EglError::EglCall { op: "eglMakeCurrent", error: last_egl_error() });
        }
        load_procs()?;
        handle.alive.set(true);

        Ok(Self {
            handle: Rc::new(handle),
            supports_dmabuf_modifiers,
            prefer_implicit_sync_flush,
        })
    }

    fn find_gles3_config(display: egl::EGLDisplay) -> Result<egl::EGLConfig, EglError> {
        let mut total = 0;
        if unsafe { egl::GetConfigs(display, std::ptr::null_mut(), 0, &mut total) }
            != egl::TRUE as egl::EGLBoolean
        {
            return Err(EglError::EglCall { op: "eglGetConfigs", error: last_egl_error() });
        }
        if total <= 0 {
            return Err(EglError::NoConfig);
        }

        let mut configs = vec![std::ptr::null_mut(); total as usize];
        let mut count = 0;
        if unsafe { egl::GetConfigs(display, configs.as_mut_ptr(), total, &mut count) }
            != egl::TRUE as egl::EGLBoolean
        {
            return Err(EglError::EglCall { op: "eglGetConfigs", error: last_egl_error() });
        }
        if count <= 0 {
            return Err(EglError::NoConfig);
        }
        configs.truncate((count as usize).min(configs.len()));

        for cfg in configs {
            let mut renderable = 0;
            if unsafe { egl::GetConfigAttrib(display, cfg, egl::RENDERABLE_TYPE, &mut renderable) }
                == egl::TRUE as egl::EGLBoolean
                && (renderable & egl::OPENGL_ES3_BIT) != 0
            {
                return Ok(cfg);
            }
        }

        Err(EglError::NoConfig)
    }

    #[allow(dead_code)] // Used by GlesTexture / GlesRenderer in Phase 4.
    pub(crate) fn handle(&self) -> Rc<EglContextHandle> {
        Rc::clone(&self.handle)
    }

    pub fn make_current(&self) -> Result<(), EglError> {
        self.handle.make_current()
    }

    fn create_dmabuf_image(&self, bo: &GbmBo) -> Result<egl::EGLImageKHR, EglError> {
        let width_i32 = i32::try_from(bo.width())
            .map_err(|_| EglError::InvalidDimensions { width: bo.width(), height: bo.height() })?;
        let height_i32 = i32::try_from(bo.height())
            .map_err(|_| EglError::InvalidDimensions { width: bo.width(), height: bo.height() })?;

        let planes = bo.export_planes()?;
        if planes.len() > MAX_DMABUF_PLANES {
            return Err(EglError::TooManyPlanes(planes.len()));
        }

        struct PlaneKey {
            fd: egl::EGLint,
            offset: egl::EGLint,
            pitch: egl::EGLint,
            modifier_lo: egl::EGLint,
            modifier_hi: egl::EGLint,
        }
        const PLANE_KEYS: [PlaneKey; MAX_DMABUF_PLANES] = [
            PlaneKey {
                fd: egl::DMA_BUF_PLANE0_FD_EXT,
                offset: egl::DMA_BUF_PLANE0_OFFSET_EXT,
                pitch: egl::DMA_BUF_PLANE0_PITCH_EXT,
                modifier_lo: egl::DMA_BUF_PLANE0_MODIFIER_LO_EXT,
                modifier_hi: egl::DMA_BUF_PLANE0_MODIFIER_HI_EXT,
            },
            PlaneKey {
                fd: egl::DMA_BUF_PLANE1_FD_EXT,
                offset: egl::DMA_BUF_PLANE1_OFFSET_EXT,
                pitch: egl::DMA_BUF_PLANE1_PITCH_EXT,
                modifier_lo: egl::DMA_BUF_PLANE1_MODIFIER_LO_EXT,
                modifier_hi: egl::DMA_BUF_PLANE1_MODIFIER_HI_EXT,
            },
            PlaneKey {
                fd: egl::DMA_BUF_PLANE2_FD_EXT,
                offset: egl::DMA_BUF_PLANE2_OFFSET_EXT,
                pitch: egl::DMA_BUF_PLANE2_PITCH_EXT,
                modifier_lo: egl::DMA_BUF_PLANE2_MODIFIER_LO_EXT,
                modifier_hi: egl::DMA_BUF_PLANE2_MODIFIER_HI_EXT,
            },
            PlaneKey {
                fd: egl::DMA_BUF_PLANE3_FD_EXT,
                offset: egl::DMA_BUF_PLANE3_OFFSET_EXT,
                pitch: egl::DMA_BUF_PLANE3_PITCH_EXT,
                modifier_lo: egl::DMA_BUF_PLANE3_MODIFIER_LO_EXT,
                modifier_hi: egl::DMA_BUF_PLANE3_MODIFIER_HI_EXT,
            },
        ];

        let modifier = bo.modifier();
        let include_modifiers =
            self.supports_dmabuf_modifiers && modifier != DRM_FORMAT_MOD_INVALID;

        let mut attribs = Vec::<egl::EGLint>::with_capacity(10 + planes.len() * 10);
        attribs.extend([
            egl::WIDTH,
            width_i32,
            egl::HEIGHT,
            height_i32,
            egl::LINUX_DRM_FOURCC_EXT,
            bo.fourcc() as egl::EGLint,
            egl::IMAGE_PRESERVED_KHR,
            egl::TRUE as egl::EGLint,
        ]);
        for (key, plane) in PLANE_KEYS.iter().zip(planes.iter()) {
            attribs.extend([
                key.fd,
                plane.fd.as_raw_fd() as egl::EGLint,
                key.offset,
                plane.offset as egl::EGLint,
                key.pitch,
                plane.stride as egl::EGLint,
            ]);
            if include_modifiers {
                attribs.extend([
                    key.modifier_lo,
                    (modifier as u32) as egl::EGLint,
                    key.modifier_hi,
                    ((modifier >> 32) as u32) as egl::EGLint,
                ]);
            }
        }
        attribs.push(egl::NONE);

        let image = unsafe {
            egl::CreateImageKHR(
                self.handle.display,
                egl::NO_CONTEXT,
                egl::LINUX_DMA_BUF_EXT as egl::EGLenum,
                std::ptr::null_mut(),
                attribs.as_ptr(),
            )
        };
        // Exported plane fds were duped/imported by EGL during eglCreateImageKHR.
        drop(planes);

        if image == egl::NO_IMAGE_KHR {
            return Err(EglError::EglCall { op: "eglCreateImageKHR", error: last_egl_error() });
        }

        Ok(image)
    }

    pub(crate) fn import_dmabuf_texture(
        &self,
        bo: &GbmBo,
    ) -> Result<(gl::GLuint, egl::EGLImageKHR), EglError> {
        self.make_current()?;
        let image = self.create_dmabuf_image(bo)?;

        let mut texture: gl::GLuint = 0;
        let tex_err = unsafe {
            gl::GenTextures(1, &mut texture);
            gl::BindTexture(gl::TEXTURE_2D as _, texture);
            gl::TexParameteri(gl::TEXTURE_2D as _, gl::TEXTURE_MIN_FILTER as _, gl::LINEAR as _);
            gl::TexParameteri(gl::TEXTURE_2D as _, gl::TEXTURE_MAG_FILTER as _, gl::LINEAR as _);
            gl::TexParameteri(gl::TEXTURE_2D as _, gl::TEXTURE_WRAP_S as _, gl::CLAMP_TO_EDGE);
            gl::TexParameteri(gl::TEXTURE_2D as _, gl::TEXTURE_WRAP_T as _, gl::CLAMP_TO_EDGE);
            drain_gl_errors();
            gl::EGLImageTargetTexture2DOES(gl::TEXTURE_2D as _, image);
            let err = gl::GetError();
            gl::BindTexture(gl::TEXTURE_2D as _, 0);
            err
        };

        if tex_err != gl::NO_ERROR as gl::GLenum {
            unsafe {
                gl::DeleteTextures(1, &texture);
            }
            self.handle.destroy_image(image);
            return Err(EglError::GlCall { op: "glEGLImageTargetTexture2DOES", code: tex_err });
        }

        Ok((texture, image))
    }

    pub fn import_render_target(&self, bo: &GbmBo) -> Result<EglRenderTarget, EglError> {
        self.make_current()?;
        let image = self.create_dmabuf_image(bo)?;

        let mut rbo: gl::GLuint = 0;
        let rbo_err = unsafe {
            drain_gl_errors();
            gl::GenRenderbuffers(1, &mut rbo);
            gl::BindRenderbuffer(gl::RENDERBUFFER as _, rbo);
            gl::EGLImageTargetRenderbufferStorageOES(gl::RENDERBUFFER as _, image);
            let err = gl::GetError();
            gl::BindRenderbuffer(gl::RENDERBUFFER as _, 0);
            err
        };
        if rbo_err != gl::NO_ERROR as gl::GLenum {
            unsafe {
                gl::DeleteRenderbuffers(1, &rbo);
                let _ = egl::DestroyImageKHR(self.handle.display, image);
            }
            return Err(EglError::GlCall {
                op: "glEGLImageTargetRenderbufferStorageOES",
                code: rbo_err,
            });
        }

        let mut fbo: gl::GLuint = 0;
        let status = unsafe {
            gl::GenFramebuffers(1, &mut fbo);
            gl::BindFramebuffer(gl::FRAMEBUFFER as _, fbo);
            gl::FramebufferRenderbuffer(
                gl::FRAMEBUFFER as _,
                gl::COLOR_ATTACHMENT0 as _,
                gl::RENDERBUFFER as _,
                rbo,
            );
            let status = gl::CheckFramebufferStatus(gl::FRAMEBUFFER as _);
            gl::BindFramebuffer(gl::FRAMEBUFFER as _, 0);
            status
        };
        if status != gl::FRAMEBUFFER_COMPLETE as gl::GLenum {
            unsafe {
                gl::DeleteFramebuffers(1, &fbo);
                gl::DeleteRenderbuffers(1, &rbo);
                let _ = egl::DestroyImageKHR(self.handle.display, image);
            }
            return Err(EglError::FramebufferIncomplete(status));
        }

        Ok(EglRenderTarget {
            context: Rc::clone(&self.handle),
            fbo,
            rbo,
            image,
            width: bo.width(),
            height: bo.height(),
        })
    }

    pub fn finish(&self) {
        if self.make_current().is_ok() {
            if self.prefer_implicit_sync_flush {
                unsafe { gl::Flush() };
            } else {
                unsafe { gl::Finish() };
            }
        }
    }
}

#[derive(Debug)]
pub struct EglRenderTarget {
    context: Rc<EglContextHandle>,
    fbo: gl::GLuint,
    rbo: gl::GLuint,
    image: egl::EGLImageKHR,
    width: u32,
    height: u32,
}

impl EglRenderTarget {
    pub fn fbo(&self) -> gl::GLuint {
        self.fbo
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }
}

impl Drop for EglRenderTarget {
    fn drop(&mut self) {
        if self.fbo != 0 || self.rbo != 0 {
            let fbo = self.fbo;
            let rbo = self.rbo;
            self.context.with_current(|| unsafe {
                if fbo != 0 {
                    gl::DeleteFramebuffers(1, &fbo);
                }
                if rbo != 0 {
                    gl::DeleteRenderbuffers(1, &rbo);
                }
            });
            self.fbo = 0;
            self.rbo = 0;
        }
        if !self.image.is_null() {
            self.context.destroy_image(self.image);
            self.image = std::ptr::null_mut();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn egl_vendor_supports_implicit_sync_flush_matches_mesa_only() {
        assert!(egl_vendor_supports_implicit_sync_flush("Mesa Project"));
        assert!(egl_vendor_supports_implicit_sync_flush("Mesa/X.org"));
        assert!(!egl_vendor_supports_implicit_sync_flush("NVIDIA Corporation"));
        assert!(!egl_vendor_supports_implicit_sync_flush("ARM"));
        assert!(!egl_vendor_supports_implicit_sync_flush(""));
    }
}
