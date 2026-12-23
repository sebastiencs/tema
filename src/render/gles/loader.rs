use std::{ffi::CStr, os::unix::ffi::OsStrExt, sync::Mutex};

use khronos_types::{egl, gl};

use crate::drm::Modifier;
pub(super) const EGL_PLATFORM_GBM_KHR: u32 = 0x31D7;
pub(super) const EGL_DEVICE_EXT: egl::Int = 0x322C;
pub(super) const EGL_DRM_RENDER_NODE_FILE_EXT: egl::Int = 0x3377;

pub(super) fn has_extension_token(extensions: &str, wanted: &str) -> bool {
    extensions
        .split_ascii_whitespace()
        .any(|token| token == wanted)
}

pub(super) fn stat_char_device(path: &std::path::Path) -> Option<libc::dev_t> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.file_type().is_char_device() {
        return None;
    }
    Some(metadata.rdev() as libc::dev_t)
}

fn load_methods() -> Result<(), String> {
    use khronos_types::{egl::load as load_egl, gl::load as load_gl};

    let get_addr = |s: &CStr| unsafe {
        let ptr = egl::GetProcAddress(s.as_ptr());
        if ptr.is_null() {
            None
        } else {
            Some(ptr)
        }
    };

    for loader in [
        load_egl::CreateImageKHR as unsafe fn(_) -> Option<_>,
        load_egl::DestroyImageKHR as _,
        load_egl::QueryDmaBufFormatsEXT as _,
        load_egl::QueryDmaBufModifiersEXT as _,
        load_gl::EGLImageTargetRenderbufferStorageOES as _,
        load_gl::DeleteRenderbuffers as _,
        load_gl::GenFramebuffers as _,
        load_gl::BindFramebuffer as _,
        load_gl::FramebufferTexture2D as _,
        load_gl::FramebufferRenderbuffer as _,
        load_gl::CheckFramebufferStatus as _,
        load_gl::DeleteFramebuffers as _,
        load_gl::GenRenderbuffers as _,
        load_gl::BindRenderbuffer as _,
        load_gl::EGLImageTargetTexture2DOES as _,
    ] {
        let entry: Option<*mut std::ffi::c_void> = unsafe { loader(get_addr) };
        if entry.is_none() {
            return Err("failed to load an EGL or GL entry point".into());
        }
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub struct EGL {}

impl EGL {
    pub fn new() -> Result<Self, String> {
        load_methods()?;
        Ok(Self {})
    }

    pub(super) fn error_on<T: PartialEq>(result: T, error_value: T) -> Result<T, egl::Error> {
        if result == error_value {
            Err(Self::last_error_or_default())
        } else {
            Ok(result)
        }
    }

    pub(super) fn error_if(is_error: bool) -> Result<(), egl::Error> {
        if is_error {
            Err(Self::last_error_or_default())
        } else {
            Ok(())
        }
    }

    pub(super) fn ok_on<T: PartialEq>(result: T, ok_value: T) -> Result<T, egl::Error> {
        if result == ok_value {
            Ok(result)
        } else {
            Err(Self::last_error_or_default())
        }
    }

    pub(super) fn last_error_or_default() -> egl::Error {
        Self::last_error().err().unwrap_or_else(|| {
            log::warn!(
                "EGL call failed while eglGetError reported EGL_SUCCESS; treating as BadParameter"
            );
            egl::Error::BadParameter
        })
    }

    pub(super) fn last_error() -> Result<(), egl::Error> {
        let e = match unsafe { egl::GetError() as _ } {
            egl::SUCCESS => return Ok(()),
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
            egl::BAD_PARAMETER => egl::Error::BadParameter,
            egl::BAD_NATIVE_PIXMAP => egl::Error::BadNativePixmap,
            egl::BAD_NATIVE_WINDOW => egl::Error::BadNativeWindow,
            egl::CONTEXT_LOST => egl::Error::ContextLost,
            code => {
                log::warn!("eglGetError: unknown code {code:#x}, treating as BAD_PARAMETER");
                egl::Error::BadParameter
            }
        };
        Err(e)
    }

    pub fn bind_api(&self, api: i32) -> Result<(), egl::Error> {
        let result = unsafe { egl::BindAPI(api as _) };
        Self::error_on(result, egl::FALSE as _)?;
        Ok(())
    }

    pub(super) fn get_platform_display(
        &self,
        platform: egl::EGLenum,
        native_display: egl::EGLDisplay,
        attrib_list: &[egl::EGLAttrib],
    ) -> Result<egl::EGLDisplay, egl::Error> {
        Self::assert_attribs_with_none(attrib_list);
        let display =
            unsafe { egl::GetPlatformDisplay(platform, native_display, attrib_list.as_ptr()) };
        Self::error_on(display, egl::NO_DISPLAY)
    }

    pub(super) fn initialize(&self, display: egl::Display) -> Result<(i32, i32), egl::Error> {
        let (mut major, mut minor) = (0, 0);
        let result = unsafe { egl::Initialize(display, &mut major, &mut minor) };
        Self::ok_on(result, egl::TRUE as _)?;
        Ok((major, minor))
    }

    pub(super) fn query_string(
        &self,
        display: Option<egl::Display>,
        name: egl::Int,
    ) -> Result<&'static CStr, egl::Error> {
        let display = display.unwrap_or(egl::NO_DISPLAY);
        let s = unsafe { egl::QueryString(display, name) };
        Self::error_if(s.is_null())?;
        Ok(unsafe { CStr::from_ptr(s) })
    }

    pub(super) fn create_context(
        &self,
        display: egl::Display,
        config: egl::Config,
        share_context: Option<egl::Context>,
        attrib_list: &[egl::Int],
    ) -> Result<egl::Context, egl::Error> {
        Self::assert_ends_with_none(attrib_list);
        let share_context = share_context.unwrap_or(egl::NO_CONTEXT);
        let context =
            unsafe { egl::CreateContext(display, config, share_context, attrib_list.as_ptr()) };
        Self::error_on(context, egl::NO_CONTEXT)
    }

    pub(super) fn make_current(
        &self,
        display: egl::Display,
        draw: Option<egl::Surface>,
        read: Option<egl::Surface>,
        context: Option<egl::Context>,
    ) -> Result<(), egl::Error> {
        let draw = draw.unwrap_or(egl::NO_SURFACE);
        let read = read.unwrap_or(egl::NO_SURFACE);
        let context = context.unwrap_or(egl::NO_CONTEXT);
        let result = unsafe { egl::MakeCurrent(display, draw, read, context) };
        Self::ok_on(result, egl::TRUE as _)?;
        Ok(())
    }

    pub fn get_config_count(&self, display: egl::Display) -> Result<usize, egl::Error> {
        let mut count = 0;
        let result = unsafe { egl::GetConfigs(display, std::ptr::null_mut(), 0, &mut count) };
        Self::ok_on(result, egl::TRUE as _)?;
        if count < 0 {
            return Err(egl::Error::BadParameter);
        }
        Ok(count as usize)
    }

    pub fn get_configs(&self, display: egl::Display) -> Result<Vec<egl::Config>, egl::Error> {
        let nconfigs = self.get_config_count(display)?;
        if nconfigs == 0 {
            return Ok(Vec::new());
        }
        let mut configs = Vec::<egl::Config>::with_capacity(nconfigs);
        let mut count = 0;
        let result =
            unsafe { egl::GetConfigs(display, configs.as_mut_ptr(), nconfigs as _, &mut count) };
        Self::ok_on(result, egl::TRUE as _)?;
        if count < 0 || count as usize > nconfigs {
            return Err(egl::Error::BadParameter);
        }
        unsafe {
            configs.set_len(count as usize);
        }
        Ok(configs)
    }

    pub fn get_config_attrib(
        &self,
        display: egl::Display,
        config: egl::Config,
        attribute: egl::Int,
    ) -> Result<egl::Int, egl::Error> {
        let mut value = 0;
        let result = unsafe { egl::GetConfigAttrib(display, config, attribute, &mut value) };
        Self::ok_on(result, egl::TRUE as _)?;
        Ok(value)
    }

    pub(super) fn assert_attribs_with_none(list: &[egl::Attrib]) {
        assert_eq!(*list.last().unwrap(), egl::NONE as egl::Attrib);
    }
    pub(super) fn assert_ends_with_none(list: &[egl::Int]) {
        assert_eq!(*list.last().unwrap(), egl::NONE);
    }

    pub(super) fn create_image_khr(
        &self,
        display: egl::Display,
        target: egl::Enum,
        attrib_list: &[egl::Int],
    ) -> Result<ImageKHR, egl::Error> {
        Self::assert_ends_with_none(attrib_list);
        let ptr = unsafe {
            egl::CreateImageKHR(
                display,
                std::ptr::null_mut(),
                target,
                std::ptr::null_mut(),
                attrib_list.as_ptr(),
            )
        };
        Self::error_on(ptr, egl::NO_IMAGE_KHR)?;
        Ok(ImageKHR { ptr })
    }

    pub(super) fn image_target_renderbuffer_storage_oes(
        &self,
        target: egl::Enum,
        image: ImageKHR,
    ) -> Result<(), egl::Error> {
        unsafe { gl::EGLImageTargetRenderbufferStorageOES(target, image.ptr) };
        Self::last_error()
    }

    pub(super) fn query_dma_buf_formats_ext(
        &self,
        display: egl::Display,
    ) -> Result<Vec<egl::Int>, egl::Error> {
        let mut num_formats = 0;
        let result = unsafe {
            egl::QueryDmaBufFormatsEXT(display, 0, std::ptr::null_mut(), &mut num_formats)
        };
        Self::ok_on(result, egl::TRUE as _)?;
        if num_formats <= 0 {
            return Ok(Vec::new());
        }

        let mut formats: Vec<egl::Int> = vec![0; num_formats as usize];
        let max_formats = num_formats;
        let mut num_formats = 0;
        let result = unsafe {
            egl::QueryDmaBufFormatsEXT(display, max_formats, formats.as_mut_ptr(), &mut num_formats)
        };
        Self::ok_on(result, egl::TRUE as _)?;
        if num_formats < 0 {
            return Err(egl::Error::BadParameter);
        }
        formats.truncate((num_formats as usize).min(formats.len()));
        Ok(formats)
    }

    pub(super) fn query_dma_buf_modifiers_ext(
        &self,
        display: egl::Display,
        format: egl::Int,
    ) -> Result<(Vec<Modifier>, Vec<egl::Boolean>), egl::Error> {
        let mut num_modifiers = 0;
        let result = unsafe {
            egl::QueryDmaBufModifiersEXT(
                display,
                format,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut num_modifiers,
            )
        };
        Self::ok_on(result, egl::TRUE as _)?;
        if num_modifiers <= 0 {
            return Ok((Vec::new(), Vec::new()));
        }

        static_assertions::assert_eq_size!(Modifier, u64);
        let mut modifiers = vec![Modifier(0); num_modifiers as usize];
        let mut external_only = vec![0; num_modifiers as usize];
        let max_modifiers = num_modifiers;
        let mut num_modifiers = 0;
        let result = unsafe {
            egl::QueryDmaBufModifiersEXT(
                display,
                format,
                max_modifiers,
                modifiers.as_mut_ptr() as _,
                external_only.as_mut_ptr(),
                &mut num_modifiers,
            )
        };
        Self::ok_on(result, egl::TRUE as _)?;
        if num_modifiers < 0 {
            return Err(egl::Error::BadParameter);
        }
        let len = (num_modifiers as usize).min(modifiers.len());
        modifiers.truncate(len);
        external_only.truncate(len);

        Ok((modifiers, external_only))
    }

    pub(super) fn query_display_device_ext(
        &self,
        display: egl::Display,
    ) -> Option<*mut std::ffi::c_void> {
        type QueryDisplayAttribExt =
            unsafe extern "system" fn(egl::Display, egl::Int, *mut egl::EGLAttrib) -> egl::Boolean;

        let exts = self.query_string(None, egl::EXTENSIONS).ok()?;
        if !has_extension_token(&exts.to_string_lossy(), "EGL_EXT_device_query") {
            return None;
        }
        let proc = unsafe { egl::GetProcAddress(c"eglQueryDisplayAttribEXT".as_ptr()) };
        if proc.is_null() {
            return None;
        }
        let query_display_attrib: QueryDisplayAttribExt = unsafe { std::mem::transmute(proc) };
        let mut device_attrib: egl::EGLAttrib = 0;
        let result = unsafe { query_display_attrib(display, EGL_DEVICE_EXT, &mut device_attrib) };
        if result != egl::TRUE as egl::Boolean || device_attrib == 0 {
            let _ = Self::last_error();
            return None;
        }
        Some(device_attrib as *mut std::ffi::c_void)
    }

    pub(super) fn query_device_string_ext(
        &self,
        device: *mut std::ffi::c_void,
        name: egl::Int,
    ) -> Option<&'static CStr> {
        type QueryDeviceStringExt =
            unsafe extern "system" fn(*mut std::ffi::c_void, egl::Int) -> *const std::ffi::c_char;

        let proc = unsafe { egl::GetProcAddress(c"eglQueryDeviceStringEXT".as_ptr()) };
        if proc.is_null() {
            return None;
        }
        let query_device_string: QueryDeviceStringExt = unsafe { std::mem::transmute(proc) };
        let ptr = unsafe { query_device_string(device, name) };
        if ptr.is_null() {
            let _ = Self::last_error();
            return None;
        }
        Some(unsafe { CStr::from_ptr(ptr) })
    }

    pub(super) fn query_render_node_path(
        &self,
        display: egl::Display,
    ) -> Option<std::path::PathBuf> {
        let device = self.query_display_device_ext(display)?;
        let device_exts = self.query_device_string_ext(device, egl::EXTENSIONS)?;
        if !has_extension_token(&device_exts.to_string_lossy(), "EGL_EXT_device_drm_render_node") {
            return None;
        }
        let path_cstr = self.query_device_string_ext(device, EGL_DRM_RENDER_NODE_FILE_EXT)?;
        if path_cstr.to_bytes().is_empty() {
            return None;
        }
        Some(std::path::PathBuf::from(std::ffi::OsStr::from_bytes(path_cstr.to_bytes())))
    }
}

static EGL_INSTANCE: Mutex<Option<EGL>> = Mutex::new(None);

pub fn init() -> Result<(), String> {
    let mut slot = EGL_INSTANCE.lock().expect("EGL init lock");
    if slot.is_none() {
        let egl = EGL::new()?;
        egl.bind_api(egl::OPENGL_ES_API)
            .map_err(|error| format!("eglBindAPI: {error:?}"))?;
        *slot = Some(egl);
    }
    Ok(())
}

pub(super) fn initialized_egl() -> Result<EGL, String> {
    EGL_INSTANCE
        .lock()
        .expect("EGL init lock")
        .clone()
        .ok_or_else(|| "EGL is not initialized".to_string())
}

#[derive(Copy, Clone, Debug)]
pub struct ImageKHR {
    pub(super) ptr: *mut std::ffi::c_void,
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{has_extension_token, stat_char_device};

    #[test]
    fn has_extension_token_matches_exact_whitespace_delimited_tokens() {
        assert!(has_extension_token("EGL_EXT_device_query", "EGL_EXT_device_query"));
        assert!(has_extension_token(
            "  EGL_EXT_platform_base   EGL_EXT_device_query\tEGL_KHR_debug ",
            "EGL_EXT_device_query"
        ));
        assert!(!has_extension_token(
            "EGL_EXT_device_query_extra EGL_KHR_device_query",
            "EGL_EXT_device_query"
        ));
        assert!(!has_extension_token("", "EGL_EXT_device_query"));
    }

    #[test]
    fn stat_char_device_accepts_char_device_and_rejects_regular_and_missing_paths() {
        let dev = stat_char_device(Path::new("/dev/null")).expect("/dev/null is a char device");
        assert_ne!(dev, 0);
        assert_eq!(stat_char_device(Path::new("Cargo.toml")), None);
        assert_eq!(stat_char_device(Path::new("/nonexistent/tema-render-node-test-path")), None);
    }
}
