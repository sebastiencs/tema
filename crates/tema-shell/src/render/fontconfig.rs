use std::{
    collections::HashSet,
    ffi::{CStr, CString, OsStr},
    mem::size_of,
    os::unix::ffi::OsStrExt,
    path::PathBuf,
    ptr::{self, NonNull},
    sync::{Mutex, OnceLock},
};

const FC_MATCH_PATTERN: libc::c_int = 0;
const FC_RESULT_MATCH: libc::c_int = 0;
const FC_RESULT_NO_MATCH: libc::c_int = 1;
const FC_FILE: &CStr = c"file";

#[repr(C)]
struct FcConfig {
    _private: [u8; 0],
}

#[repr(C)]
struct FcPattern {
    _private: [u8; 0],
}

struct FontconfigLib {
    _handle: *mut libc::c_void,
    fc_init_load_config_and_fonts: unsafe extern "C" fn() -> *mut FcConfig,
    fc_config_destroy: unsafe extern "C" fn(*mut FcConfig),
    fc_name_parse: unsafe extern "C" fn(*const u8) -> *mut FcPattern,
    fc_pattern_destroy: unsafe extern "C" fn(*mut FcPattern),
    fc_config_substitute:
        unsafe extern "C" fn(*mut FcConfig, *mut FcPattern, libc::c_int) -> libc::c_int,
    fc_default_substitute: unsafe extern "C" fn(*mut FcPattern),
    fc_font_match:
        unsafe extern "C" fn(*mut FcConfig, *mut FcPattern, *mut libc::c_int) -> *mut FcPattern,
    fc_pattern_get_string: unsafe extern "C" fn(
        *const FcPattern,
        *const libc::c_char,
        libc::c_int,
        *mut *mut u8,
    ) -> libc::c_int,
}

unsafe impl Send for FontconfigLib {}
unsafe impl Sync for FontconfigLib {}

struct DlHandleGuard(Option<NonNull<libc::c_void>>);

impl DlHandleGuard {
    fn open(soname: &CStr) -> Result<Self, String> {
        // Clear stale dlerror before dlopen.
        unsafe { libc::dlerror() };
        let handle = unsafe { libc::dlopen(soname.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL) };
        match NonNull::new(handle) {
            Some(ptr) => Ok(Self(Some(ptr))),
            None => Err(format!("dlopen({}) failed: {}", soname.to_string_lossy(), last_dlerror())),
        }
    }

    fn as_ptr(&self) -> *mut libc::c_void {
        self.0.map_or(ptr::null_mut(), NonNull::as_ptr)
    }

    fn into_raw(mut self) -> *mut libc::c_void {
        self.0.take().map_or(ptr::null_mut(), NonNull::as_ptr)
    }
}

impl Drop for DlHandleGuard {
    fn drop(&mut self) {
        if let Some(ptr) = self.0.take() {
            unsafe {
                libc::dlclose(ptr.as_ptr());
            }
        }
    }
}

fn last_dlerror() -> String {
    let err = unsafe { libc::dlerror() };
    if err.is_null() {
        "unknown dlerror".to_string()
    } else {
        unsafe { CStr::from_ptr(err) }
            .to_string_lossy()
            .into_owned()
    }
}

unsafe fn load_sym<T: Copy>(handle: *mut libc::c_void, name: &CStr) -> Result<T, String> {
    assert_eq!(size_of::<T>(), size_of::<*mut libc::c_void>());
    libc::dlerror();
    let ptr = libc::dlsym(handle, name.as_ptr());
    if ptr.is_null() {
        return Err(format!("dlsym({}) failed: {}", name.to_string_lossy(), last_dlerror()));
    }
    Ok(std::mem::transmute_copy(&ptr))
}

impl FontconfigLib {
    fn load() -> Result<&'static Self, String> {
        static LIB: OnceLock<Result<FontconfigLib, String>> = OnceLock::new();
        match LIB.get_or_init(Self::load_inner) {
            Ok(lib) => Ok(lib),
            Err(err) => Err(err.clone()),
        }
    }

    fn load_inner() -> Result<Self, String> {
        let handle = DlHandleGuard::open(c"libfontconfig.so.1")?;
        let ptr = handle.as_ptr();

        // SAFETY: Every symbol signature matches fontconfig/fontconfig.h.
        // If any lookup fails, DlHandleGuard closes the handle on drop.
        unsafe {
            let fc_init_load_config_and_fonts = load_sym(ptr, c"FcInitLoadConfigAndFonts")?;
            let fc_config_destroy = load_sym(ptr, c"FcConfigDestroy")?;
            let fc_name_parse = load_sym(ptr, c"FcNameParse")?;
            let fc_pattern_destroy = load_sym(ptr, c"FcPatternDestroy")?;
            let fc_config_substitute = load_sym(ptr, c"FcConfigSubstitute")?;
            let fc_default_substitute = load_sym(ptr, c"FcDefaultSubstitute")?;
            let fc_font_match = load_sym(ptr, c"FcFontMatch")?;
            let fc_pattern_get_string = load_sym(ptr, c"FcPatternGetString")?;

            Ok(Self {
                _handle: handle.into_raw(),
                fc_init_load_config_and_fonts,
                fc_config_destroy,
                fc_name_parse,
                fc_pattern_destroy,
                fc_config_substitute,
                fc_default_substitute,
                fc_font_match,
                fc_pattern_get_string,
            })
        }
    }
}

struct FcConfigGuard<'a> {
    ptr: *mut FcConfig,
    lib: &'a FontconfigLib,
}

impl Drop for FcConfigGuard<'_> {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe { (self.lib.fc_config_destroy)(self.ptr) };
        }
    }
}

struct FcPatternGuard<'a> {
    ptr: *mut FcPattern,
    lib: &'a FontconfigLib,
}

impl Drop for FcPatternGuard<'_> {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe { (self.lib.fc_pattern_destroy)(self.ptr) };
        }
    }
}

static FC_LOCK: Mutex<()> = Mutex::new(());

/// Escape fontconfig pattern metacharacters (`\`, `:`, `,`, `-`) in a raw family name
/// by prefixing each with `\` (`\\`, `\:`, `\,`, `\-`).
pub(crate) fn escape_family_name(family: &str) -> String {
    let mut out = String::with_capacity(family.len());
    for ch in family.chars() {
        if matches!(ch, '\\' | ':' | ',' | '-') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Resolve each fontconfig pattern to deduplicated on-disk font paths via `libfontconfig.so.1`.
/// Returns `None` if `libfontconfig.so.1` cannot be loaded or initialized.
pub(crate) fn resolve_font_files(patterns: &[String]) -> Option<Vec<PathBuf>> {
    let lib = FontconfigLib::load().ok()?;
    let _guard = FC_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let cfg_ptr = unsafe { (lib.fc_init_load_config_and_fonts)() };
    if cfg_ptr.is_null() {
        return None;
    }
    let cfg = FcConfigGuard { ptr: cfg_ptr, lib };

    let mut out = Vec::with_capacity(patterns.len());
    let mut seen = HashSet::with_capacity(patterns.len());

    for pattern in patterns {
        let Ok(c_pattern) = CString::new(pattern.as_str()) else {
            continue;
        };
        let pat_ptr = unsafe { (lib.fc_name_parse)(c_pattern.as_ptr().cast::<u8>()) };
        if pat_ptr.is_null() {
            continue;
        }
        let pat = FcPatternGuard { ptr: pat_ptr, lib };

        if unsafe { (lib.fc_config_substitute)(cfg.ptr, pat.ptr, FC_MATCH_PATTERN) } == 0 {
            continue;
        }
        unsafe { (lib.fc_default_substitute)(pat.ptr) };

        let mut result: libc::c_int = FC_RESULT_NO_MATCH;
        let matched_ptr = unsafe { (lib.fc_font_match)(cfg.ptr, pat.ptr, &mut result) };
        if matched_ptr.is_null() {
            continue;
        }
        let matched = FcPatternGuard { ptr: matched_ptr, lib };
        if result != FC_RESULT_MATCH {
            continue;
        }

        let mut file_ptr: *mut u8 = ptr::null_mut();
        let status =
            unsafe { (lib.fc_pattern_get_string)(matched.ptr, FC_FILE.as_ptr(), 0, &mut file_ptr) };
        if status == FC_RESULT_MATCH && !file_ptr.is_null() {
            let bytes = unsafe { CStr::from_ptr(file_ptr.cast()) }.to_bytes();
            if !bytes.is_empty() {
                let path = PathBuf::from(OsStr::from_bytes(bytes));
                if seen.insert(path.clone()) {
                    out.push(path);
                }
            }
        }
    }

    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_family_name_escapes_pattern_metacharacters() {
        assert_eq!(escape_family_name(""), "");
        assert_eq!(escape_family_name("JetBrainsMono Nerd Font"), "JetBrainsMono Nerd Font");
        assert_eq!(escape_family_name(r"Foo\Bar:Baz,Qux-Thin"), r"Foo\\Bar\:Baz\,Qux\-Thin");
    }

    #[test]
    fn resolve_font_files_resolves_generic_families_when_fontconfig_installed() {
        let Some(paths) = resolve_font_files(&[
            "sans-serif".to_string(),
            "monospace".to_string(),
            "sans-serif".to_string(),
        ]) else {
            return;
        };

        let unique: HashSet<&PathBuf> = paths.iter().collect();
        assert_eq!(unique.len(), paths.len(), "resolved font paths must be deduplicated");
        for path in &paths {
            assert!(path.exists(), "resolved font path does not exist: {}", path.display());
        }
    }
}
