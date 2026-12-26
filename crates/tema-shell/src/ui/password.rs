use std::{
    ptr,
    sync::atomic::{compiler_fence, Ordering},
};

use super::anim::SpringFloat;

const XKB_KEY_BACKSPACE: u32 = 0xff08;
const XKB_KEY_RETURN: u32 = 0xff0d;
const XKB_KEY_ESCAPE: u32 = 0xff1b;
const XKB_KEY_KP_ENTER: u32 = 0xff8d;

const MAX_PASSWORD_BYTES: usize = 256;
const MAX_MASKED_DOTS: usize = 32;

/// Outcome of feeding a key event into [`PasswordInput::handle_key`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PasswordEvent {
    Changed,
    Submit,
    Cleared,
    None,
}

/// Reusable XKB password input state with masked dots, zeroized drop, and error shake.
pub struct PasswordInput {
    buffer: String,
    shake: SpringFloat,
    error_message: Option<String>,
    submitting: bool,
    echo_visible: bool,
    allow_empty_submit: bool,
    info_message: Option<String>,
}

impl PasswordInput {
    /// Create an empty, settled [`PasswordInput`].
    pub fn new() -> Self {
        Self {
            buffer: String::new(),
            shake: SpringFloat::new(0.0, 520.0, 14.0),
            error_message: None,
            submitting: false,
            echo_visible: false,
            allow_empty_submit: false,
            info_message: None,
        }
    }

    /// Process an XKB key event (`ShellEvent::Key`) and return the resulting state change.
    pub fn handle_key(&mut self, keysym: u32, utf8: &str, pressed: bool) -> PasswordEvent {
        if !pressed || self.submitting {
            return PasswordEvent::None;
        }

        match keysym {
            XKB_KEY_BACKSPACE => {
                if self.buffer.pop().is_some() {
                    PasswordEvent::Changed
                } else {
                    PasswordEvent::None
                }
            }
            XKB_KEY_RETURN | XKB_KEY_KP_ENTER => {
                if !self.buffer.is_empty() || self.allow_empty_submit {
                    self.submitting = true;
                    self.error_message = None;
                    PasswordEvent::Submit
                } else {
                    PasswordEvent::None
                }
            }
            XKB_KEY_ESCAPE => self.clear_with_event(),
            _ if utf8 == "\x15" => self.clear_with_event(),
            _ if !utf8.is_empty() && !utf8.chars().any(char::is_control) => {
                if self.buffer.len() + utf8.len() <= MAX_PASSWORD_BYTES {
                    self.buffer.push_str(utf8);
                    self.error_message = None;
                    PasswordEvent::Changed
                } else {
                    PasswordEvent::None
                }
            }
            _ => PasswordEvent::None,
        }
    }

    fn clear_with_event(&mut self) -> PasswordEvent {
        let had_content = !self.buffer.is_empty() || self.error_message.is_some();
        self.clear();
        self.error_message = None;
        if had_content {
            PasswordEvent::Cleared
        } else {
            PasswordEvent::None
        }
    }

    /// Take the current password string, leaving the internal buffer empty.
    pub fn take_password(&mut self) -> String {
        std::mem::take(&mut self.buffer)
    }

    /// Securely zeroize and clear the buffered password bytes.
    pub fn clear(&mut self) {
        // SAFETY: `as_bytes_mut` exposes valid initialized bytes of `self.buffer`;
        // writing zeros preserves valid UTF-8 before `clear()`.
        unsafe {
            for b in self.buffer.as_bytes_mut() {
                ptr::write_volatile(b, 0);
            }
        }
        compiler_fence(Ordering::SeqCst);
        self.buffer.clear();
    }

    /// Mark whether authentication submission is currently in flight.
    pub fn set_submitting(&mut self, submitting: bool) {
        self.submitting = submitting;
    }

    /// Whether authentication submission is currently in flight.
    pub fn is_submitting(&self) -> bool {
        self.submitting
    }

    /// Clear the buffer, record `message`, and launch the underdamped error shake animation.
    pub fn trigger_error(&mut self, message: impl Into<String>) {
        self.clear();
        self.submitting = false;
        self.error_message = Some(message.into());
        self.shake = SpringFloat::new(14.0, 520.0, 14.0);
        self.shake.set_target(0.0);
    }

    /// Advance the shake animation by `dt_secs`, returning `true` if the offset changed.
    pub fn step_animation(&mut self, dt_secs: f32) -> bool {
        self.shake.step(dt_secs)
    }

    /// Whether the shake animation has not yet settled.
    pub fn is_animating(&self) -> bool {
        self.shake.is_active()
    }

    /// Current horizontal shake offset in physical pixels for the given surface `scale`.
    pub fn shake_offset_px(&self, scale: f32) -> f32 {
        self.shake.value() * scale
    }

    /// Masked bullet representation capped at 32 characters.
    pub fn masked_dots(&self) -> String {
        "•".repeat(self.buffer.chars().count().min(MAX_MASKED_DOTS))
    }

    /// Set whether `display_text` reveals plaintext (`true`) or masked dots (`false`).
    pub fn set_echo_visible(&mut self, visible: bool) {
        self.echo_visible = visible;
    }

    /// Whether `display_text` reveals plaintext.
    pub fn is_echo_visible(&self) -> bool {
        self.echo_visible
    }

    /// Set whether Return / KP_Enter emits [`PasswordEvent::Submit`] when the buffer is empty.
    pub fn set_allow_empty_submit(&mut self, allow: bool) {
        self.allow_empty_submit = allow;
    }

    /// Whether Return / KP_Enter is allowed to submit an empty buffer.
    pub fn allow_empty_submit(&self) -> bool {
        self.allow_empty_submit
    }

    /// Non-destructively set or clear the info message banner without altering buffer, submitting, or shake.
    pub fn set_info_message(&mut self, message: Option<String>) {
        self.info_message = message;
    }

    /// Current info message banner, if any.
    pub fn info_message(&self) -> Option<&str> {
        self.info_message.as_deref()
    }

    /// Returns plaintext when `echo_visible` is true, or `masked_dots()` when false.
    pub fn display_text(&self) -> String {
        if self.echo_visible {
            self.buffer.clone()
        } else {
            self.masked_dots()
        }
    }

    /// Current authentication error message, if any.
    pub fn error_message(&self) -> Option<&str> {
        self.error_message.as_deref()
    }

    /// Current plaintext buffer contents (for eye-toggle reveal or repeat-field comparison).
    pub fn as_str(&self) -> &str {
        &self.buffer
    }

    /// Set or clear the error message without clearing the buffer or triggering shake.
    pub fn set_error_message(&mut self, message: Option<String>) {
        self.error_message = message;
    }

    /// Length of the buffered password in bytes.
    pub fn len(&self) -> usize {
        self.buffer.len()
    }

    /// Whether the buffered password is empty.
    pub fn is_empty(&self) -> bool {
        self.buffer.is_empty()
    }
}

impl Default for PasswordInput {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for PasswordInput {
    fn drop(&mut self) {
        self.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_input_handles_typing_backspace_ctrl_u_escape_and_submit() {
        let mut input = PasswordInput::default();
        assert!(input.is_empty());
        assert_eq!(input.len(), 0);
        assert_eq!(input.masked_dots(), "");
        assert!(!input.is_submitting());

        // Key releases and empty/control input are ignored; Enter on empty is a no-op.
        assert_eq!(input.handle_key(0x0061, "a", false), PasswordEvent::None);
        assert_eq!(input.handle_key(XKB_KEY_RETURN, "\r", true), PasswordEvent::None);
        assert_eq!(input.handle_key(XKB_KEY_BACKSPACE, "", true), PasswordEvent::None);
        assert_eq!(input.handle_key(XKB_KEY_ESCAPE, "\x1b", true), PasswordEvent::None);
        assert_eq!(input.handle_key(0x0075, "\x15", true), PasswordEvent::None);
        assert_eq!(input.handle_key(0xff52, "", true), PasswordEvent::None);

        // Typing ASCII and multi-byte UTF-8 updates dots and clears prior errors.
        assert_eq!(input.handle_key(0x0061, "a", true), PasswordEvent::Changed);
        assert_eq!(input.handle_key(0x00e9, "é", true), PasswordEvent::Changed);
        assert_eq!(input.handle_key(0x0062, "b", true), PasswordEvent::Changed);
        assert_eq!(input.len(), 4);
        assert!(!input.is_empty());
        assert_eq!(input.masked_dots(), "•••");

        // Backspace pops a full character (not a single UTF-8 byte).
        assert_eq!(input.handle_key(XKB_KEY_BACKSPACE, "", true), PasswordEvent::Changed);
        assert_eq!(input.masked_dots(), "••");
        assert_eq!(input.handle_key(XKB_KEY_BACKSPACE, "", true), PasswordEvent::Changed);
        assert_eq!(input.len(), 1);
        assert_eq!(input.masked_dots(), "•");

        // Ctrl+U clears the buffer.
        assert_eq!(input.handle_key(0x0075, "\x15", true), PasswordEvent::Cleared);
        assert!(input.is_empty());
        assert_eq!(input.masked_dots(), "");

        // Escape clears the buffer and error message.
        assert_eq!(input.handle_key(0x0078, "x", true), PasswordEvent::Changed);
        assert_eq!(input.handle_key(XKB_KEY_ESCAPE, "\x1b", true), PasswordEvent::Cleared);
        assert!(input.is_empty());

        // Escape also clears a lingering error message even if the buffer is empty.
        input.trigger_error("Authentication failed");
        assert_eq!(input.error_message(), Some("Authentication failed"));
        assert_eq!(input.handle_key(XKB_KEY_ESCAPE, "\x1b", true), PasswordEvent::Cleared);
        assert_eq!(input.error_message(), None);

        // Masked dots cap at 32 characters while buffer accepts up to 256 bytes.
        for _ in 0..40 {
            assert_eq!(input.handle_key(0x007a, "z", true), PasswordEvent::Changed);
        }
        assert_eq!(input.len(), 40);
        assert_eq!(input.masked_dots().chars().count(), 32);

        // Submit sets submitting=true, blocks further edits until cleared/reset, and yields password.
        assert_eq!(input.handle_key(XKB_KEY_KP_ENTER, "\r", true), PasswordEvent::Submit);
        assert!(input.is_submitting());
        assert_eq!(input.handle_key(0x0061, "a", true), PasswordEvent::None);
        assert_eq!(input.handle_key(XKB_KEY_BACKSPACE, "", true), PasswordEvent::None);
        assert_eq!(input.take_password(), "z".repeat(40));
        assert!(input.is_empty());

        input.set_submitting(false);
        for _ in 0..256 {
            assert_eq!(input.handle_key(0x0061, "a", true), PasswordEvent::Changed);
        }
        assert_eq!(input.len(), 256);
        assert_eq!(input.handle_key(0x0062, "b", true), PasswordEvent::None);
    }

    #[test]
    fn password_input_error_triggers_shake_animation_and_settles() {
        let mut input = PasswordInput::new();
        assert_eq!(input.handle_key(0x0070, "p", true), PasswordEvent::Changed);
        assert_eq!(input.handle_key(XKB_KEY_RETURN, "\r", true), PasswordEvent::Submit);
        assert!(input.is_submitting());
        assert!(!input.is_animating());
        assert_eq!(input.shake_offset_px(2.0), 0.0);

        input.trigger_error("Incorrect password");
        assert!(input.is_empty());
        assert!(!input.is_submitting());
        assert_eq!(input.error_message(), Some("Incorrect password"));
        assert!(input.is_animating());
        assert_eq!(input.shake_offset_px(2.0), 28.0);

        let mut saw_negative_overshoot = false;
        for _ in 0..200 {
            if !input.is_animating() {
                break;
            }
            let _ = input.step_animation(0.016);
            if input.shake_offset_px(1.0) < 0.0 {
                saw_negative_overshoot = true;
            }
        }

        assert!(saw_negative_overshoot, "expected underdamped spring to overshoot below 0");
        assert!(!input.is_animating());
        assert_eq!(input.shake_offset_px(2.0), 0.0);
        assert!(!input.step_animation(0.016));

        // Typing a new character clears the error message.
        assert_eq!(input.handle_key(0x0061, "a", true), PasswordEvent::Changed);
        assert_eq!(input.error_message(), None);
    }

    #[test]
    fn password_input_echo_visible_returns_plaintext_and_masked_returns_dots() {
        let mut input = PasswordInput::new();
        assert!(!input.is_echo_visible());
        assert_eq!(input.display_text(), "");

        assert_eq!(input.handle_key(0x0061, "a", true), PasswordEvent::Changed);
        assert_eq!(input.handle_key(0x00e9, "é", true), PasswordEvent::Changed);
        assert_eq!(input.display_text(), "••");

        input.set_echo_visible(true);
        assert!(input.is_echo_visible());
        assert_eq!(input.display_text(), "aé");

        input.set_echo_visible(false);
        assert!(!input.is_echo_visible());
        assert_eq!(input.display_text(), "••");
    }

    #[test]
    fn password_input_allow_empty_submit_emits_submit_when_empty() {
        let mut input = PasswordInput::new();
        assert!(!input.allow_empty_submit());
        assert_eq!(input.handle_key(XKB_KEY_RETURN, "\r", true), PasswordEvent::None);
        assert!(!input.is_submitting());

        input.set_allow_empty_submit(true);
        assert!(input.allow_empty_submit());
        input.set_error_message(Some("Previous error".to_string()));

        assert_eq!(input.handle_key(XKB_KEY_RETURN, "\r", true), PasswordEvent::Submit);
        assert!(input.is_submitting());
        assert_eq!(input.error_message(), None);
        assert_eq!(input.take_password(), "");

        input.set_submitting(false);
        assert_eq!(input.handle_key(XKB_KEY_KP_ENTER, "\r", true), PasswordEvent::Submit);
        assert!(input.is_submitting());
        assert_eq!(input.take_password(), "");

        // Error and clear preserve allow_empty_submit.
        input.trigger_error("Failed");
        assert!(input.allow_empty_submit());
        assert_eq!(input.handle_key(XKB_KEY_ESCAPE, "\x1b", true), PasswordEvent::Cleared);
        assert!(input.allow_empty_submit());
    }

    #[test]
    fn password_input_info_message_preserves_partially_typed_buffer() {
        let mut input = PasswordInput::new();
        assert_eq!(input.info_message(), None);

        assert_eq!(input.handle_key(0x0061, "a", true), PasswordEvent::Changed);
        assert_eq!(input.handle_key(0x0062, "b", true), PasswordEvent::Changed);
        input.set_echo_visible(true);
        input.set_allow_empty_submit(true);

        input.set_info_message(Some("Touch your security key".to_string()));
        assert_eq!(input.info_message(), Some("Touch your security key"));
        assert_eq!(input.as_str(), "ab");
        assert!(!input.is_submitting());
        assert!(!input.is_animating());

        input.set_info_message(None);
        assert_eq!(input.info_message(), None);
        assert_eq!(input.as_str(), "ab");

        // Error and clear leave info_message, echo_visible, and allow_empty_submit untouched.
        input.set_info_message(Some("Waiting for fingerprint".to_string()));
        input.trigger_error("Try again");
        assert_eq!(input.info_message(), Some("Waiting for fingerprint"));
        assert!(input.is_echo_visible());
        assert!(input.allow_empty_submit());

        assert_eq!(input.handle_key(XKB_KEY_ESCAPE, "\x1b", true), PasswordEvent::Cleared);
        assert_eq!(input.info_message(), Some("Waiting for fingerprint"));
        assert!(input.is_echo_visible());
        assert!(input.allow_empty_submit());
    }
}
