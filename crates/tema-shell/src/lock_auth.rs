use std::{
    os::fd::OwnedFd,
    sync::mpsc::{self, TryRecvError},
    time::Instant,
};

use crate::{
    pam::{self, AuthResult},
    ui::{PasswordEvent, PasswordInput},
};

/// Maximum delta time (in seconds) applied per shake animation step.
pub const MAX_ANIM_DT_SECS: f32 = 0.05;
const FALLBACK_AUTH_ERROR: &str = "Authentication failed";

/// High-level action requested by [`LockAuthController`] after processing an event.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LockAuthOutcome {
    None,
    Redraw,
    UnlockNow,
}

/// Encapsulates lockscreen password input, PAM worker polling, shake timing, and unlock gating.
pub struct LockAuthController {
    pam_service: String,
    username: String,
    password: PasswordInput,
    session_locked: bool,
    pending_unlock: bool,
    auth_rx: Option<mpsc::Receiver<AuthResult>>,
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
            auth_rx: None,
            last_anim_tick: Instant::now(),
        }
    }

    /// Returns a read-only view of the underlying password input state.
    pub fn password(&self) -> &PasswordInput {
        &self.password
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

    /// Handles a Wayland key event, cloning `wakeup_fd` and spawning the PAM worker only on `PasswordEvent::Submit`.
    pub fn handle_key(
        &mut self,
        keysym: u32,
        utf8: &str,
        pressed: bool,
        wakeup_fd: Option<&OwnedFd>,
    ) -> LockAuthOutcome {
        match self.password.handle_key(keysym, utf8, pressed) {
            PasswordEvent::Changed | PasswordEvent::Cleared => LockAuthOutcome::Redraw,
            PasswordEvent::Submit => {
                let pw = self.password.take_password();
                let wakeup = wakeup_fd.and_then(|fd| fd.try_clone().ok());
                self.auth_rx = Some(pam::spawn_auth_worker(
                    self.pam_service.clone(),
                    self.username.clone(),
                    pw,
                    wakeup,
                ));
                LockAuthOutcome::Redraw
            }
            PasswordEvent::None => LockAuthOutcome::None,
        }
    }

    /// Polls any in-flight PAM worker result without blocking.
    pub fn poll_auth(&mut self, now: Instant) -> LockAuthOutcome {
        let Some(rx) = self.auth_rx.as_ref() else {
            return LockAuthOutcome::None;
        };

        match rx.try_recv() {
            Ok(AuthResult::Authenticated) => {
                self.auth_rx = None;
                if self.session_locked {
                    LockAuthOutcome::UnlockNow
                } else {
                    self.pending_unlock = true;
                    LockAuthOutcome::None
                }
            }
            Ok(AuthResult::Failed(msg)) => {
                let normalized =
                    if msg.trim().is_empty() { FALLBACK_AUTH_ERROR.to_string() } else { msg };
                self.record_auth_failure(now, normalized)
            }
            Err(TryRecvError::Disconnected) => {
                self.record_auth_failure(now, FALLBACK_AUTH_ERROR.to_string())
            }
            Err(TryRecvError::Empty) => LockAuthOutcome::None,
        }
    }

    fn record_auth_failure(&mut self, now: Instant, message: String) -> LockAuthOutcome {
        self.auth_rx = None;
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

    /// Injects a custom receiver for deterministic unit testing.
    #[cfg(test)]
    fn attach_receiver_for_test(&mut self, rx: mpsc::Receiver<AuthResult>) {
        self.auth_rx = Some(rx);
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

        let (tx, rx) = mpsc::channel();
        controller.attach_receiver_for_test(rx);
        assert_eq!(controller.poll_auth(Instant::now()), LockAuthOutcome::None);

        tx.send(AuthResult::Authenticated).unwrap();
        assert_eq!(controller.poll_auth(Instant::now()), LockAuthOutcome::UnlockNow);
        // Receiver is cleared once consumed.
        assert_eq!(controller.poll_auth(Instant::now()), LockAuthOutcome::None);
    }

    #[test]
    fn lock_auth_defers_unlock_until_session_locked_arrives() {
        let mut controller = LockAuthController::new("login".into(), "alice".into());
        let (tx, rx) = mpsc::channel();
        controller.attach_receiver_for_test(rx);

        tx.send(AuthResult::Authenticated).unwrap();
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
        let (tx, rx) = mpsc::channel();
        controller.attach_receiver_for_test(rx);
        tx.send(AuthResult::Failed("  \t\n ".into())).unwrap();
        assert_eq!(controller.poll_auth(t0), LockAuthOutcome::Redraw);
        assert_eq!(controller.password().error_message(), Some(FALLBACK_AUTH_ERROR));
        assert!(controller.is_animating());

        // Non-empty error message is preserved verbatim.
        let (tx, rx) = mpsc::channel();
        controller.attach_receiver_for_test(rx);
        tx.send(AuthResult::Failed("Incorrect password".into()))
            .unwrap();
        assert_eq!(controller.poll_auth(t0), LockAuthOutcome::Redraw);
        assert_eq!(controller.password().error_message(), Some("Incorrect password"));

        // Disconnected worker falls back to FALLBACK_AUTH_ERROR.
        let (tx, rx) = mpsc::channel();
        drop(tx);
        controller.attach_receiver_for_test(rx);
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

        let (tx, rx) = mpsc::channel();
        controller.attach_receiver_for_test(rx);
        tx.send(AuthResult::Failed("bad".into())).unwrap();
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
}
