use std::{borrow::Cow, sync::OnceLock};

const MAGIC: &[u8; 4] = b"TEMJ";
const VERSION: u32 = 1;
const HEADER_SIZE: usize = 12;
const RECORD_SIZE: usize = 26;

static RAW_EMOJI_TABLE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/emoji_table.bin"));
static GLOBAL_DATASET: OnceLock<EmojiDataset> = OnceLock::new();

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum EmojiCategory {
    Smileys = 0,
    People = 1,
    Animals = 2,
    Food = 3,
    Travel = 4,
    Activities = 5,
    Objects = 6,
    Symbols = 7,
    Flags = 8,
    NerdSymbols = 9,
}

impl EmojiCategory {
    pub const ALL: &'static [EmojiCategory] = &[
        Self::Smileys,
        Self::People,
        Self::Animals,
        Self::Food,
        Self::Travel,
        Self::Activities,
        Self::Objects,
        Self::Symbols,
        Self::Flags,
        Self::NerdSymbols,
    ];

    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Smileys),
            1 => Some(Self::People),
            2 => Some(Self::Animals),
            3 => Some(Self::Food),
            4 => Some(Self::Travel),
            5 => Some(Self::Activities),
            6 => Some(Self::Objects),
            7 => Some(Self::Symbols),
            8 => Some(Self::Flags),
            9 => Some(Self::NerdSymbols),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Smileys => "Smileys",
            Self::People => "People",
            Self::Animals => "Animals",
            Self::Food => "Food",
            Self::Travel => "Travel",
            Self::Activities => "Activities",
            Self::Objects => "Objects",
            Self::Symbols => "Symbols",
            Self::Flags => "Flags",
            Self::NerdSymbols => "Dev",
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            Self::Smileys => "😀",
            Self::People => "👋",
            Self::Animals => "🐾",
            Self::Food => "🍕",
            Self::Travel => "🚀",
            Self::Activities => "⚽",
            Self::Objects => "💡",
            Self::Symbols => "✨",
            Self::Flags => "🏁",
            Self::NerdSymbols => "⌘",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SkinTone {
    #[default]
    Default,
    Light,       // U+1F3FB
    MediumLight, // U+1F3FC
    Medium,      // U+1F3FD
    MediumDark,  // U+1F3FE
    Dark,        // U+1F3FF
}

impl SkinTone {
    pub const ALL: &'static [SkinTone] = &[
        Self::Default,
        Self::Light,
        Self::MediumLight,
        Self::Medium,
        Self::MediumDark,
        Self::Dark,
    ];

    pub fn modifier(self) -> Option<char> {
        match self {
            Self::Default => None,
            Self::Light => Some('\u{1F3FB}'),
            Self::MediumLight => Some('\u{1F3FC}'),
            Self::Medium => Some('\u{1F3FD}'),
            Self::MediumDark => Some('\u{1F3FE}'),
            Self::Dark => Some('\u{1F3FF}'),
        }
    }

    pub fn swatch_glyph(self) -> &'static str {
        match self {
            Self::Default => "👋",
            Self::Light => "👋🏻",
            Self::MediumLight => "👋🏼",
            Self::Medium => "👋🏽",
            Self::MediumDark => "👋🏾",
            Self::Dark => "👋🏿",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EmojiEntry {
    pub index: u32,
    pub glyph: &'static str,
    pub name: &'static str,
    pub shortcodes: &'static str,
    pub keywords: &'static str,
    pub category: EmojiCategory,
    pub supports_skin_tone: bool,
}

pub struct EmojiDataset {
    raw: &'static [u8],
    count: usize,
    pool_start: usize,
}

impl EmojiDataset {
    pub fn global() -> &'static EmojiDataset {
        GLOBAL_DATASET.get_or_init(|| {
            Self::from_bytes(RAW_EMOJI_TABLE).expect("embedded emoji_table.bin must be valid")
        })
    }

    pub fn from_bytes(raw: &'static [u8]) -> Result<Self, &'static str> {
        if raw.len() < HEADER_SIZE {
            return Err("emoji table header truncated");
        }
        if &raw[0..4] != MAGIC {
            return Err("invalid emoji table magic");
        }
        let version = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]);
        if version != VERSION {
            return Err("unsupported emoji table version");
        }
        let entry_count = u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]);
        let count = usize::try_from(entry_count).map_err(|_| "emoji entry count overflow")?;
        let index_bytes = count
            .checked_mul(RECORD_SIZE)
            .ok_or("emoji index table size overflow")?;
        let pool_start = HEADER_SIZE
            .checked_add(index_bytes)
            .ok_or("emoji table size overflow")?;
        if pool_start > raw.len() {
            return Err("emoji table index truncated");
        }
        Ok(Self { raw, count, pool_start })
    }

    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub fn get(&self, index: usize) -> Option<EmojiEntry> {
        if index >= self.count {
            return None;
        }
        let rec_off = HEADER_SIZE.checked_add(index.checked_mul(RECORD_SIZE)?)?;
        let rec_end = rec_off.checked_add(RECORD_SIZE)?;
        let rec = self.raw.get(rec_off..rec_end)?;
        let pool = self.raw.get(self.pool_start..)?;

        let glyph = read_pool_str(pool, read_u32(rec, 0)?, read_u16(rec, 4)?)?;
        let name = read_pool_str(pool, read_u32(rec, 6)?, read_u16(rec, 10)?)?;
        let shortcodes = read_pool_str(pool, read_u32(rec, 12)?, read_u16(rec, 16)?)?;
        let keywords = read_pool_str(pool, read_u32(rec, 18)?, read_u16(rec, 22)?)?;
        let category = EmojiCategory::from_u8(*rec.get(24)?)?;
        let flags = *rec.get(25)?;
        let supports_skin_tone = (flags & 1) != 0;
        let index_u32 = u32::try_from(index).ok()?;

        Some(EmojiEntry {
            index: index_u32,
            glyph,
            name,
            shortcodes,
            keywords,
            category,
            supports_skin_tone,
        })
    }

    pub fn iter(&self) -> impl Iterator<Item = EmojiEntry> + '_ {
        (0..self.count).filter_map(|idx| self.get(idx))
    }
}

fn read_u32(buf: &[u8], offset: usize) -> Option<u32> {
    let bytes: [u8; 4] = buf.get(offset..offset.checked_add(4)?)?.try_into().ok()?;
    Some(u32::from_le_bytes(bytes))
}

fn read_u16(buf: &[u8], offset: usize) -> Option<u16> {
    let bytes: [u8; 2] = buf.get(offset..offset.checked_add(2)?)?.try_into().ok()?;
    Some(u16::from_le_bytes(bytes))
}

fn read_pool_str(pool: &'static [u8], off: u32, len: u16) -> Option<&'static str> {
    let start = usize::try_from(off).ok()?;
    let end = start.checked_add(usize::from(len))?;
    let bytes = pool.get(start..end)?;
    std::str::from_utf8(bytes).ok()
}

/// Applies `tone` to `entry.glyph` when `entry.supports_skin_tone` and `tone != SkinTone::Default`.
/// Strips trailing U+FE0F before inserting the Fitzpatrick modifier on base emoji / before first ZWJ.
pub fn apply_skin_tone(entry: EmojiEntry, tone: SkinTone) -> Cow<'static, str> {
    if !entry.supports_skin_tone {
        return Cow::Borrowed(entry.glyph);
    }
    let Some(modifier) = tone.modifier() else {
        return Cow::Borrowed(entry.glyph);
    };
    let mut chars = entry.glyph.chars();
    let Some(first) = chars.next() else {
        return Cow::Borrowed(entry.glyph);
    };
    let rest = chars.as_str();
    let rest = rest.strip_prefix('\u{FE0F}').unwrap_or(rest);

    let mut out = String::with_capacity(entry.glyph.len() + modifier.len_utf8());
    out.push(first);
    out.push(modifier);
    out.push_str(rest);
    Cow::Owned(out)
}

#[cfg(test)]
mod tests {
    use {super::*, std::collections::HashSet};

    #[test]
    fn global_dataset_loads_all_categories_and_entries() {
        let ds = EmojiDataset::global();
        assert!(!ds.is_empty());
        assert!(ds.len() >= 400, "expected at least 400 entries, got {}", ds.len());

        let mut seen_categories = HashSet::new();
        let mut skin_tone_count = 0usize;
        for (i, entry) in ds.iter().enumerate() {
            assert_eq!(entry.index as usize, i);
            assert!(!entry.glyph.is_empty());
            assert!(!entry.name.is_empty());
            seen_categories.insert(entry.category);
            if entry.supports_skin_tone {
                skin_tone_count += 1;
            }
        }

        assert_eq!(seen_categories.len(), EmojiCategory::ALL.len());
        for cat in EmojiCategory::ALL {
            assert!(seen_categories.contains(cat), "missing category {cat:?}");
        }
        assert!(skin_tone_count > 0);
        assert!(ds.get(ds.len()).is_none());
    }

    #[test]
    fn from_bytes_rejects_bad_magic_and_truncated_data() {
        assert!(EmojiDataset::from_bytes(b"").is_err());
        assert!(EmojiDataset::from_bytes(b"TEMJ\x01\x00\x00").is_err());
        assert!(EmojiDataset::from_bytes(b"BAD!\x01\x00\x00\x00\x00\x00\x00\x00").is_err());
        // Unsupported version = 2
        assert!(EmojiDataset::from_bytes(b"TEMJ\x02\x00\x00\x00\x00\x00\x00\x00").is_err());
        // Claims 1 entry (needs 12 + 26 = 38 bytes), only 12 provided
        assert!(EmojiDataset::from_bytes(b"TEMJ\x01\x00\x00\x00\x01\x00\x00\x00").is_err());
        // Overflow check: entry_count = u32::MAX
        assert!(EmojiDataset::from_bytes(b"TEMJ\x01\x00\x00\x00\xff\xff\xff\xff").is_err());

        // Valid header + 1 record pointing out of pool bounds -> from_bytes ok, get(0) safely None
        let mut malformed_pool = Vec::new();
        malformed_pool.extend_from_slice(b"TEMJ");
        malformed_pool.extend_from_slice(&1u32.to_le_bytes());
        malformed_pool.extend_from_slice(&1u32.to_le_bytes());
        malformed_pool.extend_from_slice(&100u32.to_le_bytes()); // glyph_off out of bounds
        malformed_pool.extend_from_slice(&4u16.to_le_bytes());
        malformed_pool.extend_from_slice(&[0u8; 20]);
        let leaked: &'static [u8] = Box::leak(malformed_pool.into_boxed_slice());
        let ds = EmojiDataset::from_bytes(leaked).expect("header and index table length valid");
        assert_eq!(ds.len(), 1);
        assert!(ds.get(0).is_none());
    }

    #[test]
    fn apply_skin_tone_handles_plain_fe0f_zwj_and_unsupported() {
        let plain = EmojiEntry {
            index: 0,
            glyph: "👋",
            name: "waving hand",
            shortcodes: "wave",
            keywords: "hand",
            category: EmojiCategory::People,
            supports_skin_tone: true,
        };
        assert!(matches!(apply_skin_tone(plain, SkinTone::Default), Cow::Borrowed("👋")));
        assert_eq!(apply_skin_tone(plain, SkinTone::Light).as_ref(), "👋🏻");
        assert_eq!(apply_skin_tone(plain, SkinTone::Dark).as_ref(), "👋🏿");

        let with_fe0f = EmojiEntry {
            index: 1,
            glyph: "✌️",
            name: "victory hand",
            shortcodes: "v",
            keywords: "peace",
            category: EmojiCategory::People,
            supports_skin_tone: true,
        };
        assert_eq!(apply_skin_tone(with_fe0f, SkinTone::Medium).as_ref(), "✌🏽");

        let with_zwj = EmojiEntry {
            index: 2,
            glyph: "👩‍💻",
            name: "woman technologist",
            shortcodes: "woman_technologist",
            keywords: "coder",
            category: EmojiCategory::People,
            supports_skin_tone: true,
        };
        assert_eq!(apply_skin_tone(with_zwj, SkinTone::MediumLight).as_ref(), "👩🏼‍💻");

        let with_fe0f_zwj = EmojiEntry {
            index: 3,
            glyph: "🏋️‍♂️",
            name: "man lifting weights",
            shortcodes: "man_lifting_weights",
            keywords: "gym",
            category: EmojiCategory::People,
            supports_skin_tone: true,
        };
        assert_eq!(apply_skin_tone(with_fe0f_zwj, SkinTone::MediumDark).as_ref(), "🏋🏾‍♂️");

        let unsupported = EmojiEntry {
            index: 4,
            glyph: "😀",
            name: "grinning face",
            shortcodes: "grinning",
            keywords: "smile",
            category: EmojiCategory::Smileys,
            supports_skin_tone: false,
        };
        assert!(matches!(apply_skin_tone(unsupported, SkinTone::Light), Cow::Borrowed("😀")));
    }
}
