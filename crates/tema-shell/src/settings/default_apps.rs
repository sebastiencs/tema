use std::{
    collections::{HashMap, HashSet},
    io::ErrorKind,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum DefaultAppCategory {
    WebBrowser,
    FileManager,
    TextEditor,
    ImageViewer,
}

impl DefaultAppCategory {
    pub const ALL: [Self; 4] =
        [Self::WebBrowser, Self::FileManager, Self::TextEditor, Self::ImageViewer];

    pub fn label(self) -> &'static str {
        match self {
            Self::WebBrowser => "Web Browser",
            Self::FileManager => "File Manager",
            Self::TextEditor => "Text Editor",
            Self::ImageViewer => "Image Viewer",
        }
    }

    pub fn mime_types(self) -> &'static [&'static str] {
        match self {
            Self::WebBrowser => &["x-scheme-handler/https", "x-scheme-handler/http", "text/html"],
            Self::FileManager => &["inode/directory"],
            Self::TextEditor => &["text/plain"],
            Self::ImageViewer => &["image/png", "image/jpeg", "image/webp"],
        }
    }

    pub fn primary_mime(self) -> &'static str {
        self.mime_types()[0]
    }

    /// Returns `true` if a `.desktop` entry's `Categories=` list marks it as a primary
    /// handler for this category (excluding incidental MIME handlers such as profilers,
    /// disk analyzers, browsers opening images, or video editors).
    pub fn matches_categories(self, categories: &[String]) -> bool {
        let has = |cat: &str| categories.iter().any(|c| c.eq_ignore_ascii_case(cat));
        match self {
            Self::WebBrowser => has("WebBrowser"),
            Self::FileManager => has("FileManager"),
            Self::TextEditor => has("TextEditor"),
            Self::ImageViewer => {
                has("Viewer") && (has("Graphics") || has("2DGraphics") || has("Photography"))
            }
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DefaultAppCandidate {
    pub desktop_id: String, // e.g. "firefox.desktop"
    pub name: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DefaultAppsState {
    pub categories: Vec<(DefaultAppCategory, Option<String>, Vec<DefaultAppCandidate>)>,
}

pub fn default_mimeapps_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|home| PathBuf::from(home).join(".config"))
                .unwrap_or_else(|| PathBuf::from(".config"))
        });
    base.join("mimeapps.list")
}

struct ParsedDesktopMimeEntry {
    name: String,
    mime_types: Vec<String>,
    categories: Vec<String>,
}

fn parse_semicolon_list(val: &str) -> Vec<String> {
    val.split(';')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(ToString::to_string)
        .collect()
}

fn parse_desktop_mime_entry(content: &str) -> Option<ParsedDesktopMimeEntry> {
    let mut in_desktop_entry = false;
    let mut entry_type: Option<String> = None;
    let mut no_display = false;
    let mut hidden = false;
    let mut name: Option<String> = None;
    let mut mime_types: Vec<String> = Vec::new();
    let mut categories: Vec<String> = Vec::new();

    for raw_line in content.lines() {
        let line = raw_line.trim().trim_start_matches('\u{feff}');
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
        // Ignore localized keys such as Name[fr] rather than overwriting base keys.
        if key.is_empty() || key.contains('[') {
            continue;
        }
        let val = raw_val.trim();

        match key {
            "Type" => entry_type = Some(val.to_string()),
            "NoDisplay" => no_display = val.eq_ignore_ascii_case("true"),
            "Hidden" => hidden = val.eq_ignore_ascii_case("true"),
            "Name" => {
                if !val.is_empty() {
                    name = Some(val.to_string());
                }
            }
            "MimeType" => mime_types = parse_semicolon_list(val),
            "Categories" => categories = parse_semicolon_list(val),
            _ => {}
        }
    }

    if entry_type.as_deref() != Some("Application") || no_display || hidden {
        return None;
    }

    let name = name?;
    Some(ParsedDesktopMimeEntry { name, mime_types, categories })
}

#[derive(Clone)]
struct ScannedDesktopCandidate {
    desktop_id: String,
    name: String,
    categories: Vec<String>,
}

impl ScannedDesktopCandidate {
    fn into_candidate(self) -> DefaultAppCandidate {
        DefaultAppCandidate { desktop_id: self.desktop_id, name: self.name }
    }

    fn to_candidate(&self) -> DefaultAppCandidate {
        DefaultAppCandidate { desktop_id: self.desktop_id.clone(), name: self.name.clone() }
    }
}

fn sort_candidates(candidates: &mut [DefaultAppCandidate]) {
    candidates.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
            .then_with(|| a.desktop_id.cmp(&b.desktop_id))
    });
}

fn scan_entries_in_dirs(dirs: &[PathBuf]) -> HashMap<String, Vec<ScannedDesktopCandidate>> {
    let mut seen_ids = HashSet::new();
    let mut by_mime: HashMap<String, Vec<ScannedDesktopCandidate>> = HashMap::new();

    for dir in dirs {
        let Ok(read_dir) = std::fs::read_dir(dir) else {
            continue;
        };

        let mut dir_entries: Vec<_> = read_dir.filter_map(Result::ok).collect();
        dir_entries.sort_by_key(|entry| entry.file_name());

        for entry in dir_entries {
            let file_name = entry.file_name();
            let Some(desktop_id) = file_name.to_str() else {
                continue;
            };
            if !desktop_id.ends_with(".desktop") {
                continue;
            }
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Ok(content) = std::fs::read_to_string(&path) else {
                continue;
            };
            // Track shadowing before skipping Hidden=true or NoDisplay=true.
            if !seen_ids.insert(desktop_id.to_string()) {
                continue;
            }

            let Some(parsed) = parse_desktop_mime_entry(&content) else {
                continue;
            };

            let mut seen_mimes = HashSet::new();
            for mime in parsed.mime_types {
                if seen_mimes.insert(mime.clone()) {
                    by_mime
                        .entry(mime)
                        .or_default()
                        .push(ScannedDesktopCandidate {
                            desktop_id: desktop_id.to_string(),
                            name: parsed.name.clone(),
                            categories: parsed.categories.clone(),
                        });
                }
            }
        }
    }

    for candidates in by_mime.values_mut() {
        candidates.sort_by(|a, b| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
                .then_with(|| a.desktop_id.cmp(&b.desktop_id))
        });
    }

    by_mime
}

pub fn scan_candidates_in_dirs(dirs: &[PathBuf]) -> HashMap<String, Vec<DefaultAppCandidate>> {
    scan_entries_in_dirs(dirs)
        .into_iter()
        .map(|(mime, entries)| {
            (
                mime,
                entries
                    .into_iter()
                    .map(ScannedDesktopCandidate::into_candidate)
                    .collect(),
            )
        })
        .collect()
}

fn parse_default_applications(contents: &str) -> HashMap<String, String> {
    let mut in_default_apps = false;
    let mut defaults = HashMap::new();

    for raw_line in contents.lines() {
        let line = raw_line.trim().trim_start_matches('\u{feff}');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }

        if let Some(header) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            in_default_apps = header == "Default Applications";
            continue;
        }

        if !in_default_apps {
            continue;
        }

        let Some((raw_key, raw_val)) = line.split_once('=') else {
            continue;
        };
        let key = raw_key.trim();
        if key.is_empty() {
            continue;
        }

        if let Some(first) = raw_val.split(';').map(str::trim).find(|s| !s.is_empty()) {
            defaults
                .entry(key.to_string())
                .or_insert_with(|| first.to_string());
        }
    }

    defaults
}

pub fn read_default_apps_from(mimeapps_path: &Path, app_dirs: &[PathBuf]) -> DefaultAppsState {
    let defaults_map = match std::fs::read_to_string(mimeapps_path) {
        Ok(contents) => parse_default_applications(&contents),
        Err(err) if err.kind() == ErrorKind::NotFound => HashMap::new(),
        Err(err) => {
            log::warn!("failed to read {}: {err}", mimeapps_path.display());
            HashMap::new()
        }
    };

    let entries_by_mime = scan_entries_in_dirs(app_dirs);
    let mut categories = Vec::with_capacity(DefaultAppCategory::ALL.len());

    for category in DefaultAppCategory::ALL {
        let current = category
            .mime_types()
            .iter()
            .find_map(|mime| defaults_map.get(*mime).cloned());

        let mut seen = HashSet::new();
        let mut all_matching = Vec::new();
        for mime in category.mime_types() {
            if let Some(list) = entries_by_mime.get(*mime) {
                for entry in list {
                    if seen.insert(entry.desktop_id.clone()) {
                        all_matching.push(entry.clone());
                    }
                }
            }
        }

        let mut candidates: Vec<DefaultAppCandidate> = all_matching
            .iter()
            .filter(|entry| category.matches_categories(&entry.categories))
            .map(ScannedDesktopCandidate::to_candidate)
            .collect();

        if candidates.is_empty() {
            candidates = all_matching
                .into_iter()
                .map(ScannedDesktopCandidate::into_candidate)
                .collect();
        } else if let Some(ref cur) = current {
            if !candidates.iter().any(|c| c.desktop_id == *cur) {
                if let Some(entry) = all_matching.iter().find(|e| e.desktop_id == *cur) {
                    candidates.push(entry.to_candidate());
                }
            }
        }

        sort_candidates(&mut candidates);
        categories.push((category, current, candidates));
    }

    DefaultAppsState { categories }
}

pub fn read_default_apps() -> DefaultAppsState {
    read_default_apps_from(
        &default_mimeapps_path(),
        &crate::launcher::desktop::xdg_application_dirs(),
    )
}

pub fn update_mimeapps_str(existing: &str, mimes: &[&str], desktop_id: &str) -> String {
    let mut out_lines: Vec<String> = Vec::new();
    let mut in_default_section = false;
    let mut found_default_section = false;
    let mut inserted_missing = false;
    let mut updated_mimes: HashSet<&str> = HashSet::new();

    let flush_missing = |out_lines: &mut Vec<String>, updated_mimes: &HashSet<&str>| {
        let mut trailing_blanks = 0;
        while out_lines.last().is_some_and(|l| l.trim().is_empty()) {
            out_lines.pop();
            trailing_blanks += 1;
        }
        for &mime in mimes {
            if !updated_mimes.contains(mime) {
                out_lines.push(format!("{mime}={desktop_id}"));
            }
        }
        for _ in 0..trailing_blanks {
            out_lines.push(String::new());
        }
    };

    for raw_line in existing.lines() {
        let trimmed = raw_line.trim().trim_start_matches('\u{feff}');
        if let Some(header) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            if in_default_section && !inserted_missing {
                flush_missing(&mut out_lines, &updated_mimes);
                inserted_missing = true;
            }
            if header == "Default Applications" {
                in_default_section = true;
                found_default_section = true;
            } else {
                in_default_section = false;
            }
            out_lines.push(raw_line.to_string());
            continue;
        }

        if in_default_section && !trimmed.is_empty() && !trimmed.starts_with('#') {
            if let Some((raw_key, _)) = trimmed.split_once('=') {
                let key = raw_key.trim();
                if let Some(&matched_mime) = mimes.iter().find(|&&m| m == key) {
                    if updated_mimes.insert(matched_mime) {
                        out_lines.push(format!("{matched_mime}={desktop_id}"));
                    }
                    continue;
                }
            }
        }

        out_lines.push(raw_line.to_string());
    }

    if in_default_section && !inserted_missing {
        flush_missing(&mut out_lines, &updated_mimes);
    } else if !found_default_section && !mimes.is_empty() {
        if !out_lines.is_empty() && out_lines.last().is_some_and(|l| !l.trim().is_empty()) {
            out_lines.push(String::new());
        }
        out_lines.push("[Default Applications]".to_string());
        for &mime in mimes {
            out_lines.push(format!("{mime}={desktop_id}"));
        }
    }

    let mut result = out_lines.join("\n");
    if !result.is_empty() {
        result.push('\n');
    }
    result
}

pub fn set_default_app_in_file(
    path: &Path,
    category: DefaultAppCategory,
    desktop_id: &str,
) -> Result<(), String> {
    let existing = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(err) if err.kind() == ErrorKind::NotFound => String::new(),
        Err(err) => return Err(format!("failed to read {}: {err}", path.display())),
    };
    let updated = update_mimeapps_str(&existing, category.mime_types(), desktop_id);
    crate::settings::kdl_edit::write_atomic_preserving_symlink(path, &updated)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

pub fn set_default_app(category: DefaultAppCategory, desktop_id: &str) -> Result<(), String> {
    set_default_app_in_file(&default_mimeapps_path(), category, desktop_id)
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir()
            .join(format!("tema-shell-default-apps-{label}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn mimeapps_update_preserves_other_sections_and_roundtrips_defaults() {
        let dir = unique_temp_dir("mimeapps");
        let mimeapps_path = dir.join("mimeapps.list");

        let initial = "\
# Keep top comment
[Default Applications]
# Browser comment
x-scheme-handler/https=chromium.desktop;firefox.desktop;
x-scheme-handler/https=old-dup.desktop
image/png=imv.desktop;

[Added Associations]
text/plain=neovim.desktop;org.gnome.TextEditor.desktop;
";
        std::fs::write(&mimeapps_path, initial).expect("write initial mimeapps.list");

        // Multi-entry ;-separated default should resolve to the first token.
        let initial_state = read_default_apps_from(&mimeapps_path, &[]);
        let web = initial_state
            .categories
            .iter()
            .find(|(cat, _, _)| *cat == DefaultAppCategory::WebBrowser)
            .expect("web browser category");
        assert_eq!(web.1.as_deref(), Some("chromium.desktop"));
        let img = initial_state
            .categories
            .iter()
            .find(|(cat, _, _)| *cat == DefaultAppCategory::ImageViewer)
            .expect("image viewer category");
        assert_eq!(img.1.as_deref(), Some("imv.desktop"));

        // Update WebBrowser: updates existing https key, removes duplicate, inserts http and text/html
        // before [Added Associations], and preserves comments + other sections verbatim.
        set_default_app_in_file(&mimeapps_path, DefaultAppCategory::WebBrowser, "firefox.desktop")
            .expect("set web browser default");

        let updated = std::fs::read_to_string(&mimeapps_path).expect("read updated mimeapps.list");
        let expected = "\
# Keep top comment
[Default Applications]
# Browser comment
x-scheme-handler/https=firefox.desktop
image/png=imv.desktop;
x-scheme-handler/http=firefox.desktop
text/html=firefox.desktop

[Added Associations]
text/plain=neovim.desktop;org.gnome.TextEditor.desktop;
";
        assert_eq!(updated, expected);

        let after_state = read_default_apps_from(&mimeapps_path, &[]);
        let web_after = after_state
            .categories
            .iter()
            .find(|(cat, _, _)| *cat == DefaultAppCategory::WebBrowser)
            .expect("web browser category after update");
        assert_eq!(web_after.1.as_deref(), Some("firefox.desktop"));

        // Also test creating a new [Default Applications] section when missing.
        let no_default_path = dir.join("mimeapps-no-default.list");
        std::fs::write(&no_default_path, "[Added Associations]\ntext/plain=gedit.desktop;\n")
            .expect("write mimeapps without Default Applications");
        set_default_app_in_file(&no_default_path, DefaultAppCategory::TextEditor, "helix.desktop")
            .expect("append Default Applications section");
        let appended = std::fs::read_to_string(&no_default_path).expect("read appended file");
        assert_eq!(
            appended,
            "[Added Associations]\ntext/plain=gedit.desktop;\n\n[Default Applications]\ntext/plain=helix.desktop\n"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scan_candidates_matches_mime_types_and_skips_nodisplay() {
        let dir = unique_temp_dir("scan");
        let user_dir = dir.join("user-apps");
        let sys_dir = dir.join("sys-apps");
        std::fs::create_dir_all(&user_dir).expect("create user dir");
        std::fs::create_dir_all(&sys_dir).expect("create sys dir");

        // User dir shadows firefox.desktop with a customized name, and hides shadowed.desktop via NoDisplay=true.
        std::fs::write(
            user_dir.join("firefox.desktop"),
            "[Desktop Entry]\nType=Application\nName=Firefox Custom\nName[fr]=Firefox FR\nMimeType=x-scheme-handler/https;text/html;\n\n[Desktop Action new-window]\nName=New Window\nMimeType=text/plain;\n",
        )
        .expect("write user firefox");
        std::fs::write(
            user_dir.join("shadowed.desktop"),
            "[Desktop Entry]\nType=Application\nName=Hidden Browser\nNoDisplay=true\nMimeType=x-scheme-handler/https;\n",
        )
        .expect("write user shadowed");

        // System dir has lower-priority firefox, shadowed, chromium, and a Hidden=true entry.
        std::fs::write(
            sys_dir.join("firefox.desktop"),
            "[Desktop Entry]\nType=Application\nName=Firefox System\nMimeType=x-scheme-handler/https;\n",
        )
        .expect("write sys firefox");
        std::fs::write(
            sys_dir.join("shadowed.desktop"),
            "[Desktop Entry]\nType=Application\nName=Shadowed System Browser\nMimeType=x-scheme-handler/https;\n",
        )
        .expect("write sys shadowed");
        std::fs::write(
            sys_dir.join("chromium.desktop"),
            "[Desktop Entry]\nType=Application\nName=Chromium\nMimeType=x-scheme-handler/http;\n",
        )
        .expect("write sys chromium");
        std::fs::write(
            sys_dir.join("hidden.desktop"),
            "[Desktop Entry]\nType=Application\nName=Hidden App\nHidden=true\nMimeType=text/plain;\n",
        )
        .expect("write sys hidden");
        std::fs::write(
            sys_dir.join("link.desktop"),
            "[Desktop Entry]\nType=Link\nName=Not An App\nMimeType=text/plain;\n",
        )
        .expect("write sys link");

        let state =
            read_default_apps_from(&dir.join("missing-mimeapps.list"), &[user_dir, sys_dir]);
        let web = state
            .categories
            .iter()
            .find(|(cat, _, _)| *cat == DefaultAppCategory::WebBrowser)
            .expect("web browser category");
        assert_eq!(web.1, None);
        assert_eq!(
            web.2,
            vec![
                DefaultAppCandidate {
                    desktop_id: "chromium.desktop".to_string(),
                    name: "Chromium".to_string(),
                },
                DefaultAppCandidate {
                    desktop_id: "firefox.desktop".to_string(),
                    name: "Firefox Custom".to_string(),
                },
            ]
        );

        let text = state
            .categories
            .iter()
            .find(|(cat, _, _)| *cat == DefaultAppCategory::TextEditor)
            .expect("text editor category");
        assert!(text.2.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn write_desktop_entry(dir: &Path, filename: &str, name: &str, mimes: &str, categories: &str) {
        let mut body =
            format!("[Desktop Entry]\nType=Application\nName={name}\nMimeType={mimes}\n");
        if !categories.is_empty() {
            body.push_str(&format!("Categories={categories}\n"));
        }
        std::fs::write(dir.join(filename), body).expect("write desktop entry");
    }

    fn candidate_ids(state: &DefaultAppsState, category: DefaultAppCategory) -> Vec<&str> {
        state
            .categories
            .iter()
            .find(|(cat, _, _)| *cat == category)
            .expect("category present")
            .2
            .iter()
            .map(|c| c.desktop_id.as_str())
            .collect()
    }

    #[test]
    fn read_default_apps_filters_incidental_mime_handlers_by_category() {
        let dir = unique_temp_dir("category-filter");
        let apps_dir = dir.join("apps");
        std::fs::create_dir_all(&apps_dir).expect("create apps dir");

        write_desktop_entry(
            &apps_dir,
            "firefox.desktop",
            "Firefox",
            "x-scheme-handler/https;image/png;",
            "Network;WebBrowser;",
        );
        write_desktop_entry(
            &apps_dir,
            "chatgpt.desktop",
            "ChatGPT",
            "x-scheme-handler/https;",
            "Network;",
        );
        write_desktop_entry(
            &apps_dir,
            "thunar.desktop",
            "Thunar",
            "inode/directory;",
            "System;FileManager;",
        );
        write_desktop_entry(
            &apps_dir,
            "org.gnome.baobab.desktop",
            "Disk Usage Analyzer",
            "inode/directory;",
            "GTK;GNOME;System;Filesystem;Utility;",
        );
        write_desktop_entry(
            &apps_dir,
            "gedit.desktop",
            "Text Editor",
            "text/plain;",
            "Utility;TextEditor;",
        );
        write_desktop_entry(
            &apps_dir,
            "vtune.desktop",
            "Intel VTune Profiler",
            "text/plain;",
            "Development;Profiling;",
        );
        write_desktop_entry(
            &apps_dir,
            "libreoffice-writer.desktop",
            "LibreOffice Writer",
            "text/plain;",
            "Office;WordProcessor;",
        );
        write_desktop_entry(
            &apps_dir,
            "eog.desktop",
            "Image Viewer",
            "image/png;",
            "Graphics;2DGraphics;Viewer;",
        );
        write_desktop_entry(
            &apps_dir,
            "gimp.desktop",
            "GIMP",
            "image/png;",
            "Graphics;2DGraphics;RasterGraphics;",
        );
        write_desktop_entry(
            &apps_dir,
            "kdenlive.desktop",
            "Kdenlive",
            "image/png;",
            "AudioVideo;Video;",
        );

        let state = read_default_apps_from(&dir.join("missing-mimeapps.list"), &[apps_dir]);
        assert_eq!(candidate_ids(&state, DefaultAppCategory::WebBrowser), vec!["firefox.desktop"]);
        assert_eq!(candidate_ids(&state, DefaultAppCategory::FileManager), vec!["thunar.desktop"]);
        assert_eq!(candidate_ids(&state, DefaultAppCategory::TextEditor), vec!["gedit.desktop"]);
        assert_eq!(candidate_ids(&state, DefaultAppCategory::ImageViewer), vec!["eog.desktop"]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_default_apps_keeps_configured_default_and_falls_back_when_no_category_matches() {
        let dir = unique_temp_dir("category-fallback");
        let apps_dir = dir.join("apps");
        std::fs::create_dir_all(&apps_dir).expect("create apps dir");
        let mimeapps_path = dir.join("mimeapps.list");

        write_desktop_entry(
            &apps_dir,
            "gedit.desktop",
            "Text Editor",
            "text/plain;",
            "Utility;TextEditor;",
        );
        write_desktop_entry(
            &apps_dir,
            "vtune.desktop",
            "Intel VTune Profiler",
            "text/plain;",
            "Development;Profiling;",
        );
        // Only MIME-matching browsers without Categories= -> triggers fallback to all MIME matches.
        write_desktop_entry(&apps_dir, "firefox.desktop", "Firefox", "x-scheme-handler/https;", "");
        write_desktop_entry(
            &apps_dir,
            "chromium.desktop",
            "Chromium",
            "x-scheme-handler/http;",
            "",
        );

        std::fs::write(&mimeapps_path, "[Default Applications]\ntext/plain=vtune.desktop\n")
            .expect("write mimeapps.list");

        let state = read_default_apps_from(&mimeapps_path, &[apps_dir]);
        assert_eq!(
            candidate_ids(&state, DefaultAppCategory::TextEditor),
            vec!["vtune.desktop", "gedit.desktop"]
        );
        assert_eq!(
            candidate_ids(&state, DefaultAppCategory::WebBrowser),
            vec!["chromium.desktop", "firefox.desktop"]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
