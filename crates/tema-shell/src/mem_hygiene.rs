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

/// Remove `tema-shell`'s allocator and Mesa overrides so launched user apps
/// and commands never inherit them.
pub fn scrub_child_env(cmd: &mut Command) {
    cmd.env_remove("MALLOC_ARENA_MAX")
        .env_remove("mesa_glthread");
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
}
