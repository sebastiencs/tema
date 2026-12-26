use crate::emoji::{
    dataset::{EmojiCategory, EmojiDataset, EmojiEntry},
    frecency::EmojiFrecencyStore,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EmojiFilter {
    #[default]
    All,
    Recent,
    Category(EmojiCategory),
}

/// Fills `out` (reusing its allocation) with matching dataset indices sorted by score.
/// Performs zero per-entry heap allocations during scoring.
pub fn search_emojis(
    dataset: &EmojiDataset,
    frecency: &EmojiFrecencyStore,
    now_unix_secs: u64,
    filter: EmojiFilter,
    query: &str,
    max_results: usize,
    out: &mut Vec<usize>,
) {
    out.clear();
    if max_results == 0 || dataset.is_empty() {
        return;
    }

    let q = query.trim();
    if q.is_empty() {
        fill_empty_query(dataset, frecency, now_unix_secs, filter, max_results, out);
        return;
    }

    let mut scored: Vec<(u32, usize)> = Vec::with_capacity(dataset.len().min(max_results));
    for entry in dataset.iter() {
        if let EmojiFilter::Category(cat) = filter {
            if entry.category != cat {
                continue;
            }
        }
        if let Some(match_score) = score_entry(entry, q) {
            let frecency_bonus = frecency.score(entry.glyph, now_unix_secs).min(200);
            scored.push((match_score.saturating_add(frecency_bonus), entry.index as usize));
        }
    }

    let cmp = |a: &(u32, usize), b: &(u32, usize)| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1));
    if scored.len() > max_results {
        scored.select_nth_unstable_by(max_results - 1, cmp);
        scored.truncate(max_results);
    }
    scored.sort_unstable_by(cmp);

    out.extend(scored.into_iter().map(|(_, idx)| idx));
}

fn fill_empty_query(
    dataset: &EmojiDataset,
    frecency: &EmojiFrecencyStore,
    now_unix_secs: u64,
    filter: EmojiFilter,
    max_results: usize,
    out: &mut Vec<usize>,
) {
    match filter {
        EmojiFilter::All => {
            out.extend((0..dataset.len()).take(max_results));
        }
        EmojiFilter::Category(cat) => {
            out.extend(
                dataset
                    .iter()
                    .filter(|entry| entry.category == cat)
                    .map(|entry| entry.index as usize)
                    .take(max_results),
            );
        }
        EmojiFilter::Recent => {
            if frecency.is_empty() {
                return;
            }
            let mut recent: Vec<(u32, u64, usize)> = Vec::new();
            for entry in dataset.iter() {
                let score = frecency.score(entry.glyph, now_unix_secs);
                if score > 0 {
                    recent.push((score, frecency.last_used(entry.glyph), entry.index as usize));
                }
            }
            let cmp = |a: &(u32, u64, usize), b: &(u32, u64, usize)| {
                (b.0, b.1).cmp(&(a.0, a.1)).then_with(|| a.2.cmp(&b.2))
            };
            if recent.len() > max_results {
                recent.select_nth_unstable_by(max_results - 1, cmp);
                recent.truncate(max_results);
            }
            recent.sort_unstable_by(cmp);
            out.extend(recent.into_iter().map(|(_, _, idx)| idx));
        }
    }
}

fn score_entry(entry: EmojiEntry, query: &str) -> Option<u32> {
    if has_exact_token_ascii_ci(entry.shortcodes, query) {
        return Some(1000);
    }

    if has_prefix_token_ascii_ci(entry.shortcodes, query) {
        return Some(700);
    }

    if let Some(at_start) = match_name_word_boundary_ascii_ci(entry.name, query) {
        return Some(if at_start { 520 } else { 500 });
    }

    if contains_ascii_ci(entry.name, query) || contains_ascii_ci(entry.shortcodes, query) {
        return Some(300);
    }

    if has_exact_token_ascii_ci(entry.keywords, query) {
        return Some(350);
    }
    if has_prefix_token_ascii_ci(entry.keywords, query) {
        return Some(320);
    }
    if contains_ascii_ci(entry.keywords, query) {
        return Some(300);
    }

    if subsequence_ascii_ci(entry.name, query)
        || subsequence_ascii_ci(entry.shortcodes, query)
        || subsequence_ascii_ci(entry.keywords, query)
    {
        return Some(100);
    }

    None
}

#[inline]
fn starts_with_ascii_ci(haystack: &str, needle: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    h.len() >= n.len() && h[..n.len()].eq_ignore_ascii_case(n)
}

#[inline]
fn contains_ascii_ci(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.len() > h.len() {
        return false;
    }
    h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
}

#[inline]
fn has_exact_token_ascii_ci(tokens: &str, query: &str) -> bool {
    tokens
        .split(' ')
        .any(|tok| !tok.is_empty() && tok.eq_ignore_ascii_case(query))
}

#[inline]
fn has_prefix_token_ascii_ci(tokens: &str, query: &str) -> bool {
    tokens
        .split(' ')
        .any(|tok| !tok.is_empty() && starts_with_ascii_ci(tok, query))
}

#[inline]
fn match_name_word_boundary_ascii_ci(name: &str, query: &str) -> Option<bool> {
    if starts_with_ascii_ci(name, query) {
        return Some(true);
    }
    let bytes = name.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if matches!(b, b' ' | b'-' | b'_' | b'.' | b'/') {
            let next = i + 1;
            if next < bytes.len() && starts_with_ascii_ci(&name[next..], query) {
                return Some(false);
            }
        }
    }
    None
}

#[inline]
fn subsequence_ascii_ci(haystack: &str, needle: &str) -> bool {
    let mut n_chars = needle.chars();
    let Some(mut target) = n_chars.next().map(|c| c.to_ascii_lowercase()) else {
        return true;
    };
    for ch in haystack.chars() {
        if ch.to_ascii_lowercase() == target {
            match n_chars.next() {
                Some(next) => target = next.to_ascii_lowercase(),
                None => return true,
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_query_filters_by_category_and_recent() {
        let ds = EmojiDataset::global();
        let mut frecency = EmojiFrecencyStore::default();
        let mut out = Vec::new();

        // EmojiFilter::All returns dataset order.
        search_emojis(ds, &frecency, 1_000, EmojiFilter::All, "", 1_000, &mut out);
        assert_eq!(out.len(), ds.len());
        assert_eq!(out[0], 0);
        assert_eq!(out[ds.len() - 1], ds.len() - 1);

        // EmojiFilter::Category filters strictly to that category in dataset order.
        search_emojis(
            ds,
            &frecency,
            1_000,
            EmojiFilter::Category(EmojiCategory::NerdSymbols),
            "   ",
            1_000,
            &mut out,
        );
        assert!(!out.is_empty());
        for &idx in &out {
            assert_eq!(ds.get(idx).unwrap().category, EmojiCategory::NerdSymbols);
        }
        assert!(out.windows(2).all(|w| w[0] < w[1]));

        // EmojiFilter::Recent with empty frecency returns empty.
        search_emojis(ds, &frecency, 1_000, EmojiFilter::Recent, "", 100, &mut out);
        assert!(out.is_empty());

        // Populate frecency: 🔥 used twice recently, 🚀 used once earlier, 😀 used once most recently.
        frecency.record_use("🚀", 900);
        frecency.record_use("🔥", 950);
        frecency.record_use("🔥", 980);
        frecency.record_use("😀", 995);

        search_emojis(ds, &frecency, 1_000, EmojiFilter::Recent, "", 100, &mut out);
        let glyphs: Vec<&str> = out.iter().map(|&idx| ds.get(idx).unwrap().glyph).collect();
        // 🔥 has count 2 * 4 = 8; 😀 has count 1 * 4 = 4 (last_used 995); 🚀 has count 1 * 4 = 4 (last_used 900).
        assert_eq!(glyphs, vec!["🔥", "😀", "🚀"]);
    }

    #[test]
    fn fuzzy_search_ranks_exact_shortcode_above_keyword_and_subsequence() {
        let ds = EmojiDataset::global();
        let frecency = EmojiFrecencyStore::default();
        let mut out = Vec::new();

        // Exact shortcode "smile" (😄) must outrank shortcode prefix "smiley" (😃)
        // and keyword "smile" (😊 / 🙂).
        search_emojis(ds, &frecency, 1_000, EmojiFilter::All, "SMILE", 20, &mut out);
        assert!(!out.is_empty());
        assert_eq!(ds.get(out[0]).unwrap().glyph, "😄");

        let pos_smiley = out
            .iter()
            .position(|&idx| ds.get(idx).unwrap().glyph == "😃")
            .expect("smiley prefix in results");
        let pos_blush = out
            .iter()
            .position(|&idx| ds.get(idx).unwrap().glyph == "😊")
            .expect("blush keyword in results");
        assert!(0 < pos_smiley && pos_smiley < pos_blush);

        // Subsequence match ("gfws" -> "grinning face with sweat" 😅) works with zero allocs.
        search_emojis(ds, &frecency, 1_000, EmojiFilter::All, "gfws", 20, &mut out);
        assert!(out.iter().any(|&idx| ds.get(idx).unwrap().glyph == "😅"));

        // Non-empty query under EmojiFilter::Recent falls back to searching all entries.
        search_emojis(ds, &frecency, 1_000, EmojiFilter::Recent, "rocket", 10, &mut out);
        assert!(!out.is_empty());
        assert_eq!(ds.get(out[0]).unwrap().glyph, "🚀");

        // Non-empty query under EmojiFilter::Category restricts to that category.
        search_emojis(
            ds,
            &frecency,
            1_000,
            EmojiFilter::Category(EmojiCategory::Travel),
            "rocket",
            10,
            &mut out,
        );
        assert!(!out.is_empty());
        assert!(out
            .iter()
            .all(|&idx| ds.get(idx).unwrap().category == EmojiCategory::Travel));
    }

    #[test]
    fn search_respects_max_results_and_reuses_output_vec() {
        let ds = EmojiDataset::global();
        let frecency = EmojiFrecencyStore::default();
        let mut out = Vec::with_capacity(64);
        let initial_ptr = out.as_ptr();
        let initial_cap = out.capacity();

        search_emojis(ds, &frecency, 1_000, EmojiFilter::All, "face", 5, &mut out);
        assert_eq!(out.len(), 5);
        assert_eq!(out.as_ptr(), initial_ptr);
        assert_eq!(out.capacity(), initial_cap);

        search_emojis(ds, &frecency, 1_000, EmojiFilter::All, "", 12, &mut out);
        assert_eq!(out.len(), 12);
        assert_eq!(out.as_ptr(), initial_ptr);
        assert_eq!(out.capacity(), initial_cap);

        search_emojis(ds, &frecency, 1_000, EmojiFilter::All, "face", 0, &mut out);
        assert!(out.is_empty());
        assert_eq!(out.as_ptr(), initial_ptr);
        assert_eq!(out.capacity(), initial_cap);
    }
}
