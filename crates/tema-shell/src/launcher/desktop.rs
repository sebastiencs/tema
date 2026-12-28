use std::{
    collections::{HashMap, HashSet},
    env,
    ffi::{OsStr, OsString},
    io::ErrorKind,
    os::fd::{AsRawFd, RawFd},
    path::{Path, PathBuf},
};

use inotify::{Inotify, WatchDescriptor, WatchMask};

const MAX_SCAN_DEPTH: usize = 8;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DesktopAction {
    pub id: String,
    pub name: String,
    pub icon: Option<String>,
    pub exec: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DesktopEntry {
    /// Freedesktop desktop ID without `.desktop` suffix (e.g. `"org.mozilla.firefox"` or `"foo-bar"` for subdirs).
    pub id: String,
    pub name: String,
    pub generic_name: Option<String>,
    pub comment: Option<String>,
    pub icon: Option<String>,
    pub exec: String,
    pub working_dir: Option<PathBuf>,
    pub terminal: bool,
    pub keywords: Vec<String>,
    pub categories: Vec<String>,
    pub startup_wm_class: Option<String>,
    pub actions: Vec<DesktopAction>,
}

pub fn xdg_application_dirs() -> Vec<PathBuf> {
    xdg_application_dirs_from(
        env::var_os("XDG_DATA_HOME").as_deref(),
        env::var_os("HOME").as_deref(),
        env::var_os("XDG_DATA_DIRS").as_deref(),
    )
}

fn xdg_application_dirs_from(
    xdg_data_home: Option<&OsStr>,
    home: Option<&OsStr>,
    xdg_data_dirs: Option<&OsStr>,
) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut push_unique = |path: PathBuf| {
        if !dirs.contains(&path) {
            dirs.push(path);
        }
    };

    if let Some(data_home) = xdg_data_home.filter(|v| !v.is_empty()) {
        push_unique(PathBuf::from(data_home).join("applications"));
    } else if let Some(home_dir) = home.filter(|v| !v.is_empty()) {
        push_unique(PathBuf::from(home_dir).join(".local/share/applications"));
    }

    if let Some(data_dirs) = xdg_data_dirs.filter(|v| !v.is_empty()) {
        for dir in env::split_paths(data_dirs) {
            if !dir.as_os_str().is_empty() {
                push_unique(dir.join("applications"));
            }
        }
    } else {
        push_unique(PathBuf::from("/usr/local/share/applications"));
        push_unique(PathBuf::from("/usr/share/applications"));
    }

    dirs
}

#[derive(Default)]
struct RawAction {
    name: Option<String>,
    icon: Option<String>,
    exec: Option<String>,
}

enum IniSection {
    None,
    DesktopEntry,
    Action(String),
    Other,
}

pub fn parse_desktop_entry(id: &str, content: &str) -> Option<DesktopEntry> {
    let mut section = IniSection::None;

    let mut entry_type: Option<String> = None;
    let mut no_display = false;
    let mut hidden = false;
    let mut name: Option<String> = None;
    let mut generic_name: Option<String> = None;
    let mut comment: Option<String> = None;
    let mut icon: Option<String> = None;
    let mut exec: Option<String> = None;
    let mut working_dir: Option<PathBuf> = None;
    let mut terminal = false;
    let mut startup_wm_class: Option<String> = None;
    let mut keywords: Vec<String> = Vec::new();
    let mut categories: Vec<String> = Vec::new();
    let mut action_ids: Vec<String> = Vec::new();
    let mut action_map: HashMap<String, RawAction> = HashMap::new();

    for raw_line in content.lines() {
        let line = raw_line.trim().trim_start_matches('\u{feff}');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }

        if let Some(header) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            if header == "Desktop Entry" {
                section = IniSection::DesktopEntry;
            } else if let Some(action_id) = header.strip_prefix("Desktop Action ") {
                let action_id = action_id.trim();
                if action_id.is_empty() {
                    section = IniSection::Other;
                } else {
                    section = IniSection::Action(action_id.to_string());
                }
            } else {
                section = IniSection::Other;
            }
            continue;
        }

        let Some((raw_key, raw_val)) = line.split_once('=') else {
            continue;
        };
        let key = raw_key.trim();
        // Ignore localized keys such as Name[fr] rather than overwriting base keys.
        if key.is_empty() || key.contains('[') {
            continue;
        }
        let val = raw_val.trim();

        match &section {
            IniSection::DesktopEntry => match key {
                "Type" => entry_type = Some(val.to_string()),
                "NoDisplay" => no_display = val.eq_ignore_ascii_case("true"),
                "Hidden" => hidden = val.eq_ignore_ascii_case("true"),
                "Name" => name = non_empty_string(val),
                "GenericName" => generic_name = non_empty_string(val),
                "Comment" => comment = non_empty_string(val),
                "Icon" => icon = non_empty_string(val),
                "Exec" => exec = non_empty_string(val),
                "Path" => working_dir = non_empty_string(val).map(PathBuf::from),
                "Terminal" => terminal = val.eq_ignore_ascii_case("true"),
                "StartupWMClass" => startup_wm_class = non_empty_string(val),
                "Keywords" => keywords = split_semicolon_list(val),
                "Categories" => categories = split_semicolon_list(val),
                "Actions" => action_ids = split_semicolon_list(val),
                _ => {}
            },
            IniSection::Action(action_id) => {
                let raw = action_map.entry(action_id.clone()).or_default();
                match key {
                    "Name" => raw.name = non_empty_string(val),
                    "Icon" => raw.icon = non_empty_string(val),
                    "Exec" => raw.exec = non_empty_string(val),
                    _ => {}
                }
            }
            IniSection::None | IniSection::Other => {}
        }
    }

    if entry_type.as_deref() != Some("Application") || no_display || hidden {
        return None;
    }

    let name = name?;
    let exec = exec?;

    let mut seen_actions = HashSet::new();
    let mut actions = Vec::new();
    for action_id in action_ids {
        if !seen_actions.insert(action_id.clone()) {
            continue;
        }
        if let Some(raw) = action_map.remove(&action_id) {
            if let (Some(action_name), Some(action_exec)) = (raw.name, raw.exec) {
                actions.push(DesktopAction {
                    id: action_id,
                    name: action_name,
                    icon: raw.icon,
                    exec: action_exec,
                });
            }
        }
    }

    Some(DesktopEntry {
        id: id.to_string(),
        name,
        generic_name,
        comment,
        icon,
        exec,
        working_dir,
        terminal,
        keywords,
        categories,
        startup_wm_class,
        actions,
    })
}

fn non_empty_string(s: &str) -> Option<String> {
    if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

pub(crate) fn split_semicolon_list(s: &str) -> Vec<String> {
    s.split(';')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(ToString::to_string)
        .collect()
}

pub fn scan_desktop_dirs(dirs: &[PathBuf]) -> Vec<DesktopEntry> {
    let mut seen = HashSet::new();
    let mut entries = Vec::new();

    for root in dirs {
        if !root.is_dir() {
            continue;
        }
        let mut visited_dirs = HashSet::new();
        if let Ok(canon) = std::fs::canonicalize(root) {
            visited_dirs.insert(canon);
        }
        scan_dir_recursive(root, root, 0, &mut visited_dirs, &mut seen, &mut entries);
    }

    entries.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
            .then_with(|| a.id.cmp(&b.id))
    });
    entries
}

/// Resolves a portal/Flatpak/XDG `app_id` (with or without `.desktop` suffix)
/// to a matching `DesktopEntry` using exact ID, case-insensitive ID, or
/// `StartupWMClass` match.
pub fn find_desktop_entry_by_app_id<'a>(
    entries: &'a [DesktopEntry],
    app_id: &str,
) -> Option<&'a DesktopEntry> {
    let trimmed = app_id.trim();
    let normalized = trimmed.strip_suffix(".desktop").unwrap_or(trimmed);
    if normalized.is_empty() {
        return None;
    }

    if let Some(exact) = entries.iter().find(|entry| entry.id == normalized) {
        return Some(exact);
    }

    if let Some(case_insensitive) = entries
        .iter()
        .find(|entry| entry.id.eq_ignore_ascii_case(normalized))
    {
        return Some(case_insensitive);
    }

    entries.iter().find(|entry| {
        entry
            .startup_wm_class
            .as_deref()
            .is_some_and(|w| w.eq_ignore_ascii_case(normalized))
    })
}

fn scan_dir_recursive(
    root: &Path,
    dir: &Path,
    depth: usize,
    visited_dirs: &mut HashSet<PathBuf>,
    seen: &mut HashSet<String>,
    entries: &mut Vec<DesktopEntry>,
) {
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return;
    };

    let mut dir_entries: Vec<_> = read_dir.filter_map(Result::ok).collect();
    dir_entries.sort_by_key(|entry| entry.file_name());

    for entry in dir_entries {
        let path = entry.path();
        if path.is_dir() {
            if depth < MAX_SCAN_DEPTH {
                if let Ok(canon) = std::fs::canonicalize(&path) {
                    if visited_dirs.insert(canon) {
                        scan_dir_recursive(root, &path, depth + 1, visited_dirs, seen, entries);
                    }
                }
            }
            continue;
        }

        if path.extension().and_then(OsStr::to_str) != Some("desktop") || !path.is_file() {
            continue;
        }

        let Some(id) = desktop_id_from_path(root, &path) else {
            continue;
        };

        // Insert immediately so higher-precedence Hidden/NoDisplay overrides shadow lower dirs.
        if !seen.insert(id.clone()) {
            continue;
        }

        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };

        if let Some(parsed) = parse_desktop_entry(&id, &content) {
            entries.push(parsed);
        }
    }
}

fn desktop_id_from_path(root: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(root).ok()?;
    let stem = rel.with_extension("");
    let parts: Vec<String> = stem
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("-"))
    }
}

pub fn parse_exec_argv(exec: &str, name: &str, icon: Option<&str>) -> Vec<String> {
    tokenize_command(exec, Some((name, icon)))
}

fn tokenize_plain_argv(cmd: &str) -> Vec<String> {
    tokenize_command(cmd, None)
}

fn tokenize_command(input: &str, expand_fields: Option<(&str, Option<&str>)>) -> Vec<String> {
    #[derive(Clone, Copy, Eq, PartialEq)]
    enum Quote {
        None,
        Single,
        Double,
    }

    let mut out = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut had_field_code = false;
    let mut quote = Quote::None;
    let mut chars = input.chars().peekable();

    let flush_token = |out: &mut Vec<String>,
                       current: &mut String,
                       in_token: &mut bool,
                       had_field_code: &mut bool| {
        if *in_token {
            if !current.is_empty() || !*had_field_code {
                out.push(std::mem::take(current));
            } else {
                current.clear();
            }
            *in_token = false;
            *had_field_code = false;
        }
    };

    while let Some(ch) = chars.next() {
        if ch == '%' {
            if let Some((name, icon)) = expand_fields {
                in_token = true;
                match chars.peek().copied() {
                    Some('%') => {
                        chars.next();
                        current.push('%');
                        continue;
                    }
                    Some('c') => {
                        chars.next();
                        had_field_code = true;
                        current.push_str(name);
                        continue;
                    }
                    Some('i') => {
                        chars.next();
                        had_field_code = true;
                        if let Some(icon_name) = icon.filter(|s| !s.is_empty()) {
                            if !current.is_empty() {
                                out.push(std::mem::take(&mut current));
                            }
                            out.push("--icon".to_string());
                            current.push_str(icon_name);
                        }
                        continue;
                    }
                    Some(code)
                        if matches!(
                            code,
                            'f' | 'F' | 'u' | 'U' | 'k' | 'd' | 'D' | 'n' | 'N' | 'v' | 'm'
                        ) =>
                    {
                        chars.next();
                        had_field_code = true;
                        continue;
                    }
                    _ => {
                        current.push('%');
                        continue;
                    }
                }
            }
        }

        match quote {
            Quote::None => match ch {
                c if c.is_whitespace() => {
                    flush_token(&mut out, &mut current, &mut in_token, &mut had_field_code);
                }
                '\'' => {
                    in_token = true;
                    quote = Quote::Single;
                }
                '"' => {
                    in_token = true;
                    quote = Quote::Double;
                }
                '\\' => {
                    in_token = true;
                    if let Some(escaped) = chars.next() {
                        current.push(escaped);
                    }
                }
                c => {
                    in_token = true;
                    current.push(c);
                }
            },
            Quote::Single => match ch {
                '\'' => quote = Quote::None,
                c => current.push(c),
            },
            Quote::Double => match ch {
                '"' => quote = Quote::None,
                '\\' => {
                    if let Some(&next) = chars.peek() {
                        if matches!(next, '"' | '\\' | '$' | '`') {
                            chars.next();
                            current.push(next);
                        } else {
                            current.push('\\');
                        }
                    } else {
                        current.push('\\');
                    }
                }
                c => current.push(c),
            },
        }
    }

    flush_token(&mut out, &mut current, &mut in_token, &mut had_field_code);
    out
}

const TERMINAL_CANDIDATES: &[(&str, &[&str])] = &[
    ("xdg-terminal-exec", &[]),
    ("alacritty", &["-e"]),
    ("ghostty", &["-e"]),
    ("foot", &[]),
    ("kitty", &[]),
    ("wezterm", &["start", "--"]),
    ("rio", &["-e"]),
    ("ptyxis", &["--"]),
    ("gnome-terminal", &["--"]),
    ("konsole", &["-e"]),
    ("xfce4-terminal", &["-x"]),
    ("xterm", &["-e"]),
];

fn default_exec_args_for_terminal(program: &str) -> &'static [&'static str] {
    let bin = Path::new(program)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(program);
    for (name, args) in TERMINAL_CANDIDATES {
        if bin.eq_ignore_ascii_case(name) {
            return args;
        }
    }
    &["-e"]
}

pub(crate) fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111 != 0))
}

pub(crate) fn find_in_path(bin: &str, path_env: Option<&OsStr>) -> bool {
    let Some(path_env) = path_env.filter(|v| !v.is_empty()) else {
        return false;
    };
    std::env::split_paths(path_env)
        .any(|dir| !dir.as_os_str().is_empty() && is_executable_file(&dir.join(bin)))
}

fn resolve_terminal_argv_with(
    configured: Option<&str>,
    env_terminal: Option<&str>,
    path_env: Option<&OsStr>,
) -> Result<Vec<String>, String> {
    if let Some(cmd) = configured {
        let argv = tokenize_plain_argv(cmd);
        if argv.is_empty() {
            return Err("empty terminal command".to_string());
        }
        return Ok(argv);
    }

    if let Some(env_cmd) = env_terminal.map(str::trim).filter(|s| !s.is_empty()) {
        let mut argv = tokenize_plain_argv(env_cmd);
        if !argv.is_empty() {
            if argv.len() == 1 {
                for &flag in default_exec_args_for_terminal(&argv[0]) {
                    argv.push(flag.to_string());
                }
            }
            return Ok(argv);
        }
    }

    for (bin, args) in TERMINAL_CANDIDATES {
        if find_in_path(bin, path_env) {
            let mut argv = Vec::with_capacity(1 + args.len());
            argv.push((*bin).to_string());
            argv.extend(args.iter().map(|a| (*a).to_string()));
            return Ok(argv);
        }
    }

    Err("no terminal emulator found (set launcher terminal=\"...\" in config.kdl or $TERMINAL)"
        .to_string())
}

/// Resolve the terminal command prefix used to wrap `Terminal=true` desktop entries.
///
/// Precedence: explicit `config.kdl` `launcher.terminal` -> `$TERMINAL` -> `xdg-terminal-exec` ->
/// first installed terminal found in `$PATH`.
pub fn resolve_terminal_argv(configured: Option<&str>) -> Result<Vec<String>, String> {
    let env_term = std::env::var("TERMINAL").ok();
    let path_env = std::env::var_os("PATH");
    resolve_terminal_argv_with(configured, env_term.as_deref(), path_env.as_deref())
}

fn build_desktop_argv(
    entry: &DesktopEntry,
    action_exec: Option<&str>,
    terminal_cmd: Option<&str>,
) -> Result<Vec<String>, String> {
    let exec_str = action_exec.unwrap_or(&entry.exec);
    let argv = parse_exec_argv(exec_str, &entry.name, entry.icon.as_deref());
    if argv.is_empty() {
        return Err("empty desktop entry Exec command".to_string());
    }

    if entry.terminal && action_exec.is_none() {
        let mut term_argv = resolve_terminal_argv(terminal_cmd)?;
        term_argv.extend(argv);
        return Ok(term_argv);
    }

    Ok(argv)
}

fn activation_env(token: Option<&str>) -> Vec<(&'static str, &str)> {
    match token.filter(|t| !t.is_empty()) {
        Some(t) => vec![("XDG_ACTIVATION_TOKEN", t), ("DESKTOP_STARTUP_ID", t)],
        None => Vec::new(),
    }
}

pub fn spawn_desktop_entry(
    entry: &DesktopEntry,
    action_exec: Option<&str>,
    terminal_cmd: Option<&str>,
    activation_token: Option<&str>,
) -> Result<(), String> {
    let argv = build_desktop_argv(entry, action_exec, terminal_cmd)?;
    let (program, args) = argv
        .split_first()
        .ok_or("empty desktop entry Exec command")?;

    let os_args: Vec<OsString> = args.iter().map(OsString::from).collect();
    let env = activation_env(activation_token);
    let child = crate::app_scope::spawn_scoped_command_with_env(
        program,
        &os_args,
        &entry.id,
        Some(&entry.name),
        entry.working_dir.as_deref(),
        false,
        &env,
    )
    .map_err(|err| format!("failed to spawn {program}: {err}"))?;
    reap_child_detached(child);
    Ok(())
}

pub fn spawn_shell_command(command: &str, activation_token: Option<&str>) -> Result<(), String> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return Err("empty shell command".to_string());
    }

    let app_id = trimmed.split_whitespace().next().unwrap_or("shell");
    let args = [OsString::from("-c"), OsString::from(trimmed)];
    let env = activation_env(activation_token);
    let child = crate::app_scope::spawn_scoped_command_with_env(
        "/bin/sh",
        &args,
        app_id,
        Some(trimmed),
        None,
        false,
        &env,
    )
    .map_err(|err| format!("failed to spawn shell command: {err}"))?;
    reap_child_detached(child);
    Ok(())
}

pub(crate) fn reap_child_detached(mut child: std::process::Child) {
    if let Err(err) = std::thread::Builder::new()
        .name("tema-launch-reap".into())
        .spawn(move || {
            if let Err(err) = child.wait() {
                log::debug!("failed to wait on launched process: {err}");
            }
        })
    {
        log::debug!("failed to spawn launcher reaper thread: {err}");
    }
}

pub struct DesktopWatcher {
    inotify: Inotify,
    _watches: Vec<WatchDescriptor>,
}

impl DesktopWatcher {
    pub fn new(dirs: &[PathBuf]) -> std::io::Result<Self> {
        let inotify = Inotify::init()?;
        let mask = WatchMask::CLOSE_WRITE
            | WatchMask::MOVED_TO
            | WatchMask::MOVED_FROM
            | WatchMask::CREATE
            | WatchMask::DELETE;
        let mut watches = Vec::new();

        for dir in dirs {
            if !dir.is_dir() {
                continue;
            }
            match inotify.watches().add(dir, mask) {
                Ok(wd) => watches.push(wd),
                Err(err)
                    if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::PermissionDenied) => {}
                Err(err) => return Err(err),
            }
        }

        Ok(Self { inotify, _watches: watches })
    }

    pub fn as_raw_fd(&self) -> RawFd {
        self.inotify.as_raw_fd()
    }

    pub fn drain_changed(&mut self) -> bool {
        let mut buf = [0u8; 4096];
        let mut changed = false;

        loop {
            match self.inotify.read_events(&mut buf) {
                Ok(events) => {
                    for _event in events {
                        changed = true;
                    }
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }

        changed
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        os::unix::fs::symlink,
        sync::atomic::{AtomicU64, Ordering},
        time::{SystemTime, UNIX_EPOCH},
    };

    use super::*;

    fn temp_dir(prefix: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir()
            .join(format!("tema-shell-desktop-{prefix}-{}-{nanos}-{seq}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parses_full_entry_with_actions_and_startup_wm_class() {
        let content = "\
# Comment
[Desktop Entry]
Type=Application
Name=Firefox
Name[fr]=Firefox FR
GenericName=Web Browser
Comment=Browse the World Wide Web
Icon=firefox
Exec=/usr/lib/firefox/firefox %u
Path=/tmp
Terminal=false
Keywords=Internet;WWW;Browser;
Categories=Network;WebBrowser;
StartupWMClass=firefox-nightly
Actions=new-private-window;new-window;new-private-window;broken-action;missing-section;

[Desktop Action new-window]
Name=Open a New Window
Name[fr]=Nouvelle fenêtre
Icon=window-new
Exec=/usr/lib/firefox/firefox --new-window

[Desktop Action new-private-window]
Name=Open a New Private Window
Exec=/usr/lib/firefox/firefox --private-window

[Desktop Action broken-action]
Name=Broken Without Exec
";

        let entry = parse_desktop_entry("org.mozilla.firefox", content).unwrap();
        assert_eq!(entry.id, "org.mozilla.firefox");
        assert_eq!(entry.name, "Firefox");
        assert_eq!(entry.generic_name.as_deref(), Some("Web Browser"));
        assert_eq!(entry.comment.as_deref(), Some("Browse the World Wide Web"));
        assert_eq!(entry.icon.as_deref(), Some("firefox"));
        assert_eq!(entry.exec, "/usr/lib/firefox/firefox %u");
        assert_eq!(entry.working_dir, Some(PathBuf::from("/tmp")));
        assert!(!entry.terminal);
        assert_eq!(entry.keywords, vec!["Internet", "WWW", "Browser"]);
        assert_eq!(entry.categories, vec!["Network", "WebBrowser"]);
        assert_eq!(entry.startup_wm_class.as_deref(), Some("firefox-nightly"));

        assert_eq!(
            entry.actions,
            vec![
                DesktopAction {
                    id: "new-private-window".to_string(),
                    name: "Open a New Private Window".to_string(),
                    icon: None,
                    exec: "/usr/lib/firefox/firefox --private-window".to_string(),
                },
                DesktopAction {
                    id: "new-window".to_string(),
                    name: "Open a New Window".to_string(),
                    icon: Some("window-new".to_string()),
                    exec: "/usr/lib/firefox/firefox --new-window".to_string(),
                },
            ]
        );
    }

    #[test]
    fn skips_hidden_nodisplay_and_non_application_entries() {
        let hidden = "[Desktop Entry]\nType=Application\nName=Hidden\nExec=true\nHidden=True\n";
        assert!(parse_desktop_entry("hidden", hidden).is_none());

        let nodisplay =
            "[Desktop Entry]\nType=Application\nName=NoDisplay\nExec=true\nNoDisplay=true\n";
        assert!(parse_desktop_entry("nodisplay", nodisplay).is_none());

        let link = "[Desktop Entry]\nType=Link\nName=Docs\nURL=https://example.com\n";
        assert!(parse_desktop_entry("link", link).is_none());

        let empty_exec = "[Desktop Entry]\nType=Application\nName=EmptyExec\nExec=\n";
        assert!(parse_desktop_entry("empty-exec", empty_exec).is_none());

        let empty_name = "[Desktop Entry]\nType=Application\nName=\nExec=true\n";
        assert!(parse_desktop_entry("empty-name", empty_name).is_none());
    }

    #[test]
    fn user_dir_overrides_and_shadows_system_dir() {
        let root = temp_dir("shadow");
        let user_dir = root.join("user");
        let sys_dir = root.join("system");
        fs::create_dir_all(user_dir.join("sub")).unwrap();
        fs::create_dir_all(sys_dir.join("sub")).unwrap();

        fs::write(
            sys_dir.join("app.desktop"),
            "[Desktop Entry]\nType=Application\nName=System App\nExec=sys-app\n",
        )
        .unwrap();
        fs::write(
            user_dir.join("app.desktop"),
            "[Desktop Entry]\nType=Application\nName=User App\nExec=user-app\n",
        )
        .unwrap();

        fs::write(
            sys_dir.join("masked.desktop"),
            "[Desktop Entry]\nType=Application\nName=Masked App\nExec=masked-app\n",
        )
        .unwrap();
        fs::write(user_dir.join("masked.desktop"), "[Desktop Entry]\nHidden=true\n").unwrap();

        fs::write(
            sys_dir.join("sub/tool.desktop"),
            "[Desktop Entry]\nType=Application\nName=Alpha Tool\nExec=alpha-tool\nTerminal=TRUE\n",
        )
        .unwrap();

        let entries = scan_desktop_dirs(&[user_dir, sys_dir]);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].id, "sub-tool");
        assert_eq!(entries[0].name, "Alpha Tool");
        assert!(entries[0].terminal);
        assert_eq!(entries[1].id, "app");
        assert_eq!(entries[1].name, "User App");
        assert_eq!(entries[1].exec, "user-app");

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn scan_follows_file_symlinks_and_guards_dir_cycles_and_depth() {
        let root = temp_dir("symlinks");
        let apps = root.join("apps");
        let target_dir = root.join("targets");
        fs::create_dir_all(&apps).unwrap();
        fs::create_dir_all(&target_dir).unwrap();

        let linked_file = target_dir.join("linked.desktop");
        fs::write(
            &linked_file,
            "[Desktop Entry]\nType=Application\nName=Linked App\nExec=linked-app\n",
        )
        .unwrap();
        symlink(&linked_file, apps.join("linked.desktop")).unwrap();

        // Directory symlink cycle back to root of `apps`.
        symlink(&apps, apps.join("loop")).unwrap();

        // Directory deeper than MAX_SCAN_DEPTH (8).
        let mut deep = apps.clone();
        for i in 1..=10 {
            deep = deep.join(format!("d{i}"));
        }
        fs::create_dir_all(&deep).unwrap();
        fs::write(
            deep.join("too-deep.desktop"),
            "[Desktop Entry]\nType=Application\nName=Too Deep\nExec=too-deep\n",
        )
        .unwrap();

        let entries = scan_desktop_dirs(&[apps]);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, "linked");

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn parse_exec_argv_strips_field_codes_and_respects_quotes() {
        assert_eq!(
            parse_exec_argv(
                r#""/opt/My App/bin" --title=%c %i --flag="hello \"world\"" 'a b' 100%% %U "%f" %m"#,
                "My App",
                Some("my-icon"),
            ),
            vec![
                "/opt/My App/bin",
                "--title=My App",
                "--icon",
                "my-icon",
                "--flag=hello \"world\"",
                "a b",
                "100%",
            ]
        );

        assert_eq!(
            parse_exec_argv("env FOO=bar\\ baz app %i %F", "App", None),
            vec!["env", "FOO=bar baz", "app"]
        );

        assert_eq!(parse_exec_argv("date +%%Y-%%m-%%d", "Date", None), vec!["date", "+%Y-%m-%d"]);
        assert_eq!(
            parse_exec_argv("curl http://example.com/a%20b %d %D %n %N %k %v", "Curl", None),
            vec!["curl", "http://example.com/a%20b"]
        );
    }

    #[test]
    fn build_desktop_argv_prepends_terminal_cmd_and_rejects_empty() {
        let mut entry = DesktopEntry {
            id: "htop".to_string(),
            name: "htop".to_string(),
            generic_name: None,
            comment: None,
            icon: None,
            exec: "htop -d 10".to_string(),
            working_dir: None,
            terminal: true,
            keywords: Vec::new(),
            categories: Vec::new(),
            startup_wm_class: None,
            actions: Vec::new(),
        };

        assert_eq!(
            build_desktop_argv(&entry, None, Some(r#"ghostty --title="Term App" -e"#)).unwrap(),
            vec!["ghostty", "--title=Term App", "-e", "htop", "-d", "10"]
        );

        // Action exec does not prepend terminal_cmd per plan contract.
        assert_eq!(
            build_desktop_argv(&entry, Some("htop --readonly"), Some("ghostty -e")).unwrap(),
            vec!["htop", "--readonly"]
        );

        assert!(build_desktop_argv(&entry, None, Some("   ")).is_err());

        entry.exec = "%U".to_string();
        assert!(build_desktop_argv(&entry, None, Some("ghostty -e")).is_err());
        assert!(spawn_shell_command("   ", None).is_err());
    }

    #[test]
    fn activation_env_sets_token_and_startup_id_for_non_empty_token() {
        assert_eq!(
            activation_env(Some("tok")),
            vec![("XDG_ACTIVATION_TOKEN", "tok"), ("DESKTOP_STARTUP_ID", "tok"),]
        );
        assert!(activation_env(None).is_empty());
        assert!(activation_env(Some("")).is_empty());
    }

    #[test]
    fn resolve_terminal_argv_prefers_config_then_env_then_xdg_then_path() {
        use std::os::unix::fs::PermissionsExt;

        let bin_dir = temp_dir("term-bin");
        let make_exec = |name: &str| {
            let p = bin_dir.join(name);
            fs::write(&p, "#!/bin/sh\n").unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        };

        // 1. Explicit config wins over everything.
        assert_eq!(
            resolve_terminal_argv_with(
                Some("kitty -e"),
                Some("alacritty"),
                Some(bin_dir.as_os_str())
            )
            .unwrap(),
            vec!["kitty", "-e"]
        );

        // 2. $TERMINAL bare binary appends known exec flag; explicit args kept as-is.
        assert_eq!(
            resolve_terminal_argv_with(None, Some("alacritty"), Some(bin_dir.as_os_str())).unwrap(),
            vec!["alacritty", "-e"]
        );
        assert_eq!(
            resolve_terminal_argv_with(None, Some("wezterm"), Some(bin_dir.as_os_str())).unwrap(),
            vec!["wezterm", "start", "--"]
        );
        assert_eq!(
            resolve_terminal_argv_with(None, Some("alacritty --class float -e"), None).unwrap(),
            vec!["alacritty", "--class", "float", "-e"]
        );

        // 3. $PATH probe picks alacritty when installed, and xdg-terminal-exec takes priority when present.
        assert!(resolve_terminal_argv_with(None, None, Some(bin_dir.as_os_str())).is_err());
        make_exec("alacritty");
        assert_eq!(
            resolve_terminal_argv_with(None, None, Some(bin_dir.as_os_str())).unwrap(),
            vec!["alacritty", "-e"]
        );
        make_exec("xdg-terminal-exec");
        assert_eq!(
            resolve_terminal_argv_with(None, None, Some(bin_dir.as_os_str())).unwrap(),
            vec!["xdg-terminal-exec"]
        );

        let _ = fs::remove_dir_all(&bin_dir);
    }

    #[test]
    fn desktop_watcher_skips_missing_dirs_and_drains_burst() {
        let root = temp_dir("watcher");
        let existing = root.join("existing");
        let missing = root.join("missing");
        fs::create_dir_all(&existing).unwrap();

        let mut watcher = DesktopWatcher::new(&[missing, existing.clone()]).unwrap();
        assert!(watcher.as_raw_fd() >= 0);
        assert!(!watcher.drain_changed());

        let file_a = existing.join("a.desktop");
        let file_b = existing.join("b.desktop");
        fs::write(&file_a, "[Desktop Entry]\nType=Application\nName=A\nExec=a\n").unwrap();
        fs::write(&file_b, "[Desktop Entry]\nType=Application\nName=B\nExec=b\n").unwrap();
        fs::rename(&file_b, existing.join("c.desktop")).unwrap();

        assert!(watcher.drain_changed());
        assert!(!watcher.drain_changed());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn xdg_application_dirs_resolves_and_deduplicates() {
        let dirs = xdg_application_dirs_from(
            Some(OsStr::new("/home/u/.data")),
            Some(OsStr::new("/home/u")),
            Some(OsStr::new("/home/u/.data:/nix/share::/usr/share:/nix/share")),
        );
        assert_eq!(
            dirs,
            vec![
                PathBuf::from("/home/u/.data/applications"),
                PathBuf::from("/nix/share/applications"),
                PathBuf::from("/usr/share/applications"),
            ]
        );

        let fallback = xdg_application_dirs_from(None, Some(OsStr::new("/home/u")), None);
        assert_eq!(
            fallback,
            vec![
                PathBuf::from("/home/u/.local/share/applications"),
                PathBuf::from("/usr/local/share/applications"),
                PathBuf::from("/usr/share/applications"),
            ]
        );
    }

    #[test]
    fn find_desktop_entry_by_app_id_matches_exact_suffix_and_wm_class() {
        let make_entry = |id: &str, name: &str, wm_class: Option<&str>| DesktopEntry {
            id: id.to_string(),
            name: name.to_string(),
            generic_name: None,
            comment: None,
            icon: None,
            exec: id.to_string(),
            working_dir: None,
            terminal: false,
            keywords: Vec::new(),
            categories: Vec::new(),
            startup_wm_class: wm_class.map(ToString::to_string),
            actions: Vec::new(),
        };

        let entries = vec![
            make_entry("wm-first", "WM Class Collision", Some("org.mozilla.firefox")),
            make_entry("org.mozilla.firefox", "Firefox", Some("firefox-nightly")),
            make_entry("com.obsproject.Studio", "OBS Studio", Some("obs")),
        ];

        // Exact ID match wins over earlier StartupWMClass match.
        assert_eq!(
            find_desktop_entry_by_app_id(&entries, "org.mozilla.firefox").map(|e| e.name.as_str()),
            Some("Firefox")
        );
        // Optional `.desktop` suffix is stripped.
        assert_eq!(
            find_desktop_entry_by_app_id(&entries, "org.mozilla.firefox.desktop")
                .map(|e| e.name.as_str()),
            Some("Firefox")
        );
        // Case-insensitive ID match (with `.desktop` suffix).
        assert_eq!(
            find_desktop_entry_by_app_id(&entries, "com.obsproject.studio.desktop")
                .map(|e| e.name.as_str()),
            Some("OBS Studio")
        );
        // Fallback to case-insensitive StartupWMClass match.
        assert_eq!(
            find_desktop_entry_by_app_id(&entries, "OBS").map(|e| e.name.as_str()),
            Some("OBS Studio")
        );
        assert_eq!(
            find_desktop_entry_by_app_id(&entries, "Firefox-Nightly.desktop")
                .map(|e| e.name.as_str()),
            Some("Firefox")
        );
        // Empty / unknown app IDs return None.
        assert_eq!(find_desktop_entry_by_app_id(&entries, ""), None);
        assert_eq!(find_desktop_entry_by_app_id(&entries, ".desktop"), None);
        assert_eq!(find_desktop_entry_by_app_id(&entries, "org.unknown.App"), None);
    }
}
