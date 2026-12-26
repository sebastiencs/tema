use std::{os::fd::OwnedFd, sync::mpsc::TryRecvError, time::Instant};

#[cfg(test)]
use std::sync::mpsc;

use crate::{
    pam::{AuthResult, PamEvent, PamPromptKind, PamSession},
    ui::{PasswordEvent, PasswordInput},
};

#[cfg(test)]
use crate::pam::PamReply;

/// Maximum delta time (in seconds) applied per shake animation step.
pub const MAX_ANIM_DT_SECS: f32 = 0.05;
const FALLBACK_AUTH_ERROR: &str = "Authentication failed";
const XKB_KEY_ESCAPE: u32 = 0xff1b;

/// High-level action requested by [`LockAuthController`] after processing an event.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LockAuthOutcome {
    None,
    Redraw,
    UnlockNow,
}

/// Encapsulates lockscreen password input, PAM session polling, shake timing, and unlock gating.
pub struct LockAuthController {
    pam_service: String,
    username: String,
    password: PasswordInput,
    session_locked: bool,
    pending_unlock: bool,
    session: Option<PamSession>,
    awaiting_prompt: bool,
    prompt_text: Option<String>,
    last_anim_tick: Instant,
}

impl LockAuthController {
    /// Creates a new [`LockAuthController`] for the given PAM service and username.
    pub fn new(pam_service: String, username: String) -> Self {
        Self {
            pam_service,
            username,
            password: PasswordInput::new(),
            session_locked: false,
            pending_unlock: false,
            session: None,
            awaiting_prompt: false,
            prompt_text: None,
            last_anim_tick: Instant::now(),
        }
    }

    /// Returns a read-only view of the underlying password input state.
    pub fn password(&self) -> &PasswordInput {
        &self.password
    }

    /// Returns the active PAM prompt placeholder text, if any.
    pub fn prompt_placeholder(&self) -> Option<&str> {
        self.prompt_text.as_deref()
    }

    /// Returns whether an interactive PAM prompt is awaiting a user response.
    pub fn is_awaiting_prompt_response(&self) -> bool {
        self.awaiting_prompt
    }

    /// Cancels and drops any active interactive PAM session, resetting prompt UI state.
    pub fn cancel_active_session(&mut self) -> LockAuthOutcome {
        let Some(session) = self.session.take() else {
            return LockAuthOutcome::None;
        };
        session.cancel();
        drop(session);
        self.awaiting_prompt = false;
        self.prompt_text = None;
        self.password.clear();
        self.password.set_submitting(false);
        self.password.set_echo_visible(false);
        self.password.set_allow_empty_submit(false);
        self.password.set_info_message(None);
        self.password.set_error_message(None);
        LockAuthOutcome::Redraw
    }

    /// Returns whether the compositor has confirmed `ext-session-lock-v1` lock state.
    pub fn is_session_locked(&self) -> bool {
        self.session_locked
    }

    /// Returns whether the error shake animation is still active.
    pub fn is_animating(&self) -> bool {
        self.password.is_animating()
    }

    /// Marks the session as locked; returns `UnlockNow` if auth already succeeded before lock confirmation.
    pub fn on_session_locked(&mut self) -> LockAuthOutcome {
        self.session_locked = true;
        if self.pending_unlock {
            LockAuthOutcome::UnlockNow
        } else {
            LockAuthOutcome::None
        }
    }

    /// Handles a Wayland key event, canceling on `Escape` or starting/responding to a PAM session on submit.
    pub fn handle_key(
        &mut self,
        keysym: u32,
        utf8: &str,
        pressed: bool,
        wakeup_fd: Option<&OwnedFd>,
    ) -> LockAuthOutcome {
        if pressed && keysym == XKB_KEY_ESCAPE && self.session.is_some() {
            return self.cancel_active_session();
        }
        match self.password.handle_key(keysym, utf8, pressed) {
            PasswordEvent::Changed | PasswordEvent::Cleared => LockAuthOutcome::Redraw,
            PasswordEvent::Submit => {
                let pw = self.password.take_password();
                if self.session.is_some() && self.awaiting_prompt {
                    if let Some(session) = self.session.as_ref() {
                        let _ = session.respond(pw);
                    }
                    self.awaiting_prompt = false;
                    self.prompt_text = None;
                } else {
                    let wakeup = wakeup_fd.and_then(|fd| fd.try_clone().ok());
                    self.awaiting_prompt = false;
                    self.prompt_text = None;
                    self.session = Some(PamSession::start(
                        self.pam_service.clone(),
                        self.username.clone(),
                        Some(pw),
                        wakeup,
                    ));
                }
                LockAuthOutcome::Redraw
            }
            PasswordEvent::None => LockAuthOutcome::None,
        }
    }

    /// Polls any in-flight PAM session events without blocking.
    pub fn poll_auth(&mut self, now: Instant) -> LockAuthOutcome {
        if self.session.is_none() {
            return LockAuthOutcome::None;
        }

        let mut redraw = false;
        loop {
            let Some(session) = self.session.as_ref() else {
                break;
            };
            match session.try_recv() {
                Ok(PamEvent::Info(msg)) => {
                    self.password.set_error_message(None);
                    self.password.set_info_message(Some(msg));
                    redraw = true;
                }
                Ok(PamEvent::Error(msg)) => {
                    self.password.set_error_message(Some(msg));
                    redraw = true;
                }
                Ok(PamEvent::Prompt { kind, message }) => {
                    self.awaiting_prompt = true;
                    self.prompt_text = (!message.trim().is_empty()).then_some(message);
                    self.password.set_submitting(false);
                    self.password
                        .set_echo_visible(kind == PamPromptKind::Visible);
                    self.password.set_allow_empty_submit(true);
                    redraw = true;
                }
                Ok(PamEvent::Finished(AuthResult::Authenticated)) => {
                    self.session = None;
                    self.awaiting_prompt = false;
                    self.prompt_text = None;
                    if self.session_locked {
                        return LockAuthOutcome::UnlockNow;
                    }
                    self.pending_unlock = true;
                    return if redraw { LockAuthOutcome::Redraw } else { LockAuthOutcome::None };
                }
                Ok(PamEvent::Finished(AuthResult::Failed(msg))) => {
                    let normalized =
                        if msg.trim().is_empty() { FALLBACK_AUTH_ERROR.to_string() } else { msg };
                    return self.record_auth_failure(now, normalized);
                }
                Err(TryRecvError::Disconnected) => {
                    return self.record_auth_failure(now, FALLBACK_AUTH_ERROR.to_string());
                }
                Err(TryRecvError::Empty) => break,
            }
        }

        if redraw {
            LockAuthOutcome::Redraw
        } else {
            LockAuthOutcome::None
        }
    }

    fn record_auth_failure(&mut self, now: Instant, message: String) -> LockAuthOutcome {
        self.session = None;
        self.awaiting_prompt = false;
        self.prompt_text = None;
        self.password.set_info_message(None);
        self.password.set_echo_visible(false);
        self.password.set_allow_empty_submit(false);
        self.password.trigger_error(message);
        self.last_anim_tick = now;
        LockAuthOutcome::Redraw
    }

    /// Steps the shake animation when a frame callback arrived or no frame is pending.
    pub fn step_animation(&mut self, now: Instant, can_step: bool) -> bool {
        if !self.password.is_animating() {
            self.last_anim_tick = now;
            return false;
        }
        if !can_step {
            return false;
        }
        let dt = now
            .saturating_duration_since(self.last_anim_tick)
            .as_secs_f32()
            .min(MAX_ANIM_DT_SECS);
        self.last_anim_tick = now;
        dt > 0.0 && self.password.step_animation(dt)
    }

    /// Injects custom PAM event/reply channels for deterministic unit testing.
    #[cfg(test)]
    fn attach_session_for_test(
        &mut self,
        event_rx: mpsc::Receiver<PamEvent>,
        reply_tx: mpsc::Sender<PamReply>,
    ) {
        self.session = Some(PamSession::from_channels_for_test(event_rx, reply_tx));
        self.awaiting_prompt = false;
        self.prompt_text = None;
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn lock_auth_unlocks_immediately_when_already_locked() {
        let mut controller = LockAuthController::new("login".into(), "alice".into());
        assert!(!controller.is_session_locked());
        assert_eq!(controller.on_session_locked(), LockAuthOutcome::None);
        assert!(controller.is_session_locked());

        let (event_tx, event_rx) = mpsc::channel();
        let (reply_tx, _reply_rx) = mpsc::channel();
        controller.attach_session_for_test(event_rx, reply_tx);
        assert_eq!(controller.poll_auth(Instant::now()), LockAuthOutcome::None);

        event_tx
            .send(PamEvent::Finished(AuthResult::Authenticated))
            .unwrap();
        assert_eq!(controller.poll_auth(Instant::now()), LockAuthOutcome::UnlockNow);
        // Session is cleared once consumed.
        assert_eq!(controller.poll_auth(Instant::now()), LockAuthOutcome::None);
    }

    #[test]
    fn lock_auth_defers_unlock_until_session_locked_arrives() {
        let mut controller = LockAuthController::new("login".into(), "alice".into());
        let (event_tx, event_rx) = mpsc::channel();
        let (reply_tx, _reply_rx) = mpsc::channel();
        controller.attach_session_for_test(event_rx, reply_tx);

        event_tx
            .send(PamEvent::Finished(AuthResult::Authenticated))
            .unwrap();
        assert_eq!(controller.poll_auth(Instant::now()), LockAuthOutcome::None);
        assert!(!controller.is_session_locked());

        assert_eq!(controller.on_session_locked(), LockAuthOutcome::UnlockNow);
        assert!(controller.is_session_locked());
    }

    #[test]
    fn lock_auth_normalizes_empty_error_and_disconnect_to_fallback_message() {
        let mut controller = LockAuthController::new("login".into(), "alice".into());
        let t0 = Instant::now();

        // Whitespace-only error falls back to FALLBACK_AUTH_ERROR.
        let (event_tx, event_rx) = mpsc::channel();
        let (reply_tx, _reply_rx) = mpsc::channel();
        controller.attach_session_for_test(event_rx, reply_tx);
        event_tx
            .send(PamEvent::Finished(AuthResult::Failed("  \t\n ".into())))
            .unwrap();
        assert_eq!(controller.poll_auth(t0), LockAuthOutcome::Redraw);
        assert_eq!(controller.password().error_message(), Some(FALLBACK_AUTH_ERROR));
        assert!(controller.is_animating());

        // Non-empty error message is preserved verbatim.
        let (event_tx, event_rx) = mpsc::channel();
        let (reply_tx, _reply_rx) = mpsc::channel();
        controller.attach_session_for_test(event_rx, reply_tx);
        event_tx
            .send(PamEvent::Finished(AuthResult::Failed("Incorrect password".into())))
            .unwrap();
        assert_eq!(controller.poll_auth(t0), LockAuthOutcome::Redraw);
        assert_eq!(controller.password().error_message(), Some("Incorrect password"));

        // Disconnected worker falls back to FALLBACK_AUTH_ERROR.
        let (event_tx, event_rx) = mpsc::channel();
        let (reply_tx, _reply_rx) = mpsc::channel();
        drop(event_tx);
        controller.attach_session_for_test(event_rx, reply_tx);
        assert_eq!(controller.poll_auth(t0), LockAuthOutcome::Redraw);
        assert_eq!(controller.password().error_message(), Some(FALLBACK_AUTH_ERROR));
        assert!(controller.is_animating());
    }

    #[test]
    fn lock_auth_steps_shake_animation_only_when_allowed() {
        let mut controller = LockAuthController::new("login".into(), "alice".into());
        let mut now = Instant::now();
        assert!(!controller.is_animating());
        assert!(!controller.step_animation(now, true));

        let (event_tx, event_rx) = mpsc::channel();
        let (reply_tx, _reply_rx) = mpsc::channel();
        controller.attach_session_for_test(event_rx, reply_tx);
        event_tx
            .send(PamEvent::Finished(AuthResult::Failed("bad".into())))
            .unwrap();
        assert_eq!(controller.poll_auth(now), LockAuthOutcome::Redraw);
        assert!(controller.is_animating());
        let initial_offset = controller.password().shake_offset_px(1.0);

        // Stepping is suppressed while can_step is false, without advancing last_anim_tick.
        now += Duration::from_millis(16);
        assert!(!controller.step_animation(now, false));
        assert_eq!(controller.password().shake_offset_px(1.0), initial_offset);

        // Stepping succeeds once allowed and advances the spring.
        assert!(controller.step_animation(now, true));
        assert_ne!(controller.password().shake_offset_px(1.0), initial_offset);

        // Zero-duration step does not advance.
        assert!(!controller.step_animation(now, true));

        // Stepping until settled stops the animation.
        for _ in 0..200 {
            if !controller.is_animating() {
                break;
            }
            now += Duration::from_millis(16);
            let _ = controller.step_animation(now, true);
        }
        assert!(!controller.is_animating());
        now += Duration::from_millis(16);
        assert!(!controller.step_animation(now, true));
    }

    #[test]
    fn lock_auth_handles_info_visible_prompt_and_response_roundtrip() {
        let mut controller = LockAuthController::new("login".into(), "alice".into());
        assert_eq!(controller.on_session_locked(), LockAuthOutcome::None);
        assert_eq!(controller.prompt_placeholder(), None);
        assert!(!controller.is_awaiting_prompt_response());

        let (event_tx, event_rx) = mpsc::channel();
        let (reply_tx, reply_rx) = mpsc::channel();
        controller.attach_session_for_test(event_rx, reply_tx);

        // Error followed by Info clears stale error and sets info banner.
        event_tx
            .send(PamEvent::Error("Stale error".into()))
            .unwrap();
        event_tx
            .send(PamEvent::Info("Touch security key".into()))
            .unwrap();
        event_tx
            .send(PamEvent::Prompt { kind: PamPromptKind::Visible, message: "OTP: ".into() })
            .unwrap();

        let now = Instant::now();
        assert_eq!(controller.poll_auth(now), LockAuthOutcome::Redraw);
        assert_eq!(controller.password().error_message(), None);
        assert_eq!(controller.password().info_message(), Some("Touch security key"));
        assert!(controller.is_awaiting_prompt_response());
        assert_eq!(controller.prompt_placeholder(), Some("OTP: "));
        assert!(!controller.password().is_submitting());
        assert!(controller.password().is_echo_visible());
        assert!(controller.password().allow_empty_submit());

        // Type visible OTP digits and submit.
        assert_eq!(controller.handle_key(0x0034, "4", true, None), LockAuthOutcome::Redraw);
        assert_eq!(controller.handle_key(0x0032, "2", true, None), LockAuthOutcome::Redraw);
        assert_eq!(controller.password().display_text(), "42");
        assert_eq!(controller.handle_key(0xff0d, "\r", true, None), LockAuthOutcome::Redraw);
        assert!(!controller.is_awaiting_prompt_response());
        assert_eq!(controller.prompt_placeholder(), None);
        assert!(controller.password().is_submitting());
        assert!(matches!(reply_rx.try_recv(), Ok(PamReply::Response(ref s)) if s == "42"));

        // Follow-up secret prompt with blank message resets echo_visible and allows empty submit.
        event_tx
            .send(PamEvent::Prompt { kind: PamPromptKind::Secret, message: "   ".into() })
            .unwrap();
        assert_eq!(controller.poll_auth(now), LockAuthOutcome::Redraw);
        assert!(controller.is_awaiting_prompt_response());
        assert_eq!(controller.prompt_placeholder(), None);
        assert!(!controller.password().is_echo_visible());
        assert!(controller.password().allow_empty_submit());
        assert!(!controller.password().is_submitting());

        assert_eq!(controller.handle_key(0xff0d, "\r", true, None), LockAuthOutcome::Redraw);
        assert!(matches!(reply_rx.try_recv(), Ok(PamReply::Response(ref s)) if s.is_empty()));

        event_tx
            .send(PamEvent::Finished(AuthResult::Authenticated))
            .unwrap();
        assert_eq!(controller.poll_auth(now), LockAuthOutcome::UnlockNow);
    }

    #[test]
    fn lock_auth_escape_cancels_active_session_and_resets_echo_mode() {
        let mut controller = LockAuthController::new("login".into(), "alice".into());
        assert_eq!(controller.cancel_active_session(), LockAuthOutcome::None);

        let (event_tx, event_rx) = mpsc::channel();
        let (reply_tx, reply_rx) = mpsc::channel();
        controller.attach_session_for_test(event_rx, reply_tx);

        event_tx
            .send(PamEvent::Info("Insert hardware token".into()))
            .unwrap();
        event_tx.send(PamEvent::Error("Try again".into())).unwrap();
        event_tx
            .send(PamEvent::Prompt { kind: PamPromptKind::Visible, message: "PIN: ".into() })
            .unwrap();
        assert_eq!(controller.poll_auth(Instant::now()), LockAuthOutcome::Redraw);

        assert_eq!(controller.handle_key(0x0031, "1", true, None), LockAuthOutcome::Redraw);
        assert!(controller.password().is_echo_visible());
        assert!(controller.password().allow_empty_submit());
        assert!(controller.is_awaiting_prompt_response());
        assert_eq!(controller.prompt_placeholder(), Some("PIN: "));

        // Key release does not cancel; Escape press cancels and resets all prompt/banner state.
        assert_eq!(
            controller.handle_key(XKB_KEY_ESCAPE, "\x1b", false, None),
            LockAuthOutcome::None
        );
        assert_eq!(
            controller.handle_key(XKB_KEY_ESCAPE, "\x1b", true, None),
            LockAuthOutcome::Redraw
        );
        assert!(matches!(reply_rx.try_recv(), Ok(PamReply::Cancel)));
        assert!(!controller.is_awaiting_prompt_response());
        assert_eq!(controller.prompt_placeholder(), None);
        assert!(controller.password().is_empty());
        assert!(!controller.password().is_submitting());
        assert!(!controller.password().is_echo_visible());
        assert!(!controller.password().allow_empty_submit());
        assert_eq!(controller.password().info_message(), None);
        assert_eq!(controller.password().error_message(), None);
        assert_eq!(controller.poll_auth(Instant::now()), LockAuthOutcome::None);
    }
}
