pub mod dataset;
pub mod frecency;
pub mod search;

pub use {
    dataset::{apply_skin_tone, EmojiCategory, EmojiDataset, EmojiEntry, SkinTone},
    frecency::{default_emoji_frecency_path, EmojiFrecencyEntry, EmojiFrecencyStore},
    search::{search_emojis, EmojiFilter},
};
