use std::process::Command;

/// Limit glibc malloc arenas to 2 so Mesa/EGL/LLVM C/C++ worker threads do not
/// retain multiple 64 MiB per-thread arenas. Call before GPU/EGL initialization.
pub fn tune_glibc_arenas() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 2);
    }
}

/// Ask glibc malloc to return free top-of-heap/arena pages (e.g. after Mesa
/// shader compilation or full-resolution wallpaper decode).
pub fn trim_glibc_heap() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    unsafe {
        let _ = libc::malloc_trim(0);
    }
}

/// Remove `tema-shell` / shell utility allocator and Mesa overrides so launched
/// user apps, browsers, and helper commands (from `tema-shell`, `tema-settings`,
/// `tema-monitor`, and helper modules) never inherit them.
pub fn scrub_child_env(cmd: &mut Command) {
    cmd.env_remove("MALLOC_ARENA_MAX")
        .env_remove("mesa_glthread");
}

fn should_default_mesa_glthread(existing: Option<&std::ffi::OsStr>) -> bool {
    existing.is_none()
}

/// Initialize allocator and Mesa thread hygiene for single-threaded startup of
/// GPU-using `tema-shell` and portal binaries. Must be called at the start of
/// `main()` before spawning threads or initializing EGL/GLES.
pub fn init_gui_process() {
    tune_glibc_arenas();
    if should_default_mesa_glthread(std::env::var_os("mesa_glthread").as_deref()) {
        std::env::set_var("mesa_glthread", "false");
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::*;

    #[test]
    fn scrub_child_env_removes_overrides_and_tune_trim_smoke() {
        tune_glibc_arenas();
        trim_glibc_heap();

        let mut cmd = Command::new("true");
        scrub_child_env(&mut cmd);
        let envs: Vec<(&OsStr, Option<&OsStr>)> = cmd.get_envs().collect();
        assert!(envs.contains(&(OsStr::new("MALLOC_ARENA_MAX"), None)));
        assert!(envs.contains(&(OsStr::new("mesa_glthread"), None)));
    }

    #[test]
    fn should_default_mesa_glthread_respects_existing_value() {
        assert!(should_default_mesa_glthread(None));
        assert!(!should_default_mesa_glthread(Some(OsStr::new("true"))));
        assert!(!should_default_mesa_glthread(Some(OsStr::new("false"))));
    }
}
