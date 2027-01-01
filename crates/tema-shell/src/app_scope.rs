use std::{
    ffi::{OsStr, OsString},
    io,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT_SCOPE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Sanitize an application identifier or command name into a systemd unit-name
/// component (`[A-Za-z0-9_-]`, max 48 chars, fallback `"app"`).
/// Strips a trailing `.desktop` suffix and leading path directories if present.
pub fn escape_unit_component(raw: &str) -> String {
    let trimmed = raw.trim();
    let base = trimmed.rsplit('/').next().unwrap_or("");
    let base = base.strip_suffix(".desktop").unwrap_or(base);

    let mut collapsed = String::with_capacity(base.len());
    let mut prev_underscore = false;
    for ch in base.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' {
            collapsed.push(ch);
            prev_underscore = false;
        } else if !prev_underscore {
            collapsed.push('_');
            prev_underscore = true;
        }
    }

    let trimmed_edges = collapsed.trim_matches(['_', '-']);
    let truncated = if trimmed_edges.len() > 48 {
        trimmed_edges[..48].trim_end_matches(['_', '-'])
    } else {
        trimmed_edges
    };

    if truncated.is_empty() {
        "app".to_string()
    } else {
        truncated.to_string()
    }
}

/// Allocate a unique transient scope unit name under the systemd XDG Desktop
/// Integration convention: `app-tema-<escaped>-<pid>-<seq>.scope`.
pub fn next_scope_unit_name(app_id: &str) -> String {
    let escaped = escape_unit_component(app_id);
    let seq = NEXT_SCOPE_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("app-tema-{escaped}-{}-{seq}.scope", std::process::id())
}

/// Returns `true` when booted under systemd and the user manager socket
/// (`$XDG_RUNTIME_DIR/systemd/private`) exists.
pub fn systemd_user_session_available() -> bool {
    Path::new("/run/systemd/system").exists()
        && std::env::var_os("XDG_RUNTIME_DIR")
            .filter(|d| !d.is_empty())
            .is_some_and(|d| PathBuf::from(d).join("systemd/private").exists())
}

/// Build a [`Command`] that runs `program` + `args`, wrapped in
/// `systemd-run --user --scope --quiet --slice=app.slice ... --` when
/// `use_systemd` is `true`.
pub fn build_scoped_command(
    program: &OsStr,
    args: &[OsString],
    app_id: &str,
    description: Option<&str>,
    use_systemd: bool,
) -> Command {
    if !use_systemd {
        let mut cmd = Command::new(program);
        cmd.args(args);
        return cmd;
    }

    let unit = next_scope_unit_name(app_id);
    let mut cmd = Command::new("systemd-run");
    cmd.args(["--user", "--scope", "--quiet", "--slice=app.slice"]);
    cmd.arg(format!("--unit={unit}"));
    if let Some(desc) = description.map(|d| {
        d.chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect::<String>()
    }) {
        let desc = desc.trim();
        if !desc.is_empty() {
            cmd.arg(format!("--description={desc}"));
        }
    }
    cmd.arg("--collect");
    cmd.arg("--");
    cmd.arg(program);
    cmd.args(args);
    cmd
}

fn configure_command(
    cmd: &mut Command,
    working_dir: Option<&Path>,
    use_setsid: bool,
    extra_env: &[(&str, &str)],
) {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(dir) = working_dir.filter(|d| d.is_dir()) {
        cmd.current_dir(dir);
    }
    crate::mem_hygiene::scrub_child_env(cmd);
    for &(k, v) in extra_env {
        cmd.env(k, v);
    }
    if use_setsid {
        // SAFETY: `setsid()` is async-signal-safe and called in the forked child
        // before exec to detach the launched application into its own POSIX session.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
}

/// Spawn `program` + `args` detached (stdio redirected to `/dev/null`), inside a
/// transient `app.slice` scope when `systemd_user_session_available()` is `true`.
/// If `systemd-run` fails with `ErrorKind::NotFound`, falls back to direct spawn.
/// When `use_setsid` is `true`, calls `setsid()` via `pre_exec` on both the
/// `systemd-run` and direct-spawn paths (since `systemd-run --scope` moves the
/// process into a cgroup without creating a new POSIX session).
pub fn spawn_scoped_command(
    program: impl AsRef<OsStr>,
    args: &[OsString],
    app_id: &str,
    description: Option<&str>,
    working_dir: Option<&Path>,
    use_setsid: bool,
) -> io::Result<Child> {
    spawn_scoped_command_with_env(program, args, app_id, description, working_dir, use_setsid, &[])
}

/// Spawn `program` + `args` detached, with optional extra environment variables,
/// inside a transient `app.slice` scope when `systemd_user_session_available()`
/// is `true`. Falls back to direct spawn on `ErrorKind::NotFound`.
pub fn spawn_scoped_command_with_env(
    program: impl AsRef<OsStr>,
    args: &[OsString],
    app_id: &str,
    description: Option<&str>,
    working_dir: Option<&Path>,
    use_setsid: bool,
    extra_env: &[(&str, &str)],
) -> io::Result<Child> {
    let program = program.as_ref();
    if systemd_user_session_available() {
        let mut cmd = build_scoped_command(program, args, app_id, description, true);
        configure_command(&mut cmd, working_dir, use_setsid, extra_env);
        match cmd.spawn() {
            Ok(child) => return Ok(child),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }

    let mut cmd = build_scoped_command(program, args, app_id, description, false);
    configure_command(&mut cmd, working_dir, use_setsid, extra_env);
    cmd.spawn()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_unit_component_handles_paths_desktop_suffix_symbols_and_empty() {
        assert_eq!(escape_unit_component("/usr/bin/firefox"), "firefox");
        assert_eq!(escape_unit_component("org.mozilla.firefox.desktop"), "org_mozilla_firefox");
        assert_eq!(escape_unit_component("My App (Beta)!"), "My_App_Beta");
        assert_eq!(escape_unit_component("   "), "app");
        assert_eq!(escape_unit_component("---"), "app");

        let long_name = "a".repeat(60);
        let escaped_long = escape_unit_component(&long_name);
        assert!(escaped_long.len() <= 48);
        assert_eq!(escaped_long.len(), 48);

        let long_with_trailing_sep = format!("{}-{}", "a".repeat(47), "bbbb");
        let escaped_sep = escape_unit_component(&long_with_trailing_sep);
        assert!(escaped_sep.len() <= 48);
        assert_eq!(escaped_sep, "a".repeat(47));
    }

    #[test]
    fn next_scope_unit_name_is_valid_and_monotonic() {
        let first = next_scope_unit_name("alacritty");
        let second = next_scope_unit_name("alacritty");

        assert!(first.starts_with("app-tema-alacritty-"));
        assert!(first.ends_with(".scope"));
        assert!(second.starts_with("app-tema-alacritty-"));
        assert!(second.ends_with(".scope"));
        assert_ne!(first, second);
    }

    #[test]
    fn build_scoped_command_wraps_with_systemd_run_when_enabled() {
        let args = vec![OsString::from("--new-window"), OsString::from("https://example.com")];
        let cmd = build_scoped_command(
            OsStr::new("firefox"),
            &args,
            "org.mozilla.firefox.desktop",
            Some("Firefox"),
            true,
        );

        assert_eq!(cmd.get_program(), OsStr::new("systemd-run"));
        let collected: Vec<String> = cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();

        assert_eq!(collected[0], "--user");
        assert_eq!(collected[1], "--scope");
        assert_eq!(collected[2], "--quiet");
        assert_eq!(collected[3], "--slice=app.slice");
        assert!(
            collected[4].starts_with("--unit=app-tema-org_mozilla_firefox-")
                && collected[4].ends_with(".scope"),
            "unexpected unit arg: {}",
            collected[4]
        );
        assert_eq!(collected[5], "--description=Firefox");
        assert_eq!(collected[6], "--collect");
        assert_eq!(collected[7], "--");
        assert_eq!(collected[8], "firefox");
        assert_eq!(collected[9], "--new-window");
        assert_eq!(collected[10], "https://example.com");
        assert_eq!(collected.len(), 11);
    }

    #[test]
    fn build_scoped_command_uses_direct_program_when_disabled() {
        let args = vec![OsString::from("--new-window"), OsString::from("about:blank")];
        let cmd = build_scoped_command(
            OsStr::new("firefox"),
            &args,
            "org.mozilla.firefox.desktop",
            Some("Firefox"),
            false,
        );

        assert_eq!(cmd.get_program(), OsStr::new("firefox"));
        let collected: Vec<&OsStr> = cmd.get_args().collect();
        assert_eq!(collected, &[OsStr::new("--new-window"), OsStr::new("about:blank")]);
    }

    #[test]
    fn configure_command_applies_extra_env_on_scoped_and_direct_paths() {
        let extra_env = [("XDG_ACTIVATION_TOKEN", "tok-abc"), ("DESKTOP_STARTUP_ID", "tok-abc")];
        for use_systemd in [true, false] {
            let mut cmd = build_scoped_command(
                OsStr::new("firefox"),
                &[],
                "org.mozilla.firefox.desktop",
                Some("Firefox"),
                use_systemd,
            );
            configure_command(&mut cmd, None, false, &extra_env);
            let envs: Vec<(&OsStr, Option<&OsStr>)> = cmd.get_envs().collect();
            assert!(
                envs.contains(&(OsStr::new("XDG_ACTIVATION_TOKEN"), Some(OsStr::new("tok-abc")),))
            );
            assert!(
                envs.contains(&(OsStr::new("DESKTOP_STARTUP_ID"), Some(OsStr::new("tok-abc")),))
            );
        }
    }

    #[test]
    fn configure_command_scrubs_allocator_and_mesa_env() {
        for use_systemd in [true, false] {
            let mut cmd = build_scoped_command(
                OsStr::new("firefox"),
                &[],
                "org.mozilla.firefox.desktop",
                Some("Firefox"),
                use_systemd,
            );
            configure_command(&mut cmd, None, false, &[]);
            let envs: Vec<(&OsStr, Option<&OsStr>)> = cmd.get_envs().collect();
            assert!(envs.contains(&(OsStr::new("MALLOC_ARENA_MAX"), None)));
            assert!(envs.contains(&(OsStr::new("mesa_glthread"), None)));
        }
    }
}
