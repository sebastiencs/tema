use std::{collections::HashMap, env, fs, path::Path};

const MAGIC: &[u8; 4] = b"TEMJ";
const VERSION: u32 = 1;
const MAX_CATEGORY: u8 = 9;

struct EntryRecord {
    glyph_off: u32,
    glyph_len: u16,
    name_off: u32,
    name_len: u16,
    shortcodes_off: u32,
    shortcodes_len: u16,
    keywords_off: u32,
    keywords_len: u16,
    category: u8,
    flags: u8,
}

fn intern_str<'a>(
    s: &'a str,
    pool: &mut Vec<u8>,
    interner: &mut HashMap<&'a str, (u32, u16)>,
    line_num: usize,
) -> (u32, u16) {
    if let Some(&loc) = interner.get(s) {
        return loc;
    }
    let off = u32::try_from(pool.len())
        .unwrap_or_else(|_| panic!("emoji string pool exceeds u32::MAX bytes at line {line_num}"));
    let len = u16::try_from(s.len()).unwrap_or_else(|_| {
        panic!("emoji string exceeds u16::MAX bytes at line {line_num}: {s:?}")
    });
    pool.extend_from_slice(s.as_bytes());
    interner.insert(s, (off, len));
    (off, len)
}

fn main() {
    let manifest_dir = env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR not set");
    let out_dir = env::var("OUT_DIR").expect("OUT_DIR not set");

    let seed_path = Path::new(&manifest_dir).join("assets/emoji_seed.tsv");
    println!("cargo:rerun-if-changed=assets/emoji_seed.tsv");

    let tsv = fs::read_to_string(&seed_path)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", seed_path.display()));

    let mut records = Vec::new();
    let mut pool = Vec::new();
    let mut interner: HashMap<&str, (u32, u16)> = HashMap::new();

    for (idx, raw_line) in tsv.lines().enumerate() {
        let line_num = idx + 1;
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        let line = raw_line.trim_end_matches('\r');
        let mut cols = line.split('\t');
        let cat_str = cols.next();
        let flags_str = cols.next();
        let glyph = cols.next();
        let name = cols.next();
        let shortcodes = cols.next();
        let keywords = cols.next();
        if cols.next().is_some() {
            panic!("emoji_seed.tsv line {line_num}: expected 6 tab-separated columns, found >6");
        }

        let (
            Some(cat_str),
            Some(flags_str),
            Some(glyph),
            Some(name),
            Some(shortcodes),
            Some(keywords),
        ) = (cat_str, flags_str, glyph, name, shortcodes, keywords)
        else {
            panic!("emoji_seed.tsv line {line_num}: expected 6 tab-separated columns");
        };

        let category: u8 = cat_str.parse().unwrap_or_else(|err| {
            panic!("emoji_seed.tsv line {line_num}: invalid category {cat_str:?}: {err}")
        });
        if category > MAX_CATEGORY {
            panic!(
                "emoji_seed.tsv line {line_num}: category {category} out of range 0..={MAX_CATEGORY}"
            );
        }

        let flags: u8 = flags_str.parse().unwrap_or_else(|err| {
            panic!("emoji_seed.tsv line {line_num}: invalid flags {flags_str:?}: {err}")
        });

        assert!(!glyph.is_empty(), "emoji_seed.tsv line {line_num}: glyph must not be empty");
        assert!(!name.is_empty(), "emoji_seed.tsv line {line_num}: name must not be empty");

        let (glyph_off, glyph_len) = intern_str(glyph, &mut pool, &mut interner, line_num);
        let (name_off, name_len) = intern_str(name, &mut pool, &mut interner, line_num);
        let (shortcodes_off, shortcodes_len) =
            intern_str(shortcodes, &mut pool, &mut interner, line_num);
        let (keywords_off, keywords_len) = intern_str(keywords, &mut pool, &mut interner, line_num);

        records.push(EntryRecord {
            glyph_off,
            glyph_len,
            name_off,
            name_len,
            shortcodes_off,
            shortcodes_len,
            keywords_off,
            keywords_len,
            category,
            flags,
        });
    }

    let entry_count = u32::try_from(records.len()).expect("emoji entry count exceeds u32::MAX");
    let mut out = Vec::with_capacity(12 + records.len() * 26 + pool.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&VERSION.to_le_bytes());
    out.extend_from_slice(&entry_count.to_le_bytes());

    for rec in &records {
        out.extend_from_slice(&rec.glyph_off.to_le_bytes());
        out.extend_from_slice(&rec.glyph_len.to_le_bytes());
        out.extend_from_slice(&rec.name_off.to_le_bytes());
        out.extend_from_slice(&rec.name_len.to_le_bytes());
        out.extend_from_slice(&rec.shortcodes_off.to_le_bytes());
        out.extend_from_slice(&rec.shortcodes_len.to_le_bytes());
        out.extend_from_slice(&rec.keywords_off.to_le_bytes());
        out.extend_from_slice(&rec.keywords_len.to_le_bytes());
        out.push(rec.category);
        out.push(rec.flags);
    }
    out.extend_from_slice(&pool);

    let out_path = Path::new(&out_dir).join("emoji_table.bin");
    fs::write(&out_path, &out)
        .unwrap_or_else(|err| panic!("failed to write {}: {err}", out_path.display()));
}
