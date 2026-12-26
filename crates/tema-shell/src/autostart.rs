use std::{
    collections::{BTreeMap, HashSet},
    env,
    ffi::OsStr,
    fs::{self, OpenOptions},
    io::{ErrorKind, Write},
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
};

use crate::launcher::desktop::{
    find_in_path, is_executable_file, parse_exec_argv, reap_child_detached, resolve_terminal_argv,
    split_semicolon_list,
};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Origin of a discovered XDG Autostart entry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AutostartSource {
    User,
    System,
    SystemOverriddenByUser,
}

/// Parsed XDG Autostart `.desktop` entry with resolved desktop/TryExec/override state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AutostartEntry {
    pub filename: String,
    pub name: String,
    pub comment: Option<String>,
    pub icon: Option<String>,
    pub exec: String,
    pub try_exec: Option<String>,
    pub working_dir: Option<String>,
    pub terminal: bool,
    pub enabled: bool,
    pub system_default_enabled: bool,
    pub matches_desktop: bool,
    pub try_exec_ok: bool,
    pub source: AutostartSource,
    pub user_path: Option<PathBuf>,
    pub system_path: Option<PathBuf>,
}

#[derive(Clone, Debug, Default)]
struct RawAutostartDesktop {
    entry_type: Option<String>,
    name: Option<String>,
    comment: Option<String>,
    icon: Option<String>,
    exec: Option<String>,
    try_exec: Option<String>,
    working_dir: Option<String>,
    terminal: Option<bool>,
    hidden: Option<bool>,
    gnome_autostart_enabled: Option<bool>,
    only_show_in: Option<Vec<String>>,
    not_show_in: Option<Vec<String>>,
}

/// Returns `$XDG_CONFIG_HOME/autostart` (falling back to `$HOME/.config/autostart`).
pub fn user_autostart_dir() -> PathBuf {
    user_autostart_dir_from(
        env::var_os("XDG_CONFIG_HOME").as_deref(),
        env::var_os("HOME").as_deref(),
    )
}

fn user_autostart_dir_from(xdg_config_home: Option<&OsStr>, home: Option<&OsStr>) -> PathBuf {
    if let Some(config_home) = xdg_config_home.filter(|v| !v.is_empty()) {
        PathBuf::from(config_home).join("autostart")
    } else if let Some(home_dir) = home.filter(|v| !v.is_empty()) {
        PathBuf::from(home_dir).join(".config/autostart")
    } else {
        PathBuf::from(".config/autostart")
    }
}

/// Returns `$XDG_CONFIG_DIRS` autostart directories (falling back to `/etc/xdg/autostart`).
pub fn system_autostart_dirs() -> Vec<PathBuf> {
    system_autostart_dirs_from(env::var_os("XDG_CONFIG_DIRS").as_deref())
}

fn system_autostart_dirs_from(xdg_config_dirs: Option<&OsStr>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(config_dirs) = xdg_config_dirs.filter(|v| !v.is_empty()) {
        for dir in env::split_paths(config_dirs) {
            if !dir.as_os_str().is_empty() {
                let candidate = dir.join("autostart");
                if !dirs.contains(&candidate) {
                    dirs.push(candidate);
                }
            }
        }
    }
    if dirs.is_empty() {
        dirs.push(PathBuf::from("/etc/xdg/autostart"));
    }
    dirs
}

/// Parses colon-separated `XDG_CURRENT_DESKTOP`, defaulting to `["tema"]`.
pub fn current_desktops() -> Vec<String> {
    current_desktops_from(env::var("XDG_CURRENT_DESKTOP").ok().as_deref())
}

fn current_desktops_from(raw: Option<&str>) -> Vec<String> {
    let desktops: Vec<String> = raw
        .into_iter()
        .flat_map(|s| s.split(':'))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect();
    if desktops.is_empty() {
        vec!["tema".to_string()]
    } else {
        desktops
    }
}

fn non_empty_string(s: &str) -> Option<String> {
    if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

fn parse_raw_autostart(content: &str) -> RawAutostartDesktop {
    let mut raw = RawAutostartDesktop::default();
    let mut in_desktop_entry = false;

    for raw_line in content.lines() {
        let line = raw_line.trim().trim_start_matches('\u{feff}').trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }

        if let Some(header) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            in_desktop_entry = header == "Desktop Entry";
            continue;
        }

        if !in_desktop_entry {
            continue;
        }

        let Some((raw_key, raw_val)) = line.split_once('=') else {
            continue;
        };
        let key = raw_key.trim();
        if key.is_empty() || key.contains('[') {
            continue;
        }
        let val = raw_val.trim();

        match key {
            "Type" => raw.entry_type = non_empty_string(val),
            "Name" => raw.name = non_empty_string(val),
            "Comment" => raw.comment = non_empty_string(val),
            "Icon" => raw.icon = non_empty_string(val),
            "Exec" => raw.exec = non_empty_string(val),
            "TryExec" => raw.try_exec = non_empty_string(val),
            "Path" => raw.working_dir = non_empty_string(val),
            "Terminal" => raw.terminal = Some(val.eq_ignore_ascii_case("true")),
            "Hidden" => raw.hidden = Some(val.eq_ignore_ascii_case("true")),
            _ if key.eq_ignore_ascii_case("X-GNOME-Autostart-enabled") => {
                raw.gnome_autostart_enabled = Some(val.eq_ignore_ascii_case("true"));
            }
            "OnlyShowIn" => raw.only_show_in = Some(split_semicolon_list(val)),
            "NotShowIn" => raw.not_show_in = Some(split_semicolon_list(val)),
            // Intentionally do not filter NoDisplay=true: background autostart services rely on it.
            _ => {}
        }
    }

    raw
}

fn merge_raw(system: RawAutostartDesktop, user: RawAutostartDesktop) -> RawAutostartDesktop {
    RawAutostartDesktop {
        entry_type: user.entry_type.or(system.entry_type),
        name: user.name.or(system.name),
        comment: user.comment.or(system.comment),
        icon: user.icon.or(system.icon),
        exec: user.exec.or(system.exec),
        try_exec: user.try_exec.or(system.try_exec),
        working_dir: user.working_dir.or(system.working_dir),
        terminal: user.terminal.or(system.terminal),
        hidden: user.hidden.or(system.hidden),
        gnome_autostart_enabled: user
            .gnome_autostart_enabled
            .or(system.gnome_autostart_enabled),
        only_show_in: user.only_show_in.or(system.only_show_in),
        not_show_in: user.not_show_in.or(system.not_show_in),
    }
}

fn raw_is_enabled(raw: &RawAutostartDesktop) -> bool {
    !raw.hidden.unwrap_or(false) && raw.gnome_autostart_enabled.unwrap_or(true)
}

fn eval_desktop_match(
    only_show_in: &[String],
    not_show_in: &[String],
    current_desktops: &[String],
) -> bool {
    for desktop in current_desktops {
        if only_show_in.iter().any(|d| d.eq_ignore_ascii_case(desktop)) {
            return true;
        }
        if not_show_in.iter().any(|d| d.eq_ignore_ascii_case(desktop)) {
            return false;
        }
    }
    only_show_in.is_empty()
}

fn eval_try_exec(try_exec: Option<&str>, path_env: Option<&OsStr>) -> bool {
    let Some(target) = try_exec.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    if target.contains('/') {
        is_executable_file(Path::new(target))
    } else {
        find_in_path(target, path_env)
    }
}

fn finalize_autostart_entry(
    filename: &str,
    raw: RawAutostartDesktop,
    current_desktops: &[String],
    path_env: Option<&OsStr>,
    source: AutostartSource,
    system_default_enabled: bool,
    user_path: Option<PathBuf>,
    system_path: Option<PathBuf>,
) -> Option<AutostartEntry> {
    if raw.entry_type.as_deref() != Some("Application") {
        return None;
    }
    let name = raw.name.as_ref()?.trim();
    if name.is_empty() {
        return None;
    }
    let exec = raw.exec.as_ref()?.trim();
    if exec.is_empty() {
        return None;
    }

    let enabled = raw_is_enabled(&raw);
    let only_show_in = raw.only_show_in.as_deref().unwrap_or(&[]);
    let not_show_in = raw.not_show_in.as_deref().unwrap_or(&[]);
    let matches_desktop = eval_desktop_match(only_show_in, not_show_in, current_desktops);
    let try_exec_ok = eval_try_exec(raw.try_exec.as_deref(), path_env);

    Some(AutostartEntry {
        filename: filename.to_string(),
        name: name.to_string(),
        comment: raw.comment,
        icon: raw.icon,
        exec: exec.to_string(),
        try_exec: raw.try_exec,
        working_dir: raw.working_dir,
        terminal: raw.terminal.unwrap_or(false),
        enabled,
        system_default_enabled,
        matches_desktop,
        try_exec_ok,
        source,
        user_path,
        system_path,
    })
}

/// Parses a standalone `.desktop` autostart entry, preserving `NoDisplay=true` entries.
pub fn parse_autostart_desktop(
    filename: &str,
    content: &str,
    current_desktops: &[String],
    path_env: Option<&OsStr>,
) -> Option<AutostartEntry> {
    let raw = parse_raw_autostart(content);
    finalize_autostart_entry(
        filename,
        raw,
        current_desktops,
        path_env,
        AutostartSource::User,
        false,
        None,
        None,
    )
}

fn read_autostart_dir(dir: &Path) -> BTreeMap<String, (PathBuf, RawAutostartDesktop)> {
    let mut map = BTreeMap::new();
    if !dir.is_dir() {
        return map;
    }
    let Ok(read_dir) = fs::read_dir(dir) else {
        return map;
    };

    let mut dir_entries: Vec<_> = read_dir.filter_map(Result::ok).collect();
    dir_entries.sort_by_key(|entry| entry.file_name());

    for entry in dir_entries {
        let path = entry.path();
        if path.extension().and_then(OsStr::to_str) != Some("desktop") || !path.is_file() {
            continue;
        }
        let Some(filename) = path.file_name().and_then(OsStr::to_str) else {
            continue;
        };
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        let raw = parse_raw_autostart(&content);
        map.insert(filename.to_string(), (path, raw));
    }

    map
}

/// Scans `user_dir` and `system_dirs`, merging user overrides over shadowed system entries.
pub fn scan_autostart_entries(
    user_dir: &Path,
    system_dirs: &[PathBuf],
    current_desktops: &[String],
) -> Vec<AutostartEntry> {
    let path_env = env::var_os("PATH");
    scan_autostart_entries_with_path(user_dir, system_dirs, current_desktops, path_env.as_deref())
}

fn scan_autostart_entries_with_path(
    user_dir: &Path,
    system_dirs: &[PathBuf],
    current_desktops: &[String],
    path_env: Option<&OsStr>,
) -> Vec<AutostartEntry> {
    let mut user_map = read_autostart_dir(user_dir);
    let mut system_map: BTreeMap<String, (PathBuf, RawAutostartDesktop)> = BTreeMap::new();

    for sys_dir in system_dirs {
        for (filename, pair) in read_autostart_dir(sys_dir) {
            system_map.entry(filename).or_insert(pair);
        }
    }

    let mut all_filenames = HashSet::new();
    all_filenames.extend(system_map.keys().cloned());
    all_filenames.extend(user_map.keys().cloned());

    let mut entries = Vec::new();
    for filename in all_filenames {
        let sys_entry = system_map.remove(&filename);
        let usr_entry = user_map.remove(&filename);

        let finalized = match (sys_entry, usr_entry) {
            (Some((sys_path, sys_raw)), Some((usr_path, usr_raw))) => {
                let sys_default_enabled = raw_is_enabled(&sys_raw);
                let merged = merge_raw(sys_raw, usr_raw);
                finalize_autostart_entry(
                    &filename,
                    merged,
                    current_desktops,
                    path_env,
                    AutostartSource::SystemOverriddenByUser,
                    sys_default_enabled,
                    Some(usr_path),
                    Some(sys_path),
                )
            }
            (Some((sys_path, sys_raw)), None) => {
                let sys_default_enabled = raw_is_enabled(&sys_raw);
                finalize_autostart_entry(
                    &filename,
                    sys_raw,
                    current_desktops,
                    path_env,
                    AutostartSource::System,
                    sys_default_enabled,
                    None,
                    Some(sys_path),
                )
            }
            (None, Some((usr_path, usr_raw))) => finalize_autostart_entry(
                &filename,
                usr_raw,
                current_desktops,
                path_env,
                AutostartSource::User,
                false,
                Some(usr_path),
                None,
            ),
            (None, None) => None,
        };

        if let Some(entry) = finalized {
            entries.push(entry);
        }
    }

    entries.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
            .then_with(|| a.filename.cmp(&b.filename))
    });
    entries
}

fn validate_entry_filename(filename: &str) -> Result<(), String> {
    if filename.is_empty()
        || filename == "."
        || filename == ".."
        || filename.contains('/')
        || filename.contains('\\')
        || filename.contains('\0')
    {
        return Err(format!("invalid autostart filename `{filename}`"));
    }
    Ok(())
}

fn sanitize_ini_value(s: &str) -> String {
    s.chars()
        .filter(|&c| c != '\r' && c != '\n' && c != '\0')
        .collect::<String>()
        .trim()
        .to_string()
}

fn format_desktop_file(
    name: &str,
    comment: Option<&str>,
    icon: Option<&str>,
    exec: &str,
    try_exec: Option<&str>,
    working_dir: Option<&str>,
    terminal: bool,
    enabled: bool,
) -> String {
    let mut out = String::from("[Desktop Entry]\nType=Application\n");
    out.push_str(&format!("Name={}\n", sanitize_ini_value(name)));
    if let Some(comment) = comment.map(sanitize_ini_value).filter(|s| !s.is_empty()) {
        out.push_str(&format!("Comment={comment}\n"));
    }
    if let Some(icon) = icon.map(sanitize_ini_value).filter(|s| !s.is_empty()) {
        out.push_str(&format!("Icon={icon}\n"));
    }
    out.push_str(&format!("Exec={}\n", sanitize_ini_value(exec)));
    if let Some(try_exec) = try_exec.map(sanitize_ini_value).filter(|s| !s.is_empty()) {
        out.push_str(&format!("TryExec={try_exec}\n"));
    }
    if let Some(working_dir) = working_dir
        .map(sanitize_ini_value)
        .filter(|s| !s.is_empty())
    {
        out.push_str(&format!("Path={working_dir}\n"));
    }
    out.push_str(&format!("Terminal={terminal}\n"));
    out.push_str(&format!("Hidden={}\n", !enabled));
    out.push_str(&format!("X-GNOME-Autostart-enabled={enabled}\n"));
    out
}

fn write_atomic(target: &Path, content: &str) -> Result<(), String> {
    let parent = target
        .parent()
        .ok_or_else(|| format!("missing parent directory for {}", target.display()))?;
    fs::create_dir_all(parent)
        .map_err(|err| format!("failed to create directory {}: {err}", parent.display()))?;

    let file_name = target
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or("autostart.desktop");
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".tmp.{file_name}.{}.{seq}", std::process::id()));

    let write_res = (|| -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("failed to write {}: {err}", tmp_path.display()));
    }

    if let Err(err) = fs::rename(&tmp_path, target) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("failed to install {}: {err}", target.display()));
    }

    Ok(())
}

/// Enables or disables an autostart entry without root by managing overrides in `user_dir`.
pub fn set_entry_enabled(
    user_dir: &Path,
    entry: &AutostartEntry,
    enabled: bool,
) -> Result<(), String> {
    validate_entry_filename(&entry.filename)?;
    fs::create_dir_all(user_dir)
        .map_err(|err| format!("failed to create {}: {err}", user_dir.display()))?;

    let target = user_dir.join(&entry.filename);
    if entry.source == AutostartSource::SystemOverriddenByUser
        && enabled
        && entry.system_default_enabled
    {
        return match fs::remove_file(&target) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
            Err(err) => Err(format!("failed to remove override {}: {err}", target.display())),
        };
    }

    let content = format_desktop_file(
        &entry.name,
        entry.comment.as_deref(),
        entry.icon.as_deref(),
        &entry.exec,
        entry.try_exec.as_deref(),
        entry.working_dir.as_deref(),
        entry.terminal,
        enabled,
    );
    write_atomic(&target, &content)
}

fn slugify_filename_base(name: &str) -> String {
    let mut slug = String::new();
    let mut last_dash = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash && !slug.is_empty() {
            slug.push('-');
            last_dash = true;
        }
    }
    let trimmed = slug.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "custom-autostart".to_string()
    } else {
        trimmed
    }
}

/// Creates a unique user `.desktop` autostart entry in `user_dir`.
pub fn add_custom_entry(
    user_dir: &Path,
    name: &str,
    exec: &str,
    comment: Option<&str>,
    icon: Option<&str>,
    terminal: bool,
) -> Result<PathBuf, String> {
    let clean_name = sanitize_ini_value(name);
    if clean_name.is_empty() {
        return Err("autostart entry name must not be empty".to_string());
    }
    let clean_exec = sanitize_ini_value(exec);
    if clean_exec.is_empty() {
        return Err("autostart entry command must not be empty".to_string());
    }
    let clean_comment = comment.map(sanitize_ini_value).filter(|s| !s.is_empty());
    let clean_icon = icon.map(sanitize_ini_value).filter(|s| !s.is_empty());

    fs::create_dir_all(user_dir)
        .map_err(|err| format!("failed to create {}: {err}", user_dir.display()))?;

    let base = slugify_filename_base(&clean_name);
    let mut suffix = 1usize;
    let target = loop {
        let filename = if suffix == 1 {
            format!("{base}.desktop")
        } else {
            format!("{base}-{suffix}.desktop")
        };
        let candidate = user_dir.join(&filename);
        if fs::symlink_metadata(&candidate).is_err() {
            break candidate;
        }
        suffix += 1;
    };

    let content = format_desktop_file(
        &clean_name,
        clean_comment.as_deref(),
        clean_icon.as_deref(),
        &clean_exec,
        None,
        None,
        terminal,
        true,
    );
    write_atomic(&target, &content)?;
    Ok(target)
}

/// Deletes a user autostart entry file inside `user_dir`, refusing path traversal or system entries.
pub fn remove_user_entry(user_dir: &Path, entry: &AutostartEntry) -> Result<(), String> {
    validate_entry_filename(&entry.filename)?;
    if entry.source == AutostartSource::System {
        return Err("cannot remove system autostart entry".to_string());
    }
    let target = user_dir.join(&entry.filename);
    fs::remove_file(&target).map_err(|err| format!("failed to remove {}: {err}", target.display()))
}

fn sanitize_session_key(raw: &str) -> String {
    let sanitized: String = raw
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '_' })
        .collect();
    if sanitized.is_empty() || sanitized == "." || sanitized == ".." {
        "default".to_string()
    } else {
        sanitized
    }
}

fn resolve_session_key() -> String {
    let raw = env::var("XDG_SESSION_ID")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            env::var("WAYLAND_DISPLAY")
                .ok()
                .filter(|s| !s.trim().is_empty())
        });
    match raw {
        Some(val) => sanitize_session_key(&val),
        None => "default".to_string(),
    }
}

fn claim_session_sentinel() -> Result<bool, String> {
    let Some(runtime_dir) = env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) else {
        log::debug!("XDG_RUNTIME_DIR unset/empty; skipping autostart session sentinel");
        return Ok(true);
    };

    let session_key = resolve_session_key();
    let sentinel = PathBuf::from(runtime_dir).join(format!("tema-autostart-{session_key}.done"));
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&sentinel)
    {
        Ok(mut file) => {
            let _ = writeln!(file, "{}", std::process::id());
            Ok(true)
        }
        Err(err) if err.kind() == ErrorKind::AlreadyExists => Ok(false),
        Err(err) => {
            Err(format!("failed to create autostart sentinel {}: {err}", sentinel.display()))
        }
    }
}

fn is_systemd_autostart_active() -> bool {
    match Command::new("systemctl")
        .args(["--user", "is-active", "xdg-desktop-autostart.target"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        Ok(output) => {
            let state = String::from_utf8_lossy(&output.stdout);
            matches!(state.trim(), "active" | "activating")
        }
        Err(err) if err.kind() == ErrorKind::NotFound => false,
        Err(err) => {
            log::debug!("systemctl --user is-active xdg-desktop-autostart.target failed: {err}");
            false
        }
    }
}

fn spawn_autostart_entry(
    entry: &AutostartEntry,
    terminal_override: Option<&str>,
) -> Result<(), String> {
    let mut argv = parse_exec_argv(&entry.exec, &entry.name, entry.icon.as_deref());
    if argv.is_empty() {
        return Err("empty autostart Exec command".to_string());
    }

    if entry.terminal {
        let mut term_argv = resolve_terminal_argv(terminal_override)?;
        term_argv.extend(argv);
        argv = term_argv;
    }

    let Some((program, args)) = argv.split_first() else {
        return Err("empty autostart Exec command".to_string());
    };

    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    if let Some(dir) = entry
        .working_dir
        .as_deref()
        .map(Path::new)
        .filter(|d| d.is_dir())
    {
        cmd.current_dir(dir);
    }

    // SAFETY: `setsid()` is async-signal-safe and detaches the child into its own session.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let child = cmd
        .spawn()
        .map_err(|err| format!("failed to spawn {program}: {err}"))?;
    reap_child_detached(child);
    Ok(())
}

/// Runs all eligible (`enabled && matches_desktop && try_exec_ok`) autostart entries once per session.
/// Returns `Ok(count)` launched, or `Ok(0)` if skipped by session sentinel or active `xdg-desktop-autostart.target`.
pub fn run_session_autostart_once(terminal_override: Option<&str>) -> Result<usize, String> {
    if !claim_session_sentinel()? {
        log::debug!("autostart sentinel already claimed; skipping");
        return Ok(0);
    }

    if is_systemd_autostart_active() {
        log::debug!("xdg-desktop-autostart.target is active; skipping tema-shell autostart");
        return Ok(0);
    }

    let user_dir = user_autostart_dir();
    let system_dirs = system_autostart_dirs();
    let desktops = current_desktops();
    let entries = scan_autostart_entries(&user_dir, &system_dirs, &desktops);

    let mut launched = 0usize;
    for entry in entries {
        if !(entry.enabled && entry.matches_desktop && entry.try_exec_ok) {
            continue;
        }
        match spawn_autostart_entry(&entry, terminal_override) {
            Ok(()) => launched += 1,
            Err(err) => {
                log::warn!(
                    "failed to launch autostart entry `{}` ({}): {err}",
                    entry.name,
                    entry.filename
                );
            }
        }
    }

    Ok(launched)
}

#[cfg(test)]
mod tests {
    use std::{
        ffi::OsString,
        os::unix::fs::PermissionsExt,
        time::{SystemTime, UNIX_EPOCH},
    };

    use super::*;

    fn temp_dir(prefix: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir()
            .join(format!("tema-shell-autostart-{prefix}-{}-{nanos}-{seq}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn parser_keeps_nodisplay_and_filters_only_not_show_in() {
        let bin_dir = temp_dir("try-exec");
        let exec_bin = bin_dir.join("my-daemon");
        fs::write(&exec_bin, "#!/bin/sh\nexit 0\n").unwrap();
        let mut perms = fs::metadata(&exec_bin).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&exec_bin, perms).unwrap();
        let path_env = OsString::from(&bin_dir);

        let nodisplay = "\
[Desktop Entry]
Type=Application
Name=Background Agent
Comment=Runs quietly
Icon=agent
Exec=my-daemon --bg
TryExec=my-daemon
Path=/tmp
Terminal=true
NoDisplay=true
OnlyShowIn=GNOME;Tema;
";
        let desktops = vec!["tema".to_string(), "wlroots".to_string()];
        let entry = parse_autostart_desktop(
            "agent.desktop",
            nodisplay,
            &desktops,
            Some(path_env.as_os_str()),
        )
        .expect("NoDisplay=true must be preserved");
        assert_eq!(entry.filename, "agent.desktop");
        assert_eq!(entry.name, "Background Agent");
        assert_eq!(entry.comment.as_deref(), Some("Runs quietly"));
        assert_eq!(entry.icon.as_deref(), Some("agent"));
        assert_eq!(entry.exec, "my-daemon --bg");
        assert_eq!(entry.try_exec.as_deref(), Some("my-daemon"));
        assert_eq!(entry.working_dir.as_deref(), Some("/tmp"));
        assert!(entry.terminal);
        assert!(entry.enabled);
        assert!(entry.matches_desktop);
        assert!(entry.try_exec_ok);

        // Priority order: "GNOME" matches NotShowIn before "tema" matches OnlyShowIn.
        let priority_content = "\
[Desktop Entry]
Type=Application
Name=Priority Test
Exec=true
OnlyShowIn=tema;
NotShowIn=GNOME;
";
        let gnome_first = vec!["GNOME".to_string(), "tema".to_string()];
        let entry_gnome_first =
            parse_autostart_desktop("prio.desktop", priority_content, &gnome_first, None).unwrap();
        assert!(!entry_gnome_first.matches_desktop);

        let tema_first = vec!["tema".to_string(), "GNOME".to_string()];
        let entry_tema_first =
            parse_autostart_desktop("prio.desktop", priority_content, &tema_first, None).unwrap();
        assert!(entry_tema_first.matches_desktop);

        // Non-empty OnlyShowIn with no matching desktop -> matches_desktop = false.
        let kde_only = "[Desktop Entry]\nType=Application\nName=KDE\nExec=true\nOnlyShowIn=KDE;\n";
        assert!(
            !parse_autostart_desktop("kde.desktop", kde_only, &tema_first, None)
                .unwrap()
                .matches_desktop
        );

        // Hidden=true and X-GNOME-Autostart-enabled=false -> enabled = false.
        let disabled_gnome = "\
[Desktop Entry]
Type=Application
Name=Disabled
Exec=true
TryExec=definitely-missing-binary
X-GNOME-Autostart-enabled=false
";
        let parsed_disabled = parse_autostart_desktop(
            "dis.desktop",
            disabled_gnome,
            &tema_first,
            Some(path_env.as_os_str()),
        )
        .unwrap();
        assert!(!parsed_disabled.enabled);
        assert!(!parsed_disabled.try_exec_ok);

        let hidden_entry =
            "[Desktop Entry]\nType=Application\nName=Hidden\nExec=true\nHidden=true\n";
        assert!(
            !parse_autostart_desktop("hidden.desktop", hidden_entry, &tema_first, None)
                .unwrap()
                .enabled
        );

        let link_entry = "[Desktop Entry]\nType=Link\nName=Docs\nURL=https://example.com\n";
        assert!(parse_autostart_desktop("link.desktop", link_entry, &tema_first, None).is_none());

        assert_eq!(
            current_desktops_from(Some(" GNOME : tema :: ")),
            vec!["GNOME".to_string(), "tema".to_string()]
        );
        assert_eq!(current_desktops_from(None), vec!["tema".to_string()]);
        assert_eq!(sanitize_session_key("/run/user/1000/wayland-0"), "_run_user_1000_wayland-0");

        let _ = fs::remove_dir_all(&bin_dir);
    }

    #[test]
    fn scanner_inherits_system_metadata_on_minimal_user_override() {
        let root = temp_dir("inherit");
        let user_dir = root.join("user");
        let sys_dir = root.join("system");
        fs::create_dir_all(&user_dir).unwrap();
        fs::create_dir_all(&sys_dir).unwrap();

        let sys_file = sys_dir.join("nextcloud.desktop");
        fs::write(
            &sys_file,
            "\
[Desktop Entry]
Type=Application
Name=Nextcloud
Comment=Desktop Sync Client
Icon=Nextcloud
Exec=/bin/true --background
Path=/tmp
Terminal=false
NoDisplay=true
OnlyShowIn=tema;
",
        )
        .unwrap();

        let usr_file = user_dir.join("nextcloud.desktop");
        fs::write(&usr_file, "[Desktop Entry]\nHidden=true\n").unwrap();

        let entries = scan_autostart_entries(&user_dir, &[sys_dir], &["tema".to_string()]);
        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        assert_eq!(entry.filename, "nextcloud.desktop");
        assert_eq!(entry.name, "Nextcloud");
        assert_eq!(entry.comment.as_deref(), Some("Desktop Sync Client"));
        assert_eq!(entry.icon.as_deref(), Some("Nextcloud"));
        assert_eq!(entry.exec, "/bin/true --background");
        assert_eq!(entry.working_dir.as_deref(), Some("/tmp"));
        assert!(!entry.terminal);
        assert!(!entry.enabled);
        assert!(entry.system_default_enabled);
        assert!(entry.matches_desktop);
        assert_eq!(entry.source, AutostartSource::SystemOverriddenByUser);
        assert_eq!(entry.user_path.as_deref(), Some(usr_file.as_path()));
        assert_eq!(entry.system_path.as_deref(), Some(sys_file.as_path()));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn set_enabled_toggles_system_and_user_entries_without_root() {
        let root = temp_dir("toggle");
        let user_dir = root.join("user");
        let sys_dir = root.join("system");
        fs::create_dir_all(&sys_dir).unwrap();

        let sys_default_on = "\
[Desktop Entry]
Type=Application
Name=Polkit Agent
Comment=Authentication Dialog
Icon=dialog-password
Exec=/bin/true
OnlyShowIn=tema;
";
        let sys_default_off = "\
[Desktop Entry]
Type=Application
Name=Optional Service
Exec=/bin/true
X-GNOME-Autostart-enabled=false
";
        fs::write(sys_dir.join("polkit.desktop"), sys_default_on).unwrap();
        fs::write(sys_dir.join("optional.desktop"), sys_default_off).unwrap();
        fs::create_dir_all(&user_dir).unwrap();
        fs::write(
            user_dir.join("custom.desktop"),
            "[Desktop Entry]\nType=Application\nName=Custom\nExec=/bin/true\n",
        )
        .unwrap();

        let desktops = vec!["tema".to_string()];
        let sys_dirs = vec![sys_dir.clone()];
        let entries = scan_autostart_entries(&user_dir, &sys_dirs, &desktops);
        let polkit = entries
            .iter()
            .find(|e| e.filename == "polkit.desktop")
            .unwrap();
        let optional = entries
            .iter()
            .find(|e| e.filename == "optional.desktop")
            .unwrap();
        let custom = entries
            .iter()
            .find(|e| e.filename == "custom.desktop")
            .unwrap();

        assert_eq!(polkit.source, AutostartSource::System);
        assert!(polkit.enabled);
        assert!(polkit.system_default_enabled);

        // Disabling a system entry creates an override in user_dir without touching sys_dir.
        set_entry_enabled(&user_dir, polkit, false).unwrap();
        assert!(user_dir.join("polkit.desktop").exists());
        assert_eq!(fs::read_to_string(sys_dir.join("polkit.desktop")).unwrap(), sys_default_on);

        let entries = scan_autostart_entries(&user_dir, &sys_dirs, &desktops);
        let polkit = entries
            .iter()
            .find(|e| e.filename == "polkit.desktop")
            .unwrap();
        assert_eq!(polkit.source, AutostartSource::SystemOverriddenByUser);
        assert!(!polkit.enabled);
        assert!(polkit.system_default_enabled);
        assert!(polkit.matches_desktop);

        // Re-enabling a SystemOverriddenByUser entry whose system default is enabled removes the override.
        set_entry_enabled(&user_dir, polkit, true).unwrap();
        assert!(!user_dir.join("polkit.desktop").exists());
        let entries = scan_autostart_entries(&user_dir, &sys_dirs, &desktops);
        let polkit = entries
            .iter()
            .find(|e| e.filename == "polkit.desktop")
            .unwrap();
        assert_eq!(polkit.source, AutostartSource::System);
        assert!(polkit.enabled);

        // Enabling a disabled-by-default system entry writes user override instead of deleting.
        assert!(!optional.enabled);
        assert!(!optional.system_default_enabled);
        set_entry_enabled(&user_dir, optional, true).unwrap();
        assert!(user_dir.join("optional.desktop").exists());
        let entries = scan_autostart_entries(&user_dir, &sys_dirs, &desktops);
        let optional = entries
            .iter()
            .find(|e| e.filename == "optional.desktop")
            .unwrap();
        assert_eq!(optional.source, AutostartSource::SystemOverriddenByUser);
        assert!(optional.enabled);
        assert!(!optional.system_default_enabled);
        // Calling set_entry_enabled(..., true) again preserves the override because system default is false.
        set_entry_enabled(&user_dir, optional, true).unwrap();
        assert!(user_dir.join("optional.desktop").exists());

        // Toggling a user entry updates Hidden / X-GNOME-Autostart-enabled in place.
        set_entry_enabled(&user_dir, custom, false).unwrap();
        let entries = scan_autostart_entries(&user_dir, &sys_dirs, &desktops);
        let custom = entries
            .iter()
            .find(|e| e.filename == "custom.desktop")
            .unwrap();
        assert!(!custom.enabled);
        assert_eq!(custom.source, AutostartSource::User);

        // Traversal filename is rejected.
        let mut bad = custom.clone();
        bad.filename = "../evil.desktop".to_string();
        assert!(set_entry_enabled(&user_dir, &bad, false).is_err());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn add_and_remove_custom_entry_roundtrip() {
        let root = temp_dir("custom");
        let user_dir = root.join("autostart");

        assert!(add_custom_entry(&user_dir, "   \n", "/bin/true", None, None, false).is_err());
        assert!(add_custom_entry(&user_dir, "My App", " \r\n ", None, None, false).is_err());

        let first_path = add_custom_entry(
            &user_dir,
            "My\nCustom App",
            "/bin/true\r\n--arg",
            Some("Line1\nLine2"),
            Some("app-icon\n"),
            true,
        )
        .unwrap();
        assert_eq!(first_path.file_name().unwrap(), "mycustom-app.desktop");

        let second_path =
            add_custom_entry(&user_dir, "MyCustom App", "/bin/true", None, None, false).unwrap();
        assert_ne!(first_path, second_path);
        assert_eq!(second_path.file_name().unwrap(), "mycustom-app-2.desktop");

        let entries = scan_autostart_entries(&user_dir, &[], &["tema".to_string()]);
        assert_eq!(entries.len(), 2);
        let first = entries
            .iter()
            .find(|e| e.filename == "mycustom-app.desktop")
            .unwrap();
        assert_eq!(first.name, "MyCustom App");
        assert_eq!(first.exec, "/bin/true--arg");
        assert_eq!(first.comment.as_deref(), Some("Line1Line2"));
        assert_eq!(first.icon.as_deref(), Some("app-icon"));
        assert!(first.terminal);
        assert!(first.enabled);
        assert_eq!(first.source, AutostartSource::User);

        // Path traversal and system entry removal are rejected.
        let mut traversal = first.clone();
        traversal.filename = "../escape.desktop".to_string();
        assert!(remove_user_entry(&user_dir, &traversal).is_err());

        let mut sys_entry = first.clone();
        sys_entry.source = AutostartSource::System;
        assert!(remove_user_entry(&user_dir, &sys_entry).is_err());

        remove_user_entry(&user_dir, first).unwrap();
        assert!(!first_path.exists());
        let remaining = scan_autostart_entries(&user_dir, &[], &["tema".to_string()]);
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].filename, "mycustom-app-2.desktop");

        let _ = fs::remove_dir_all(&root);
    }
}
