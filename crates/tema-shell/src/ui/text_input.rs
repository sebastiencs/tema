use crate::wayland::xkb::KeyModifiers;

const XKB_KEY_BACKSPACE: u32 = 0xff08;
const XKB_KEY_HOME: u32 = 0xff50;
const XKB_KEY_LEFT: u32 = 0xff51;
const XKB_KEY_RIGHT: u32 = 0xff53;
const XKB_KEY_END: u32 = 0xff57;
const XKB_KEY_DELETE: u32 = 0xffff;

const DEFAULT_MAX_CHARS: usize = 256;

/// Outcome of feeding a key event into [`TextInput::handle_key`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TextInputEvent {
    Changed,
    CursorMoved,
    None,
}

/// Reusable UTF-8 safe single-line text input widget.
#[derive(Clone, Debug)]
pub struct TextInput {
    text: String,
    /// Cursor position in Unicode scalar values (`0..=self.text.chars().count()`).
    cursor: usize,
    max_chars: usize,
}

impl Default for TextInput {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_CHARS)
    }
}

impl TextInput {
    /// Create an empty [`TextInput`] capped at `max_chars` (clamped to at least 1).
    pub fn new(max_chars: usize) -> Self {
        Self { text: String::new(), cursor: 0, max_chars: max_chars.max(1) }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
    }

    /// Replace the input text, truncating to `max_chars` and placing the cursor at the end.
    pub fn set_text(&mut self, text: impl Into<String>) {
        let s = text.into();
        let truncated: String = s.chars().take(self.max_chars).collect();
        self.cursor = truncated.chars().count();
        self.text = truncated;
    }

    /// Split the text into slices before and after the cursor at a valid UTF-8 boundary.
    pub fn split_at_cursor(&self) -> (&str, &str) {
        self.text.split_at(self.byte_index(self.cursor))
    }

    /// Process a key press event and return how the input state changed.
    pub fn handle_key(
        &mut self,
        keysym: u32,
        utf8: &str,
        modifiers: KeyModifiers,
    ) -> TextInputEvent {
        if modifiers.ctrl && (keysym == 0x0075 || keysym == 0x0055) {
            return if self.text.is_empty() {
                TextInputEvent::None
            } else {
                self.clear();
                TextInputEvent::Changed
            };
        }

        if modifiers.ctrl && (keysym == 0x0077 || keysym == 0x0057) {
            return self.delete_word_before_cursor();
        }

        if (modifiers.ctrl && (keysym == 0x0061 || keysym == 0x0041)) || keysym == XKB_KEY_HOME {
            return if self.cursor > 0 {
                self.cursor = 0;
                TextInputEvent::CursorMoved
            } else {
                TextInputEvent::None
            };
        }

        if (modifiers.ctrl && (keysym == 0x0065 || keysym == 0x0045)) || keysym == XKB_KEY_END {
            let len = self.char_len();
            return if self.cursor < len {
                self.cursor = len;
                TextInputEvent::CursorMoved
            } else {
                TextInputEvent::None
            };
        }

        match keysym {
            XKB_KEY_LEFT => {
                if self.cursor > 0 {
                    self.cursor -= 1;
                    TextInputEvent::CursorMoved
                } else {
                    TextInputEvent::None
                }
            }
            XKB_KEY_RIGHT => {
                if self.cursor < self.char_len() {
                    self.cursor += 1;
                    TextInputEvent::CursorMoved
                } else {
                    TextInputEvent::None
                }
            }
            XKB_KEY_BACKSPACE => {
                if self.cursor == 0 {
                    return TextInputEvent::None;
                }
                let end_byte = self.byte_index(self.cursor);
                if let Some((start_byte, _)) = self.text[..end_byte].char_indices().next_back() {
                    self.text.drain(start_byte..end_byte);
                    self.cursor -= 1;
                    TextInputEvent::Changed
                } else {
                    TextInputEvent::None
                }
            }
            XKB_KEY_DELETE => {
                let start_byte = self.byte_index(self.cursor);
                if let Some(ch) = self.text[start_byte..].chars().next() {
                    self.text.drain(start_byte..start_byte + ch.len_utf8());
                    TextInputEvent::Changed
                } else {
                    TextInputEvent::None
                }
            }
            _ => {
                if modifiers.ctrl || modifiers.alt || modifiers.logo || utf8.is_empty() {
                    return TextInputEvent::None;
                }
                let remaining = self.max_chars.saturating_sub(self.char_len());
                if remaining == 0 {
                    return TextInputEvent::None;
                }
                let filtered: String = utf8
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(remaining)
                    .collect();
                if filtered.is_empty() {
                    return TextInputEvent::None;
                }
                let inserted_chars = filtered.chars().count();
                let byte_idx = self.byte_index(self.cursor);
                self.text.insert_str(byte_idx, &filtered);
                self.cursor += inserted_chars;
                TextInputEvent::Changed
            }
        }
    }

    fn delete_word_before_cursor(&mut self) -> TextInputEvent {
        if self.cursor == 0 {
            return TextInputEvent::None;
        }
        let end_byte = self.byte_index(self.cursor);
        let before = &self.text[..end_byte];
        let mut new_end_byte = end_byte;
        let mut iter = before.char_indices().rev().peekable();

        while let Some(&(idx, ch)) = iter.peek() {
            if ch.is_whitespace() {
                new_end_byte = idx;
                iter.next();
            } else {
                break;
            }
        }

        while let Some(&(idx, ch)) = iter.peek() {
            if !ch.is_whitespace() {
                new_end_byte = idx;
                iter.next();
            } else {
                break;
            }
        }

        if new_end_byte < end_byte {
            let removed_chars = self.text[new_end_byte..end_byte].chars().count();
            self.text.drain(new_end_byte..end_byte);
            self.cursor -= removed_chars;
            TextInputEvent::Changed
        } else {
            TextInputEvent::None
        }
    }

    fn char_len(&self) -> usize {
        self.text.chars().count()
    }

    fn byte_index(&self, char_idx: usize) -> usize {
        self.text
            .char_indices()
            .nth(char_idx)
            .map_or(self.text.len(), |(idx, _)| idx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NO_MODS: KeyModifiers =
        KeyModifiers { ctrl: false, alt: false, shift: false, logo: false };
    const CTRL: KeyModifiers = KeyModifiers { ctrl: true, alt: false, shift: false, logo: false };

    #[test]
    fn handles_utf8_insert_delete_cursor_and_ctrl_shortcuts() {
        let mut input = TextInput::default();
        assert!(input.is_empty());
        assert_eq!(input.cursor(), 0);
        assert_eq!(input.split_at_cursor(), ("", ""));

        // Multi-byte UTF-8 insertion and cursor tracking.
        assert_eq!(input.handle_key(0x0061, "a", NO_MODS), TextInputEvent::Changed);
        assert_eq!(input.handle_key(0x00e9, "é", NO_MODS), TextInputEvent::Changed);
        assert_eq!(input.handle_key(0x1f680, "🚀", NO_MODS), TextInputEvent::Changed);
        assert_eq!(input.text(), "aé🚀");
        assert_eq!(input.cursor(), 3);
        assert_eq!(input.split_at_cursor(), ("aé🚀", ""));

        // Left / Right / Home / End / Ctrl+A / Ctrl+E.
        assert_eq!(input.handle_key(XKB_KEY_LEFT, "", NO_MODS), TextInputEvent::CursorMoved);
        assert_eq!(input.cursor(), 2);
        assert_eq!(input.split_at_cursor(), ("aé", "🚀"));

        // Insert in the middle at a multi-byte boundary.
        assert_eq!(input.handle_key(0x0020, " ", NO_MODS), TextInputEvent::Changed);
        assert_eq!(input.text(), "aé 🚀");
        assert_eq!(input.cursor(), 3);
        assert_eq!(input.split_at_cursor(), ("aé ", "🚀"));

        // Delete removes char at cursor ('🚀'), BackSpace removes char before cursor (' ').
        assert_eq!(input.handle_key(XKB_KEY_DELETE, "", NO_MODS), TextInputEvent::Changed);
        assert_eq!(input.text(), "aé ");
        assert_eq!(input.handle_key(XKB_KEY_DELETE, "", NO_MODS), TextInputEvent::None);
        assert_eq!(input.handle_key(XKB_KEY_BACKSPACE, "", NO_MODS), TextInputEvent::Changed);
        assert_eq!(input.text(), "aé");
        assert_eq!(input.cursor(), 2);

        // Ctrl+A / Home / Ctrl+E / End.
        assert_eq!(input.handle_key(0x0061, "\x01", CTRL), TextInputEvent::CursorMoved);
        assert_eq!(input.cursor(), 0);
        assert_eq!(input.handle_key(XKB_KEY_HOME, "", NO_MODS), TextInputEvent::None);
        assert_eq!(input.handle_key(0x0045, "\x05", CTRL), TextInputEvent::CursorMoved);
        assert_eq!(input.cursor(), 2);
        assert_eq!(input.handle_key(XKB_KEY_END, "", NO_MODS), TextInputEvent::None);
        assert_eq!(input.handle_key(XKB_KEY_HOME, "", NO_MODS), TextInputEvent::CursorMoved);
        assert_eq!(input.cursor(), 0);
        assert_eq!(input.handle_key(XKB_KEY_LEFT, "", NO_MODS), TextInputEvent::None);
        assert_eq!(input.handle_key(XKB_KEY_BACKSPACE, "", NO_MODS), TextInputEvent::None);
        assert_eq!(input.handle_key(XKB_KEY_RIGHT, "", NO_MODS), TextInputEvent::CursorMoved);
        assert_eq!(input.cursor(), 1);
        assert_eq!(input.handle_key(XKB_KEY_END, "", NO_MODS), TextInputEvent::CursorMoved);
        assert_eq!(input.cursor(), 2);
        assert_eq!(input.handle_key(XKB_KEY_RIGHT, "", NO_MODS), TextInputEvent::None);

        // Ctrl+W deletes trailing whitespace and preceding word before cursor.
        input.set_text("hello café  world");
        assert_eq!(input.cursor(), 17);
        assert_eq!(input.handle_key(0x0077, "\x17", CTRL), TextInputEvent::Changed);
        assert_eq!(input.text(), "hello café  ");
        assert_eq!(input.handle_key(0x0057, "\x17", CTRL), TextInputEvent::Changed);
        assert_eq!(input.text(), "hello ");
        assert_eq!(input.handle_key(0x0077, "\x17", CTRL), TextInputEvent::Changed);
        assert_eq!(input.text(), "");
        assert_eq!(input.cursor(), 0);
        assert_eq!(input.handle_key(0x0077, "\x17", CTRL), TextInputEvent::None);

        // Ctrl+U clears non-empty text, returns None when already empty.
        input.set_text("abc def");
        assert_eq!(input.handle_key(0x0075, "\x15", CTRL), TextInputEvent::Changed);
        assert!(input.is_empty());
        assert_eq!(input.cursor(), 0);
        assert_eq!(input.handle_key(0x0055, "\x15", CTRL), TextInputEvent::None);

        // Max char clamping (new(0) clamps to 1, set_text truncates).
        let mut bounded = TextInput::new(0);
        bounded.set_text("éx");
        assert_eq!(bounded.text(), "é");
        assert_eq!(bounded.cursor(), 1);
        assert_eq!(bounded.handle_key(0x0061, "a", NO_MODS), TextInputEvent::None);
    }

    #[test]
    fn suppresses_text_insertion_when_ctrl_alt_or_logo_active() {
        let mut input = TextInput::default();
        let alt = KeyModifiers { alt: true, ..NO_MODS };
        let logo = KeyModifiers { logo: true, ..NO_MODS };
        let shift = KeyModifiers { shift: true, ..NO_MODS };

        assert_eq!(input.handle_key(0x0063, "c", CTRL), TextInputEvent::None);
        assert_eq!(input.handle_key(0x0078, "x", alt), TextInputEvent::None);
        assert_eq!(input.handle_key(0x0020, " ", logo), TextInputEvent::None);
        assert_eq!(input.handle_key(0xff09, "\t", NO_MODS), TextInputEvent::None);
        assert_eq!(input.handle_key(0x0000, "", NO_MODS), TextInputEvent::None);
        assert!(input.is_empty());

        // Shift still permits normal character insertion.
        assert_eq!(input.handle_key(0x0041, "A", shift), TextInputEvent::Changed);
        assert_eq!(input.text(), "A");
    }
}
