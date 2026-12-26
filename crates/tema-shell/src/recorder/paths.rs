use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use crate::recorder::RecordingContainer;

/// Parses `XDG_VIDEOS_DIR="..."` from `user-dirs.dirs` content, expanding leading `$HOME`.
pub fn parse_xdg_videos_dir(user_dirs_content: &str, home: &Path) -> Option<PathBuf> {
    let mut resolved = None;
    for raw_line in user_dirs_content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line
            .strip_prefix("export ")
            .map(str::trim_start)
            .unwrap_or(line);
        let Some(after_key) = line.strip_prefix("XDG_VIDEOS_DIR") else {
            continue;
        };
        let Some(raw_val) = after_key.trim_start().strip_prefix('=') else {
            continue;
        };
        let raw_val = raw_val.trim();
        let unquoted = if (raw_val.starts_with('"') && raw_val.ends_with('"') && raw_val.len() >= 2)
            || (raw_val.starts_with('\'') && raw_val.ends_with('\'') && raw_val.len() >= 2)
        {
            &raw_val[1..raw_val.len() - 1]
        } else {
            raw_val
        };
        let unquoted = unquoted.trim();
        if unquoted.is_empty() {
            resolved = None;
            continue;
        }
        resolved = expand_home_var(unquoted, home);
    }
    resolved
}

fn expand_home_var(raw: &str, home: &Path) -> Option<PathBuf> {
    if raw == "$HOME" || raw == "${HOME}" || raw == "~" {
        return (!home.as_os_str().is_empty()).then(|| home.to_path_buf());
    }
    if let Some(rest) = raw
        .strip_prefix("$HOME/")
        .or_else(|| raw.strip_prefix("${HOME}/"))
        .or_else(|| raw.strip_prefix("~/"))
    {
        if home.as_os_str().is_empty() {
            return None;
        }
        let trimmed = rest.trim_start_matches('/');
        return Some(if trimmed.is_empty() { home.to_path_buf() } else { home.join(trimmed) });
    }
    Some(PathBuf::from(raw))
}

fn expand_leading_tilde(path: &Path, home: Option<&Path>) -> PathBuf {
    if let Ok(rest) = path.strip_prefix("~") {
        if let Some(home_dir) = home.filter(|h| !h.as_os_str().is_empty()) {
            return if rest.as_os_str().is_empty() {
                home_dir.to_path_buf()
            } else {
                home_dir.join(rest)
            };
        }
    }
    path.to_path_buf()
}

fn resolve_recording_dir_with(
    configured_dir: Option<&Path>,
    xdg_config_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> PathBuf {
    let home_path = home.filter(|v| !v.is_empty()).map(Path::new);

    if let Some(dir) = configured_dir.filter(|p| !p.as_os_str().is_empty()) {
        return expand_leading_tilde(dir, home_path);
    }

    let config_dir = xdg_config_home
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| home_path.map(|h| h.join(".config")));

    if let Some(cfg_dir) = config_dir {
        let user_dirs_path = cfg_dir.join("user-dirs.dirs");
        if let Ok(content) = std::fs::read_to_string(user_dirs_path) {
            if let Some(videos_dir) =
                parse_xdg_videos_dir(&content, home_path.unwrap_or_else(|| Path::new("")))
            {
                return videos_dir.join("Recordings");
            }
        }
    }

    if let Some(home_dir) = home_path {
        return home_dir.join("Videos").join("Recordings");
    }

    PathBuf::from("/tmp/tema-recordings")
}

/// Resolves the recording output directory (pure path resolution, does NOT touch the filesystem;
/// callers call `std::fs::create_dir_all(&dir)` when starting a recording):
/// 1. `configured_dir` (expanding leading `~/`) if `Some`,
/// 2. `<XDG_VIDEOS_DIR>/Recordings` from `$XDG_CONFIG_HOME/user-dirs.dirs` (fallback `$HOME/.config/user-dirs.dirs`),
/// 3. `$HOME/Videos/Recordings`,
/// 4. `/tmp/tema-recordings`.
pub fn resolve_recording_dir(configured_dir: Option<&Path>) -> PathBuf {
    let xdg_config_home = std::env::var_os("XDG_CONFIG_HOME");
    let home = std::env::var_os("HOME");
    resolve_recording_dir_with(configured_dir, xdg_config_home.as_deref(), home.as_deref())
}

fn format_recording_stem_for_unix_secs(secs: libc::time_t) -> String {
    // SAFETY: `tm` is a C POD struct initialized to zero before `localtime_r` fills it.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: `secs` and `tm` are valid pointers for the duration of the call.
    let tm_ptr = unsafe { libc::localtime_r(&secs, &mut tm) };

    if tm_ptr.is_null() {
        format!("tema-recording-{secs}")
    } else {
        format!(
            "tema-recording-{:04}{:02}{:02}-{:02}{:02}{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec,
        )
    }
}

fn unique_recording_path_with_stem(
    dir: &Path,
    stem: &str,
    container: RecordingContainer,
) -> PathBuf {
    let ext = container.extension();
    let base = dir.join(format!("{stem}.{ext}"));
    if !base.exists() {
        return base;
    }
    for n in 1_u32..10_000 {
        let candidate = dir.join(format!("{stem}-{n}.{ext}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    dir.join(format!("{stem}-{}.{ext}", std::process::id()))
}

/// Builds a unique timestamped path `tema-recording-YYYYMMDD-HHMMSS.<ext>` (appending `-1`, `-2`, ...
/// if the path already exists) inside `dir`.
pub fn build_unique_recording_path(dir: &Path, container: RecordingContainer) -> PathBuf {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as libc::time_t;
    let stem = format_recording_stem_for_unix_secs(secs);
    unique_recording_path_with_stem(dir, &stem, container)
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        std::{fs, time::UNIX_EPOCH},
    };

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("tema-shell-{label}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn parse_xdg_videos_dir_and_unique_recording_path() {
        let home = Path::new("/home/alice");

        let content = r#"
# This file is written by xdg-user-dirs-update
XDG_DESKTOP_DIR="$HOME/Desktop"
# XDG_VIDEOS_DIR="$HOME/IgnoredComment"
XDG_VIDEOS_DIR="$HOME/Media/Videos"
"#;
        assert_eq!(
            parse_xdg_videos_dir(content, home),
            Some(PathBuf::from("/home/alice/Media/Videos"))
        );

        assert_eq!(
            parse_xdg_videos_dir("XDG_VIDEOS_DIR=\"/mnt/capture/videos\"\n", home),
            Some(PathBuf::from("/mnt/capture/videos"))
        );
        assert_eq!(
            parse_xdg_videos_dir("XDG_VIDEOS_DIR='$HOME/Clips'\n", home),
            Some(PathBuf::from("/home/alice/Clips"))
        );
        assert_eq!(parse_xdg_videos_dir("XDG_VIDEOS_DIR=\"\"\n", home), None);
        assert_eq!(parse_xdg_videos_dir("# no videos dir\n", home), None);
        assert_eq!(parse_xdg_videos_dir("XDG_VIDEOS_DIR=\"$HOME/Videos\"\n", Path::new("")), None);

        let dir = unique_temp_dir("rec-paths");
        let cfg_home = dir.join("xdg-config");
        let home_dir = dir.join("home");
        fs::create_dir_all(&cfg_home).expect("create xdg-config");
        fs::create_dir_all(home_dir.join(".config")).expect("create home/.config");

        // 1. Configured dir expands leading ~/
        assert_eq!(
            resolve_recording_dir_with(
                Some(Path::new("~/Screencasts")),
                Some(cfg_home.as_os_str()),
                Some(home_dir.as_os_str()),
            ),
            home_dir.join("Screencasts")
        );
        assert_eq!(
            resolve_recording_dir_with(
                Some(Path::new("/var/tmp/recs")),
                Some(cfg_home.as_os_str()),
                Some(home_dir.as_os_str()),
            ),
            PathBuf::from("/var/tmp/recs")
        );

        // 2. $XDG_CONFIG_HOME/user-dirs.dirs
        fs::write(cfg_home.join("user-dirs.dirs"), "XDG_VIDEOS_DIR=\"$HOME/Movies\"\n")
            .expect("write user-dirs.dirs");
        assert_eq!(
            resolve_recording_dir_with(
                None,
                Some(cfg_home.as_os_str()),
                Some(home_dir.as_os_str())
            ),
            home_dir.join("Movies").join("Recordings")
        );

        // 2b. Fallback to $HOME/.config/user-dirs.dirs when XDG_CONFIG_HOME is unset
        fs::write(home_dir.join(".config/user-dirs.dirs"), "XDG_VIDEOS_DIR=\"$HOME/Vids\"\n")
            .expect("write home user-dirs.dirs");
        assert_eq!(
            resolve_recording_dir_with(None, None, Some(home_dir.as_os_str())),
            home_dir.join("Vids").join("Recordings")
        );

        // 3. Fallback to $HOME/Videos/Recordings when user-dirs.dirs has no XDG_VIDEOS_DIR
        let empty_cfg = dir.join("empty-config");
        fs::create_dir_all(&empty_cfg).expect("create empty-config");
        assert_eq!(
            resolve_recording_dir_with(
                None,
                Some(empty_cfg.as_os_str()),
                Some(home_dir.as_os_str()),
            ),
            home_dir.join("Videos").join("Recordings")
        );

        // 4. Fallback to /tmp/tema-recordings when HOME and XDG_CONFIG_HOME are unset
        assert_eq!(
            resolve_recording_dir_with(None, None, None),
            PathBuf::from("/tmp/tema-recordings")
        );

        // Unique recording path naming and collision suffixes
        let out_dir = dir.join("out");
        fs::create_dir_all(&out_dir).expect("create out dir");

        let p0 = unique_recording_path_with_stem(
            &out_dir,
            "tema-recording-20260401-101530",
            RecordingContainer::Mp4,
        );
        assert_eq!(p0, out_dir.join("tema-recording-20260401-101530.mp4"));
        fs::write(&p0, b"").expect("create p0");

        let p1 = unique_recording_path_with_stem(
            &out_dir,
            "tema-recording-20260401-101530",
            RecordingContainer::Mp4,
        );
        assert_eq!(p1, out_dir.join("tema-recording-20260401-101530-1.mp4"));
        fs::write(&p1, b"").expect("create p1");

        let p2 = unique_recording_path_with_stem(
            &out_dir,
            "tema-recording-20260401-101530",
            RecordingContainer::Mp4,
        );
        assert_eq!(p2, out_dir.join("tema-recording-20260401-101530-2.mp4"));

        let ts_mkv = build_unique_recording_path(&out_dir, RecordingContainer::Mkv);
        let mkv_name = ts_mkv
            .file_name()
            .and_then(|n| n.to_str())
            .expect("utf-8 filename");
        assert!(mkv_name.starts_with("tema-recording-"));
        assert!(mkv_name.ends_with(".mkv"));
        assert_eq!(mkv_name.len(), "tema-recording-YYYYMMDD-HHMMSS.mkv".len());

        let ts_webm = build_unique_recording_path(&out_dir, RecordingContainer::Webm);
        let webm_name = ts_webm
            .file_name()
            .and_then(|n| n.to_str())
            .expect("utf-8 filename");
        assert!(webm_name.ends_with(".webm"));

        let _ = fs::remove_dir_all(&dir);
    }
}
