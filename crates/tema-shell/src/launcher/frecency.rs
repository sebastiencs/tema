use std::{
    collections::HashMap,
    env,
    ffi::OsStr,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FrecencyEntry {
    pub count: u32,
    pub last_used_unix_secs: u64,
}

#[derive(Clone, Debug, Default)]
pub struct FrecencyStore {
    path: PathBuf,
    entries: HashMap<String, FrecencyEntry>,
}

pub fn default_frecency_path() -> PathBuf {
    default_frecency_path_from(
        env::var_os("XDG_STATE_HOME").as_deref(),
        env::var_os("HOME").as_deref(),
    )
}

fn default_frecency_path_from(xdg_state_home: Option<&OsStr>, home: Option<&OsStr>) -> PathBuf {
    if let Some(state_home) = xdg_state_home.filter(|v| !v.is_empty()) {
        return PathBuf::from(state_home)
            .join("tema-shell")
            .join("launcher-frecency.json");
    }
    if let Some(home_dir) = home.filter(|v| !v.is_empty()) {
        return PathBuf::from(home_dir)
            .join(".local")
            .join("state")
            .join("tema-shell")
            .join("launcher-frecency.json");
    }
    PathBuf::from("/tmp/tema-shell-launcher-frecency.json")
}

impl FrecencyStore {
    pub fn load(path: PathBuf) -> Self {
        let entries = match std::fs::read_to_string(&path) {
            Ok(content) => match serde_json::from_str::<HashMap<String, FrecencyEntry>>(&content) {
                Ok(map) => map,
                Err(err) => {
                    log::debug!(
                        "ignoring corrupt launcher frecency file {}: {err}",
                        path.display()
                    );
                    HashMap::new()
                }
            },
            Err(err) => {
                log::debug!(
                    "launcher frecency file {} unavailable ({err}); starting empty",
                    path.display()
                );
                HashMap::new()
            }
        };

        Self { path, entries }
    }

    pub fn record_use(&mut self, id: &str, now_unix_secs: u64) {
        let entry = self.entries.entry(id.to_string()).or_default();
        entry.count = entry.count.saturating_add(1);
        entry.last_used_unix_secs = now_unix_secs;
        self.save();
    }

    pub fn score(&self, id: &str, now_unix_secs: u64) -> u32 {
        let Some(entry) = self.entries.get(id) else {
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

    fn save(&self) {
        if let Some(parent) = self.path.parent() {
            if !parent.as_os_str().is_empty() {
                if let Err(err) = std::fs::create_dir_all(parent) {
                    log::warn!(
                        "failed to create launcher frecency dir {}: {err}",
                        parent.display()
                    );
                    return;
                }
            }
        }

        let json = match serde_json::to_vec_pretty(&self.entries) {
            Ok(bytes) => bytes,
            Err(err) => {
                log::warn!("failed to serialize launcher frecency store: {err}");
                return;
            }
        };

        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let tmp_name = format!(".launcher-frecency.{pid}.{seq}.tmp");
        let tmp_path = match self.path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.join(tmp_name),
            _ => PathBuf::from(tmp_name),
        };

        if let Err(err) = std::fs::write(&tmp_path, &json) {
            log::warn!("failed to write launcher frecency temp file {}: {err}", tmp_path.display());
            return;
        }

        if let Err(err) = std::fs::rename(&tmp_path, &self.path) {
            let _ = std::fs::remove_file(&tmp_path);
            log::warn!(
                "failed to rename launcher frecency temp file to {}: {err}",
                self.path.display()
            );
        }
    }
}

pub fn fuzzy_match(query: &str, candidate: &str) -> Option<i32> {
    let q: Vec<char> = query.to_lowercase().chars().collect();
    if q.is_empty() {
        return Some(0);
    }

    let c: Vec<char> = candidate.to_lowercase().chars().collect();
    if q.len() > c.len() {
        return None;
    }

    if q == c {
        return Some(1000);
    }

    if c.starts_with(&q) {
        return Some(850 - (c.len().min(100) as i32));
    }

    if let Some(span) = match_acronym(&q, &c) {
        return Some(650 - (span.min(100) as i32));
    }

    if let Some(start_idx) = find_substring(&q, &c) {
        return Some(450 - (start_idx.min(150) as i32));
    }

    if let Some(gap_chars) = match_subsequence(&q, &c) {
        return Some(200 - (gap_chars.min(150) as i32));
    }

    None
}

fn is_word_boundary(chars: &[char], idx: usize) -> bool {
    if idx == 0 {
        return true;
    }
    let prev = chars[idx - 1];
    prev.is_whitespace() || matches!(prev, '-' | '_' | '.' | '/')
}

fn match_acronym(q: &[char], c: &[char]) -> Option<usize> {
    let mut qi = 0;
    let mut first_idx = None;

    for (ci, &ch) in c.iter().enumerate() {
        if is_word_boundary(c, ci) && ch == q[qi] {
            let first = *first_idx.get_or_insert(ci);
            qi += 1;
            if qi == q.len() {
                return Some(ci - first);
            }
        }
    }

    None
}

fn find_substring(q: &[char], c: &[char]) -> Option<usize> {
    c.windows(q.len()).position(|window| window == q)
}

fn match_subsequence(q: &[char], c: &[char]) -> Option<usize> {
    let mut qi = 0;
    let mut first_idx = None;

    for (ci, &ch) in c.iter().enumerate() {
        if ch == q[qi] {
            let first = *first_idx.get_or_insert(ci);
            qi += 1;
            if qi == q.len() {
                let span = ci - first + 1;
                return Some(span.saturating_sub(q.len()));
            }
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_temp_dir(label: &str) -> PathBuf {
        static TEST_SEQ: AtomicU64 = AtomicU64::new(0);
        let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            env::temp_dir().join(format!("tema-shell-frecency-{label}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn fuzzy_match_ranks_exact_prefix_acronym_substring_subsequence() {
        assert_eq!(fuzzy_match("", "Firefox"), Some(0));

        let exact = fuzzy_match("code", "Code").expect("exact");
        let prefix = fuzzy_match("code", "Code OSS").expect("prefix");
        let acronym = fuzzy_match("vsc", "Visual Studio Code").expect("acronym");
        let substring = fuzzy_match("stud", "Visual Studio Code").expect("substring");
        let subsequence = fuzzy_match("vde", "Visual Studio Code").expect("subsequence");

        assert_eq!(exact, 1000);
        assert!((750..=850).contains(&prefix));
        assert!((550..=650).contains(&acronym));
        assert!((300..=450).contains(&substring));
        assert!((50..=200).contains(&subsequence));

        assert!(exact > prefix);
        assert!(prefix > acronym);
        assert!(acronym > substring);
        assert!(substring > subsequence);
        assert!(subsequence > 0);

        // Word-boundary separator characters: '-', '_', '.', '/'
        assert!((550..=650).contains(&fuzzy_match("fb", "foo-bar").unwrap()));
        assert!((550..=650).contains(&fuzzy_match("fb", "foo_bar").unwrap()));
        assert!((550..=650).contains(&fuzzy_match("fb", "foo.bar").unwrap()));
        assert!((550..=650).contains(&fuzzy_match("fb", "foo/bar").unwrap()));

        // UTF-8 multi-byte safety (including case-folding expansion like 'İ' -> "i\u{307}")
        assert_eq!(fuzzy_match("über", "Über Terminal"), Some(850 - 13));
        assert!(fuzzy_match("straße", "STRAẞE").is_some());
        assert!(fuzzy_match("istanbul", "İstanbul").is_some());
        assert!(fuzzy_match("foo", "🦀foo").is_some());
        assert_eq!(fuzzy_match("zzz", "Firefox"), None);
        assert_eq!(fuzzy_match("longer", "hi"), None);
    }

    #[test]
    fn frecency_persists_atomically_and_handles_corrupt_json() {
        let dir = unique_temp_dir("atomic");
        let nested_path = dir.join("nested").join("launcher-frecency.json");

        // Missing file loads empty without error.
        let mut store = FrecencyStore::load(nested_path.clone());
        assert_eq!(store.score("app:firefox", 1_000_000), 0);

        store.record_use("app:firefox", 1_000_000);
        store.record_use("app:firefox", 1_000_100);
        store.record_use("app:ghostty", 900_000);

        // Verify no leftover .tmp files exist in the parent directory.
        let entries: Vec<String> = std::fs::read_dir(nested_path.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["launcher-frecency.json".to_string()]);

        // Reload from disk and verify counts & recency-weighted scores.
        let reloaded = FrecencyStore::load(nested_path.clone());
        // Used 100s ago (< 1h => 4x): count 2 * 4 = 8
        assert_eq!(reloaded.score("app:firefox", 1_000_200), 8);
        // Used 100_200s ago (> 1d, <= 1w => 2x): count 1 * 2 = 2
        assert_eq!(reloaded.score("app:ghostty", 1_000_200), 2);
        // Used > 1w ago (1x): count 2 * 1 = 2
        assert_eq!(reloaded.score("app:firefox", 2_000_000), 2);

        // Corrupt JSON gracefully returns an empty store.
        std::fs::write(&nested_path, "{ not valid json !!!").expect("write corrupt");
        let corrupt = FrecencyStore::load(nested_path.clone());
        assert_eq!(corrupt.score("app:firefox", 1_000_200), 0);

        // Default path resolution respects XDG_STATE_HOME -> HOME -> /tmp fallback.
        assert_eq!(
            default_frecency_path_from(
                Some(OsStr::new("/tmp/xdg-state")),
                Some(OsStr::new("/home/u"))
            ),
            PathBuf::from("/tmp/xdg-state/tema-shell/launcher-frecency.json")
        );
        assert_eq!(
            default_frecency_path_from(Some(OsStr::new("")), Some(OsStr::new("/home/u"))),
            PathBuf::from("/home/u/.local/state/tema-shell/launcher-frecency.json")
        );
        assert_eq!(
            default_frecency_path_from(None, None),
            PathBuf::from("/tmp/tema-shell-launcher-frecency.json")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
