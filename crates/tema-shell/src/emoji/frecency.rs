use {
    serde::{Deserialize, Serialize},
    std::{
        collections::HashMap,
        env,
        ffi::OsStr,
        fs::{self, OpenOptions},
        io::{self, Write},
        os::unix::fs::{OpenOptionsExt, PermissionsExt},
        path::{Path, PathBuf},
        sync::atomic::{AtomicU64, Ordering},
    },
};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct EmojiFrecencyEntry {
    pub count: u32,
    pub last_used_unix_secs: u64,
}

#[derive(Clone, Debug, Default)]
pub struct EmojiFrecencyStore {
    entries: HashMap<String, EmojiFrecencyEntry>, // keyed by base glyph
}

pub fn default_emoji_frecency_path() -> PathBuf {
    default_emoji_frecency_path_from(
        env::var_os("XDG_STATE_HOME").as_deref(),
        env::var_os("HOME").as_deref(),
    )
}

fn default_emoji_frecency_path_from(
    xdg_state_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> PathBuf {
    if let Some(state_home) = xdg_state_home.filter(|v| !v.is_empty()) {
        return PathBuf::from(state_home)
            .join("tema-shell")
            .join("emoji_frecency.json");
    }
    if let Some(home_dir) = home.filter(|v| !v.is_empty()) {
        return PathBuf::from(home_dir)
            .join(".local")
            .join("state")
            .join("tema-shell")
            .join("emoji_frecency.json");
    }
    PathBuf::from("/tmp/tema-shell-emoji-frecency.json")
}

impl EmojiFrecencyStore {
    pub fn load(path: &Path) -> Self {
        let entries = match fs::read_to_string(path) {
            Ok(content) => {
                match serde_json::from_str::<HashMap<String, EmojiFrecencyEntry>>(&content) {
                    Ok(map) => map,
                    Err(err) => {
                        log::debug!(
                            "ignoring corrupt emoji frecency file {}: {err}",
                            path.display()
                        );
                        HashMap::new()
                    }
                }
            }
            Err(err) => {
                log::debug!(
                    "emoji frecency file {} unavailable ({err}); starting empty",
                    path.display()
                );
                HashMap::new()
            }
        };

        Self { entries }
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }

        let json = serde_json::to_vec_pretty(&self.entries)?;

        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let tmp_name = format!(".emoji-frecency.{pid}.{seq}.tmp");
        let tmp_path = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.join(tmp_name),
            _ => PathBuf::from(tmp_name),
        };

        let write_res = (|| -> io::Result<()> {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp_path)?;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
            file.write_all(&json)?;
            file.sync_all()?;
            Ok(())
        })();

        if let Err(err) = write_res {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }

        if let Err(err) = fs::rename(&tmp_path, path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }

        Ok(())
    }

    pub fn record_use(&mut self, glyph: &str, now_unix_secs: u64) {
        let entry = self.entries.entry(glyph.to_string()).or_default();
        entry.count = entry.count.saturating_add(1);
        entry.last_used_unix_secs = now_unix_secs;
    }

    pub fn score(&self, glyph: &str, now_unix_secs: u64) -> u32 {
        let Some(entry) = self.entries.get(glyph) else {
            return 0;
        };
        let age = now_unix_secs.saturating_sub(entry.last_used_unix_secs);
        let mult: u32 = if age <= 3_600 {
            4
        } else if age <= 86_400 {
            3
        } else if age <= 7 * 86_400 {
            2
        } else {
            1
        };
        entry.count.saturating_mul(mult).min(200)
    }

    pub fn last_used(&self, glyph: &str) -> u64 {
        self.entries.get(glyph).map_or(0, |e| e.last_used_unix_secs)
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_temp_dir(label: &str) -> PathBuf {
        static TEST_SEQ: AtomicU64 = AtomicU64::new(0);
        let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir()
            .join(format!("tema-shell-emoji-frecency-{label}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn record_score_and_atomic_save_load_roundtrip() {
        let dir = unique_temp_dir("roundtrip");
        let nested_path = dir.join("nested").join("emoji_frecency.json");

        // Missing file loads empty without error.
        let mut store = EmojiFrecencyStore::load(&nested_path);
        assert!(store.is_empty());
        assert_eq!(store.score("😀", 1_000_000), 0);
        assert_eq!(store.last_used("😀"), 0);

        store.record_use("😀", 1_000_000);
        store.record_use("😀", 1_000_100);
        store.record_use("🚀", 990_000);
        store.record_use("🔥", 900_000);
        assert!(!store.is_empty());
        assert_eq!(store.last_used("😀"), 1_000_100);

        store.save(&nested_path).expect("save emoji frecency");

        // Verify no leftover .tmp files exist and file permissions are 0o600.
        let parent = nested_path.parent().unwrap();
        let entries: Vec<String> = fs::read_dir(parent)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["emoji_frecency.json".to_string()]);
        let mode = fs::symlink_metadata(&nested_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);

        // Reload and verify age multipliers (<=1h x4, <=24h x3, <=7d x2, >7d x1, capped at 200).
        let reloaded = EmojiFrecencyStore::load(&nested_path);
        assert!(!reloaded.is_empty());
        assert_eq!(reloaded.last_used("😀"), 1_000_100);
        // 100s ago (<= 1h => x4): 2 * 4 = 8
        assert_eq!(reloaded.score("😀", 1_000_200), 8);
        // 10_200s ago (<= 24h => x3): 1 * 3 = 3
        assert_eq!(reloaded.score("🚀", 1_000_200), 3);
        // 100_200s ago (<= 7d => x2): 1 * 2 = 2
        assert_eq!(reloaded.score("🔥", 1_000_200), 2);
        // > 7d => x1: 2 * 1 = 2
        assert_eq!(reloaded.score("😀", 2_000_000), 2);

        // Score is capped at 200.
        let mut capped = EmojiFrecencyStore::default();
        for i in 0..100 {
            capped.record_use("✨", 10_000 + i);
        }
        assert_eq!(capped.score("✨", 10_100), 200);

        // Corrupt JSON gracefully returns an empty store.
        fs::write(&nested_path, "{ not valid json !!!").expect("write corrupt");
        let corrupt = EmojiFrecencyStore::load(&nested_path);
        assert!(corrupt.is_empty());
        assert_eq!(corrupt.score("😀", 1_000_200), 0);

        // Default path resolution respects XDG_STATE_HOME -> HOME -> /tmp fallback.
        assert_eq!(
            default_emoji_frecency_path_from(
                Some(OsStr::new("/tmp/xdg-state")),
                Some(OsStr::new("/home/u"))
            ),
            PathBuf::from("/tmp/xdg-state/tema-shell/emoji_frecency.json")
        );
        assert_eq!(
            default_emoji_frecency_path_from(Some(OsStr::new("")), Some(OsStr::new("/home/u"))),
            PathBuf::from("/home/u/.local/state/tema-shell/emoji_frecency.json")
        );
        assert_eq!(
            default_emoji_frecency_path_from(None, None),
            PathBuf::from("/tmp/tema-shell-emoji-frecency.json")
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
