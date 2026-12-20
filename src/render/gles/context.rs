use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    os::fd::{AsRawFd, IntoRawFd, OwnedFd},
    rc::Rc,
    time::Duration,
};

use {
    drm::buffer::DrmFourcc,
    khronos_types::{egl, gl},
};

use drm::control::Device;

use {
    super::{
        import::{EglFormat, EglImage, EglModifier, OpenGlFormat},
        loader::{EGL, EGL_PLATFORM_GBM_KHR},
        resources::{EglFrameBuffer, EglRenderBuffer, GlesPrograms},
        sync::{EGL_SYNC_NATIVE_FENCE_ANDROID, EGL_SYNC_NATIVE_FENCE_FD_ANDROID},
    },
    crate::{
        dmabuf::DmaBuf,
        drm::{known_format, DrmFd, Format, Modifier},
        gbm::GbmDevice,
        render::{RenderDeviceId, RendererError},
    },
};

#[derive(Debug)]
pub struct EglContext {
    egl: EGL,
    display: egl::EGLDisplay,
    extensions: BTreeSet<String>,
    config: egl::EGLConfig,
    context: egl::EGLContext,
    formats: HashMap<DrmFourcc, EglFormat>,
    pub opengl_formats: HashMap<DrmFourcc, OpenGlFormat>,
    opengl_extensions: BTreeSet<String>,
    device_id: RenderDeviceId,
    /// `3` when the driver created an OpenGL ES 3 context, otherwise `2`.
    pub(super) client_version: i32,
    supports_unpack_row_length: bool,
    supports_read_format_bgra: bool,
    pub(super) programs: Rc<GlesPrograms>,
}

impl EglContext {
    pub fn device_id(&self) -> RenderDeviceId {
        self.device_id
    }

    pub fn bind(&self) {
        let _ = self
            .egl
            .make_current(self.display, None, None, Some(self.context));
    }

    pub fn make(egl: &EGL, gbm: &GbmDevice) -> Result<Self, String> {
        let display = egl
            .get_platform_display(EGL_PLATFORM_GBM_KHR, gbm.gbm_device, &[egl::NONE as _])
            .map_err(|error| format!("platform display: {error:?}"))?;
        let (_major, _minor) = egl
            .initialize(display)
            .map_err(|error| format!("eglInitialize: {error:?}"))?;

        let mut context = None;
        let mut made_current = false;
        let result = Self::make_initialized(egl, display, &mut context, &mut made_current);
        if result.is_err() {
            if made_current {
                let _ = egl.make_current(display, None, None, None);
            }
            if let Some(ctx) = context {
                unsafe { egl::DestroyContext(display, ctx) };
            }
            unsafe { egl::Terminate(display) };
        }
        result
    }

    fn make_initialized(
        egl: &EGL,
        display: egl::EGLDisplay,
        context_out: &mut Option<egl::EGLContext>,
        made_current: &mut bool,
    ) -> Result<Self, String> {
        let extensions = egl
            .query_string(Some(display), egl::EXTENSIONS)
            .map_err(|error| format!("EGL extensions: {error:?}"))?;
        let extensions: BTreeSet<String> = extensions
            .to_string_lossy()
            .trim()
            .split(' ')
            .map(|s| s.trim().to_string())
            .collect();
        for required in [
            "EGL_KHR_surfaceless_context",
            "EGL_KHR_image_base",
            "EGL_EXT_image_dma_buf_import",
            "EGL_EXT_image_dma_buf_import_modifiers",
        ] {
            if !extensions.contains(required) {
                return Err(format!("missing required EGL extension: {required}"));
            }
        }

        let Some(config) = Self::find_config_xrgb8888(egl, display)? else {
            return Err("no XRGB8888 EGL config".into());
        };

        let (context, client_version) = match egl.create_context(
            display,
            config,
            None,
            &[egl::CONTEXT_CLIENT_VERSION, 3, egl::NONE],
        ) {
            Ok(context) => (context, 3),
            Err(error) => {
                log::info!("EGL ES 3 context unavailable ({error:?}); using ES 2");
                let context = egl
                    .create_context(
                        display,
                        config,
                        None,
                        &[egl::CONTEXT_CLIENT_VERSION, 2, egl::NONE],
                    )
                    .map_err(|error| format!("eglCreateContext: {error:?}"))?;
                (context, 2)
            }
        };
        *context_out = Some(context);

        let formats = Self::query_formats(egl, &display)?;

        egl.make_current(display, None, None, Some(context))
            .map_err(|error| format!("eglMakeCurrent: {error:?}"))?;
        *made_current = true;

        let opengl_extensions = get_opengl_extensions()?;
        for required in ["GL_OES_EGL_image", "GL_EXT_texture_format_BGRA8888"] {
            if !opengl_extensions.contains(required) {
                return Err(format!("missing required GL extension: {required}"));
            }
        }

        let supports_unpack_row_length =
            client_version >= 3 || opengl_extensions.contains("GL_EXT_unpack_subimage");
        let supports_read_format_bgra = opengl_extensions.contains("GL_EXT_read_format_bgra");

        let opengl_formats = {
            let supports_external_only = opengl_extensions.contains("GL_OES_EGL_image_external");
            formats
                .iter()
                .filter(|(_, f)| !(f.implicit_external_only && !supports_external_only))
                .filter_map(|(drm, egl_format)| {
                    let mut read_modifiers = BTreeSet::new();
                    let mut write_modifiers = BTreeSet::new();
                    for modifier in egl_format.modifiers.values() {
                        if modifier.external_only && !supports_external_only {
                            continue;
                        }
                        if !modifier.external_only {
                            write_modifiers.insert(modifier.modifier);
                        }
                        read_modifiers.insert(modifier.modifier);
                    }
                    if read_modifiers.is_empty() && write_modifiers.is_empty() {
                        return None;
                    }
                    let opengl_format =
                        OpenGlFormat { format: egl_format.format, read_modifiers, write_modifiers };
                    Some((*drm, opengl_format))
                })
                .collect::<HashMap<_, _>>()
        };

        let supports_native_render_fence = extensions.contains("EGL_KHR_fence_sync")
            && extensions.contains("EGL_ANDROID_native_fence_sync");
        log::info!("EGL native render fence support: {}", supports_native_render_fence);

        Ok(Self {
            egl: egl.clone(),
            display,
            extensions,
            config,
            context,
            formats,
            opengl_formats,
            opengl_extensions,
            device_id: RenderDeviceId::next(),
            client_version,
            supports_unpack_row_length,
            supports_read_format_bgra,
            programs: Rc::new(GlesPrograms::new()),
        })
    }

    pub fn import_dmabuf(&self, buf: &DmaBuf) -> Result<EglImage, RendererError> {
        let Some(egl_format) = self.formats.get(&buf.format.drm) else {
            return Err(RendererError::UnsupportedFormat);
        };
        let Some(egl_modifier) = egl_format.modifiers.get(&buf.modifier) else {
            return Err(RendererError::UnsupportedFormat);
        };

        struct PlaneKey {
            fd: egl::Int,
            offset: egl::Int,
            pitch: egl::Int,
            modifier_lo: egl::Int,
            modifier_hi: egl::Int,
        }
        const PLANE_KEYS: [PlaneKey; 4] = [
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

        let mut attribs = Vec::<egl::Int>::with_capacity(128);
        attribs.extend([egl::WIDTH, buf.width]);
        attribs.extend([egl::HEIGHT, buf.height]);
        attribs.extend([egl::LINUX_DRM_FOURCC_EXT, buf.format.drm as i32]);
        attribs.extend([egl::IMAGE_PRESERVED_KHR, egl::TRUE as i32]);
        for (key, plane) in PLANE_KEYS.iter().zip(buf.planes.iter()) {
            attribs.extend([key.fd, plane.fd.as_raw_fd() as egl::Int]);
            attribs.extend([key.pitch, plane.stride as i32]);
            attribs.extend([key.offset, plane.offset as i32]);
            if buf.modifier != Modifier::INVALID {
                attribs.extend([key.modifier_lo, buf.modifier.low() as i32]);
                attribs.extend([key.modifier_hi, buf.modifier.high() as i32]);
            }
        }
        attribs.push(egl::NONE);

        let image = self
            .egl
            .create_image_khr(self.display, egl::LINUX_DMA_BUF_EXT as _, &attribs)
            .map_err(|_| RendererError::ImportFailed)?;

        Ok(EglImage {
            display: self.display,
            image,
            external_only: egl_modifier.external_only,
            destroyed: false,
        })
    }

    /// Import NV12 or P010 as two single-plane `TEXTURE_2D` images.
    ///
    /// The buffer fourcc is not passed to EGL. Each plane uses `R8`/`GR88` or
    /// `R16`/`GR1616`, so the driver does not apply its own YCbCr matrix.
    pub fn import_yuv_dmabuf(&self, buf: &DmaBuf) -> Result<(EglImage, EglImage), RendererError> {
        let Some((luma, chroma)) = crate::drm::yuv_plane_fourccs(buf.format) else {
            return Err(RendererError::UnsupportedFormat);
        };
        if buf.planes.len() != 2 {
            return Err(RendererError::UnsupportedFormat);
        }
        let Some((chroma_width, chroma_height)) = yuv_chroma_dimensions(buf.width, buf.height)
        else {
            return Err(RendererError::UnsupportedFormat);
        };
        let luma =
            self.import_plane_image(luma, buf.width, buf.height, buf.modifier, &buf.planes[0])?;
        let chroma = self.import_plane_image(
            chroma,
            chroma_width,
            chroma_height,
            buf.modifier,
            &buf.planes[1],
        )?;
        Ok((luma, chroma))
    }

    fn import_plane_image(
        &self,
        fourcc: DrmFourcc,
        width: i32,
        height: i32,
        modifier: Modifier,
        plane: &crate::dmabuf::DmaBufPlane,
    ) -> Result<EglImage, RendererError> {
        let Some(egl_format) = self.formats.get(&fourcc) else {
            return Err(RendererError::UnsupportedFormat);
        };
        let Some(egl_modifier) = egl_format.modifiers.get(&modifier) else {
            return Err(RendererError::UnsupportedFormat);
        };
        if egl_modifier.external_only {
            return Err(RendererError::UnsupportedFormat);
        }
        let mut attribs = Vec::<egl::Int>::with_capacity(32);
        attribs.extend([egl::WIDTH, width]);
        attribs.extend([egl::HEIGHT, height]);
        attribs.extend([egl::LINUX_DRM_FOURCC_EXT, fourcc as i32]);
        attribs.extend([egl::IMAGE_PRESERVED_KHR, egl::TRUE as i32]);
        attribs.extend([egl::DMA_BUF_PLANE0_FD_EXT, plane.fd.as_raw_fd()]);
        attribs.extend([egl::DMA_BUF_PLANE0_PITCH_EXT, plane.stride as i32]);
        attribs.extend([egl::DMA_BUF_PLANE0_OFFSET_EXT, plane.offset as i32]);
        if modifier != Modifier::INVALID {
            attribs.extend([egl::DMA_BUF_PLANE0_MODIFIER_LO_EXT, modifier.low() as i32]);
            attribs.extend([egl::DMA_BUF_PLANE0_MODIFIER_HI_EXT, modifier.high() as i32]);
        }
        attribs.push(egl::NONE);
        let image = self
            .egl
            .create_image_khr(self.display, egl::LINUX_DMA_BUF_EXT as _, &attribs)
            .map_err(|_| RendererError::ImportFailed)?;
        Ok(EglImage {
            display: self.display,
            image,
            external_only: false,
            destroyed: false,
        })
    }

    pub fn make_fb_from_image(
        &self,
        image: &EglImage,
        dmabuf: &DmaBuf,
    ) -> Result<EglFrameBuffer, RendererError> {
        let render_buffer = self.make_render_buffer_from_image(image, dmabuf)?;
        render_buffer.make_framebuffer(Rc::clone(&self.programs))
    }

    pub fn wait_on_native_fence(
        &self,
        fence_fd: OwnedFd,
    ) -> Result<(), (egl::Error, Option<OwnedFd>)> {
        let sync = match self.egl.create_sync_khr(
            self.display,
            EGL_SYNC_NATIVE_FENCE_ANDROID,
            &[EGL_SYNC_NATIVE_FENCE_FD_ANDROID, fence_fd.as_raw_fd(), egl::NONE],
        ) {
            Ok(sync) => {
                let _ = fence_fd.into_raw_fd();
                sync
            }
            Err(error) => return Err((error, Some(fence_fd))),
        };
        let wait_result = self.egl.wait_sync_khr(self.display, sync, 0);
        let destroy_result = self.egl.destroy_sync_khr(self.display, sync);
        if let Err(error) = wait_result {
            let _ = destroy_result;
            return Err((error, None));
        }
        destroy_result.map_err(|error| (error, None))
    }

    pub fn make_render_buffer_from_image(
        &self,
        image: &EglImage,
        dmabuf: &DmaBuf,
    ) -> Result<EglRenderBuffer, RendererError> {
        let mut renderbuffer_object = 0;
        let (storage, gl_error) = unsafe {
            super::drain_gl_errors();
            gl::GenRenderbuffers(1, &mut renderbuffer_object);
            gl::BindRenderbuffer(gl::RENDERBUFFER as _, renderbuffer_object);
            let storage = self
                .egl
                .image_target_renderbuffer_storage_oes(gl::RENDERBUFFER as _, image.image);
            let gl_error = gl::GetError();
            gl::BindRenderbuffer(gl::RENDERBUFFER as _, 0);
            (storage, gl_error)
        };
        if storage.is_err() || gl_error != gl::NO_ERROR as gl::Enum {
            log::warn!(
                "GLES renderbuffer storage from an imported buffer failed: egl={storage:?} gl={gl_error:#x}"
            );
            unsafe { gl::DeleteRenderbuffers(1, &renderbuffer_object) };
            return Err(RendererError::TargetFailed);
        }

        Ok(EglRenderBuffer {
            egl: self.egl.clone(),
            display: self.display,
            width: dmabuf.width,
            height: dmabuf.height,
            format: dmabuf.format,
            device_id: self.device_id,
            renderbuffer_object,
        })
    }

    fn query_formats(
        egl: &EGL,
        display: &egl::Display,
    ) -> Result<HashMap<DrmFourcc, EglFormat>, String> {
        let formats = egl
            .query_dma_buf_formats_ext(*display)
            .map_err(|error| format!("eglQueryDmaBufFormatsEXT: {error:?}"))?;

        let mut result = HashMap::new();
        for fmt in formats {
            let Some(fourcc) = DrmFourcc::try_from(fmt as u32).ok() else {
                continue;
            };
            let Some(format) = known_format(fourcc) else {
                continue;
            };
            let (modifiers, external_only) = Self::query_modifiers(egl, display, fmt, format)?;
            result.insert(
                format.drm,
                EglFormat { format, implicit_external_only: external_only, modifiers },
            );
        }
        Ok(result)
    }

    fn query_modifiers(
        egl: &EGL,
        display: &egl::Display,
        gl_format: egl::Int,
        format: &Format,
    ) -> Result<(BTreeMap<Modifier, EglModifier>, bool), String> {
        const INVALID_MODIFIER: u64 = 0x00ff_ffff_ffff_ffff;

        let (modifiers, external_only) = egl
            .query_dma_buf_modifiers_ext(*display, gl_format)
            .map_err(|error| format!("eglQueryDmaBufModifiersEXT: {error:?}"))?;

        let mut map = modifiers
            .iter()
            .copied()
            .zip(external_only)
            .map(|(modifier, external_only)| {
                (
                    modifier,
                    EglModifier {
                        modifier,
                        external_only: external_only == egl::TRUE as egl::Boolean,
                    },
                )
            })
            .collect::<BTreeMap<_, _>>();

        let mut external_only = format.external_only_guess;
        if !modifiers.is_empty() {
            external_only = map.values().any(|m| m.external_only);
        }

        map.insert(Modifier::INVALID, EglModifier { modifier: Modifier::INVALID, external_only });

        Ok((map, external_only))
    }

    fn find_config_xrgb8888(
        egl: &EGL,
        display: egl::Display,
    ) -> Result<Option<egl::Config>, String> {
        let configs = egl
            .get_configs(display)
            .map_err(|error| format!("eglGetConfigs: {error:?}"))?;
        Ok(configs.into_iter().find(|config| {
            egl.get_config_attrib(display, *config, egl::NATIVE_VISUAL_ID)
                .ok()
                .and_then(|attr| DrmFourcc::try_from(attr as u32).ok())
                == Some(drm::buffer::DrmFourcc::Xrgb8888)
        }))
    }

    pub fn supports_native_render_fence(&self) -> bool {
        self.extensions.contains("EGL_KHR_fence_sync")
            && self.extensions.contains("EGL_ANDROID_native_fence_sync")
    }

    pub fn supports_native_wait_sync(&self) -> bool {
        self.supports_native_render_fence() && self.extensions.contains("EGL_KHR_wait_sync")
    }

    pub(super) fn supports_unpack_row_length(&self) -> bool {
        self.supports_unpack_row_length
    }

    pub(super) fn supports_read_format_bgra(&self) -> bool {
        self.supports_read_format_bgra
    }
}

impl Drop for EglContext {
    fn drop(&mut self) {
        // Context and display go away after the caller has dropped textures,
        // images, and framebuffers. Shared programs are deleted while this
        // context is still current. The GBM device that created the display
        // outlives this context and is destroyed by its owner afterward.
        if self.display != egl::NO_DISPLAY && self.context != egl::NO_CONTEXT {
            let _ = self
                .egl
                .make_current(self.display, None, None, Some(self.context));
            if let Some(programs) = Rc::get_mut(&mut self.programs) {
                programs.destroy_gl();
            }
        }
        if self.display != egl::NO_DISPLAY {
            let _ = self.egl.make_current(self.display, None, None, None);
        }
        if self.context != egl::NO_CONTEXT && self.display != egl::NO_DISPLAY {
            unsafe { egl::DestroyContext(self.display, self.context) };
            self.context = egl::NO_CONTEXT;
        }
        if self.display != egl::NO_DISPLAY {
            unsafe { egl::Terminate(self.display) };
            self.display = egl::NO_DISPLAY;
        }
    }
}

#[allow(unused)]
pub fn make_display(
    drm_fd: &DrmFd,
    egl: &EGL,
    gbm: &GbmDevice,
    connector: &crate::drm::Connector,
    crtc: drm::control::crtc::Handle,
) {
    let display = egl
        .get_platform_display(EGL_PLATFORM_GBM_KHR, gbm.gbm_device, &[egl::NONE as _])
        .unwrap();

    let (major, minor) = egl.initialize(display).unwrap();

    // let mut configs = Vec::with_capacity(egl.get_config_count(display).unwrap());
    let configs = egl.get_configs(display).unwrap();

    dbg!(configs.len());

    let mut conf = None;

    for config in &configs {
        let a = egl
            .get_config_attrib(display, *config, egl::NATIVE_VISUAL_ID)
            .unwrap();
        let drm = DrmFourcc::try_from(a as u32).unwrap();

        if drm == drm::buffer::DrmFourcc::Xrgb8888 {
            conf = Some(*config);
            break;
        }
    }

    let config = conf.unwrap();

    let exts = egl.query_string(Some(display), egl::EXTENSIONS).unwrap();
    let exts: HashSet<String> = exts
        .to_string_lossy()
        .trim()
        .split(' ')
        .map(|s| s.trim().to_string())
        .collect();

    dbg!(exts);

    dbg!(display);
    dbg!(major, minor);

    let format = drm::buffer::DrmFourcc::Xrgb8888 as i32;

    let attrib_list = [
        // egl::NATIVE_VISUAL_ID, format,
        egl::SURFACE_TYPE,
        egl::EGLSurfaceTypeMask::WINDOW_BIT as _,
        // egl::RED_SIZE, 8,
        // egl::GREEN_SIZE, 8,
        // egl::BLUE_SIZE, 8,
        egl::RENDERABLE_TYPE,
        egl::EGLRenderableTypeMask::OPENGL_ES2_BIT as _,
        egl::NONE,
    ];

    // Get the number of matching configurations.
    // let count = egl.matching_config_count(display, &attrib_list).unwrap();
    // let mut configs = Vec::with_capacity(count);
    // egl.choose_config(display, &attrib_list, &mut configs).unwrap();
    // let config = egl.choose_first_config(display, &attrib_list).unwrap().unwrap();

    let egl_context = egl
        .create_context(display, config, None, &[egl::CONTEXT_CLIENT_VERSION, 2, egl::NONE])
        .unwrap();

    // let egl_context = egl.create_context(display, configs[0], None, &[egl::NONE]).unwrap();
    let gbm_surface = gbm.create_surface(
        connector.preferred_mode.as_ref().unwrap(),
        drm::buffer::DrmFourcc::Xrgb8888,
    );

    let egl_surface = egl
        .create_platform_window_surface(display, config, gbm_surface.raw(), &[egl::NONE as _])
        .unwrap();

    egl.make_current(display, Some(egl_surface), Some(egl_surface), Some(egl_context))
        .unwrap();

    let mut previous = None;

    for i in 0..100 {
        println!("I={:?}", i);

        let i = i as f32;
        unsafe {
            gl::ClearColor(0.5, i / 100.0, 0.0, 1.0);
            gl::Clear(gl::COLOR_BUFFER_BIT as _);
        }

        egl.swap_buffers(display, egl_surface).unwrap();

        dbg!(egl);
        dbg!(display);
        dbg!(egl_surface);
        dbg!(egl_context);

        let bo = gbm_surface.lock_front_buffer();

        // let mut buffer = Vec::new();
        // for i in 0..1280 {
        //     for _ in 0..720 {
        //         buffer.push(if i % 2 == 0 { 100 } else { 255 });
        //     }
        // }
        // eprintln!("A2");
        // bo.write(&buffer);
        // eprintln!("A3");

        // let handle = drm::buffer::Buffer::handle(&bo);
        // dbg!(handle);

        let fb = drm_fd.add_framebuffer(&bo, 24, 32).unwrap();
        let mode = connector.preferred_mode.unwrap();

        dbg!(&connector.crtcs);

        drm_fd
            .set_crtc(crtc, Some(fb), (0, 0), &[connector.handler], Some(mode))
            .unwrap();

        if let Some((fb, bo)) = previous.replace((fb, bo)) {
            drm_fd.destroy_framebuffer(fb).unwrap();
            gbm_surface.release_buffer(bo);
        }

        std::thread::sleep(Duration::from_millis(10));
    }
}

fn yuv_chroma_dimensions(width: i32, height: i32) -> Option<(i32, i32)> {
    if width <= 0 || height <= 0 {
        return None;
    }
    Some(((width as u32).div_ceil(2) as i32, (height as u32).div_ceil(2) as i32))
}

fn get_opengl_extensions() -> Result<BTreeSet<String>, String> {
    let s = unsafe {
        let ptr = gl::GetString(gl::EXTENSIONS as _);
        if ptr.is_null() {
            return Err("glGetString(GL_EXTENSIONS) returned null".into());
        }
        std::ffi::CStr::from_ptr(ptr as _)
    };
    Ok(s.to_string_lossy()
        .trim()
        .split(' ')
        .map(|s| s.trim().to_string())
        .collect())
}

// static void swap_buffers () {
// 	eglSwapBuffers (display, egl_surface);
// 	struct gbm_bo *bo = gbm_surface_lock_front_buffer (gbm_surface);
// 	uint32_t handle = gbm_bo_get_handle (bo).u32;
// 	uint32_t pitch = gbm_bo_get_stride (bo);
// 	uint32_t fb;
// 	drmModeAddFB (device, mode_info.hdisplay, mode_info.vdisplay, 24, 32, pitch, handle, &fb);
// 	drmModeSetCrtc (device, crtc->crtc_id, fb, 0, 0, &connector_id, 1, &mode_info);

// 	if (previous_bo) {
// 		drmModeRmFB (device, previous_fb);
// 		gbm_surface_release_buffer (gbm_surface, previous_bo);
// 	}
// 	previous_bo = bo;
// 	previous_fb = fb;
// }

// static void draw (float progress) {
// 	glClearColor (1.0f-progress, progress, 0.0, 1.0);
// 	glClear (GL_COLOR_BUFFER_BIT);
// 	swap_buffers ();
// }

#[cfg(test)]
mod tests {
    use super::yuv_chroma_dimensions;

    #[test]
    fn yuv_chroma_dimensions_handles_odd_and_invalid_sizes() {
        assert_eq!(yuv_chroma_dimensions(63, 65), Some((32, 33)));
        assert_eq!(yuv_chroma_dimensions(1, 1), Some((1, 1)));
        assert_eq!(yuv_chroma_dimensions(64, 64), Some((32, 32)));
        assert_eq!(yuv_chroma_dimensions(0, 64), None);
        assert_eq!(yuv_chroma_dimensions(-2, 64), None);
    }
}
