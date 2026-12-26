use std::{
    f32::consts::PI,
    time::{Duration, Instant},
};

use crate::{
    config::{AnimationStyle, Rgba},
    ui::layout::LayoutOutput,
};

/// Cubic-Bezier timing function from `(0, 0)` to `(1, 1)`.
#[derive(Clone, Copy, Debug)]
pub struct CubicBezier {
    pub x1: f32,
    pub y1: f32,
    pub x2: f32,
    pub y2: f32,
}

impl CubicBezier {
    /// Matches StatsPill / WorkspacePreview easing curve.
    pub const EASE_OUT_EXPO: Self = Self { x1: 0.16, y1: 1.0, x2: 0.3, y2: 1.0 };
    pub const EASE_OUT_CUBIC: Self = Self { x1: 0.33, y1: 1.0, x2: 0.68, y2: 1.0 };

    #[inline]
    fn sample_axis(p1: f32, p2: f32, u: f32) -> f32 {
        let c = 3.0 * p1;
        let b = 3.0 * (p2 - p1) - c;
        let a = 1.0 - c - b;
        ((a * u + b) * u + c) * u
    }

    #[inline]
    fn sample_axis_derivative(p1: f32, p2: f32, u: f32) -> f32 {
        let c = 3.0 * p1;
        let b = 3.0 * (p2 - p1) - c;
        let a = 1.0 - c - b;
        (3.0 * a * u + 2.0 * b) * u + c
    }

    /// Evaluate the curve at normalized time `t` (clamped to `[0.0, 1.0]`).
    pub fn sample(&self, t: f32) -> f32 {
        if !t.is_finite() {
            return if t.is_infinite() && t.is_sign_positive() { 1.0 } else { 0.0 };
        }
        let t = t.clamp(0.0, 1.0);
        if t == 0.0 {
            return 0.0;
        }
        if t == 1.0 {
            return 1.0;
        }

        let mut lo = 0.0_f32;
        let mut hi = 1.0_f32;
        let mut u = t;

        for _ in 0..16 {
            let err = Self::sample_axis(self.x1, self.x2, u) - t;
            if err.abs() < 1e-6 || (hi - lo) < 1e-6 {
                break;
            }
            if err < 0.0 {
                lo = u;
            } else {
                hi = u;
            }

            let dx = Self::sample_axis_derivative(self.x1, self.x2, u);
            let next_u = if dx.abs() >= 1e-6 { u - err / dx } else { f32::NAN };
            if next_u > lo && next_u < hi {
                u = next_u;
            } else {
                u = 0.5 * (lo + hi);
            }
        }

        Self::sample_axis(self.y1, self.y2, u)
    }
}

/// Time-based scalar interpolator paced by external frame timestamps.
#[derive(Clone, Copy, Debug)]
pub struct AnimFloat {
    from: f32,
    to: f32,
    current: f32,
    start: Option<Instant>,
    duration: Duration,
    curve: CubicBezier,
}

impl AnimFloat {
    /// Create a settled `AnimFloat` at `initial`.
    pub fn new(initial: f32, duration: Duration, curve: CubicBezier) -> Self {
        Self {
            from: initial,
            to: initial,
            current: initial,
            start: None,
            duration,
            curve,
        }
    }

    /// Animate smoothly from the current value to `target` starting at `now`.
    /// No-op if `target == self.to`.
    pub fn set_target(&mut self, target: f32, now: Instant) {
        if target == self.to {
            return;
        }
        if self.start.is_some() {
            let _ = self.step(now);
        }
        if self.duration.is_zero() || self.current == target {
            self.from = target;
            self.to = target;
            self.current = target;
            self.start = None;
            return;
        }
        self.from = self.current;
        self.to = target;
        self.start = Some(now);
    }

    /// Immediately jump to `value` and cancel any active transition.
    pub fn snap(&mut self, value: f32) {
        self.from = value;
        self.to = value;
        self.current = value;
        self.start = None;
    }

    /// Current interpolated value.
    pub fn value(&self) -> f32 {
        self.current
    }

    /// Whether a transition is currently in flight.
    pub fn is_active(&self) -> bool {
        self.start.is_some()
    }

    /// Advance the transition to `now`, returning `true` if [`Self::value`] changed.
    pub fn step(&mut self, now: Instant) -> bool {
        let Some(start) = self.start else {
            return false;
        };

        let elapsed = now.saturating_duration_since(start);
        if self.duration.is_zero() || elapsed >= self.duration {
            let changed = self.current != self.to;
            self.current = self.to;
            self.from = self.to;
            self.start = None;
            return changed;
        }

        let t = elapsed.as_secs_f32() / self.duration.as_secs_f32();
        let next = self.from + (self.to - self.from) * self.curve.sample(t);
        let changed = next != self.current;
        self.current = next;
        changed
    }
}

/// Critically damped (or tunable) spring scalar interpolator.
#[derive(Clone, Copy, Debug)]
pub struct SpringFloat {
    value: f32,
    velocity: f32,
    target: f32,
    stiffness: f32,
    damping: f32,
}

impl SpringFloat {
    const SETTLE_EPS: f32 = 0.001;
    const MAX_DT_SECS: f32 = 0.05;
    const SUBSTEP_DT_SECS: f32 = 0.005;

    /// Create a settled `SpringFloat` at `initial`.
    pub fn new(initial: f32, stiffness: f32, damping: f32) -> Self {
        Self {
            value: initial,
            velocity: 0.0,
            target: initial,
            stiffness,
            damping,
        }
    }

    /// Update the spring target position.
    pub fn set_target(&mut self, target: f32) {
        self.target = target;
        if !self.is_active() {
            self.value = target;
            self.velocity = 0.0;
        }
    }

    /// Current spring position.
    pub fn value(&self) -> f32 {
        self.value
    }

    /// Whether the spring has not yet settled at `target`.
    pub fn is_active(&self) -> bool {
        (self.value - self.target).abs() >= Self::SETTLE_EPS
            || self.velocity.abs() >= Self::SETTLE_EPS
    }

    /// Advance the spring by `dt_secs` (clamped to `<= 0.05` s), returning `true` if `value` changed.
    pub fn step(&mut self, dt_secs: f32) -> bool {
        if !self.is_active() || !dt_secs.is_finite() || dt_secs <= 0.0 {
            return false;
        }

        let prev = self.value;
        let clamped_dt = dt_secs.min(Self::MAX_DT_SECS);
        let substeps = (clamped_dt / Self::SUBSTEP_DT_SECS).ceil().max(1.0) as u32;
        let h = clamped_dt / substeps as f32;

        for _ in 0..substeps {
            let accel = -self.stiffness * (self.value - self.target) - self.damping * self.velocity;
            self.velocity += accel * h;
            self.value += self.velocity * h;
        }

        if !self.is_active() {
            self.value = self.target;
            self.velocity = 0.0;
        }

        self.value != prev
    }
}

/// Unified scalar animator supporting [`AnimationStyle::Smooth`] (`AnimFloat` with
/// [`CubicBezier::EASE_OUT_EXPO`]) and [`AnimationStyle::Spring`] (`SpringFloat`).
#[derive(Clone, Copy, Debug)]
pub struct MotionFloat {
    style: AnimationStyle,
    open_duration: Duration,
    close_duration: Duration,
    smooth: AnimFloat,
    spring: SpringFloat,
    last_step: Option<Instant>,
    target: f32,
}

impl MotionFloat {
    const SPRING_STIFFNESS: f32 = 380.0;
    const SPRING_DAMPING: f32 = 24.0;

    /// Create a settled `MotionFloat` at `initial`.
    pub fn new(
        initial: f32,
        style: AnimationStyle,
        open_duration: Duration,
        close_duration: Duration,
    ) -> Self {
        Self {
            style,
            open_duration,
            close_duration,
            smooth: AnimFloat::new(initial, open_duration, CubicBezier::EASE_OUT_EXPO),
            spring: SpringFloat::new(initial, Self::SPRING_STIFFNESS, Self::SPRING_DAMPING),
            last_step: None,
            target: initial,
        }
    }

    /// Update the active [`AnimationStyle`], preserving the current value when switching modes.
    pub fn set_style(&mut self, style: AnimationStyle) {
        if self.style == style {
            return;
        }
        match style {
            AnimationStyle::Smooth => {
                if self.spring.is_active() {
                    self.smooth.snap(self.target);
                } else {
                    self.smooth.snap(self.spring.value());
                }
                self.last_step = None;
            }
            AnimationStyle::Spring => {
                let cur = self.smooth.value();
                let was_active = self.smooth.is_active();
                self.spring = SpringFloat::new(cur, Self::SPRING_STIFFNESS, Self::SPRING_DAMPING);
                if was_active || (cur - self.target).abs() >= SpringFloat::SETTLE_EPS {
                    self.spring.set_target(self.target);
                }
                self.last_step = None;
            }
        }
        self.style = style;
    }

    /// Animate smoothly from the current value to `target` starting at `now`.
    pub fn set_target(&mut self, target: f32, now: Instant) {
        if target == self.target {
            return;
        }
        self.target = target;
        match self.style {
            AnimationStyle::Smooth => {
                if self.smooth.is_active() {
                    let _ = self.smooth.step(now);
                }
                let current = self.smooth.value();
                self.smooth.duration =
                    if target >= current { self.open_duration } else { self.close_duration };
                self.smooth.set_target(target, now);
            }
            AnimationStyle::Spring => {
                self.spring.set_target(target);
                self.last_step = None;
            }
        }
    }

    /// Immediately jump to `value` and cancel any active transition.
    pub fn snap(&mut self, value: f32) {
        self.target = value;
        self.smooth.snap(value);
        self.spring = SpringFloat::new(value, Self::SPRING_STIFFNESS, Self::SPRING_DAMPING);
        self.last_step = None;
    }

    /// Current animated value.
    pub fn value(&self) -> f32 {
        match self.style {
            AnimationStyle::Smooth => self.smooth.value(),
            AnimationStyle::Spring => self.spring.value(),
        }
    }

    /// Current target value.
    pub fn target(&self) -> f32 {
        self.target
    }

    /// Whether a transition is currently in flight.
    pub fn is_active(&self) -> bool {
        match self.style {
            AnimationStyle::Smooth => self.smooth.is_active(),
            AnimationStyle::Spring => self.spring.is_active(),
        }
    }

    /// Advance the active animator to `now`, returning `true` if [`Self::value`] changed.
    pub fn step(&mut self, now: Instant) -> bool {
        match self.style {
            AnimationStyle::Smooth => self.smooth.step(now),
            AnimationStyle::Spring => {
                let dt = match self.last_step {
                    Some(prev) => now.saturating_duration_since(prev).as_secs_f32(),
                    None => 1.0 / 60.0,
                };
                self.last_step = Some(now);
                let changed = self.spring.step(dt);
                if !self.spring.is_active() {
                    self.last_step = None;
                }
                changed
            }
        }
    }
}

/// Linearly interpolate two [`Rgba`] colors with `t` clamped to `[0.0, 1.0]`.
pub fn lerp_rgba(a: Rgba, b: Rgba, t: f32) -> Rgba {
    let t = if !t.is_finite() {
        if t.is_infinite() && t.is_sign_positive() {
            1.0
        } else {
            0.0
        }
    } else {
        t.clamp(0.0, 1.0)
    };
    let lerp_ch = |c0: u8, c1: u8| -> u8 {
        let v = f32::from(c0) + (f32::from(c1) - f32::from(c0)) * t;
        v.round().clamp(0.0, 255.0) as u8
    };
    Rgba::new(lerp_ch(a.r, b.r), lerp_ch(a.g, b.g), lerp_ch(a.b, b.b), lerp_ch(a.a, b.a))
}

const MODAL_OPEN_DURATION: Duration = Duration::from_millis(175);
const MODAL_CLOSE_DURATION: Duration = Duration::from_millis(135);
const MODAL_NUDGE_DURATION: Duration = Duration::from_millis(240);
const MODAL_SHAKE_DURATION: Duration = Duration::from_millis(380);

/// Shared motion controller for centered system modals (Polkit, Pinentry, ANR).
///
/// Combines Option A entrance/exit (`scale 0.96 -> 1.0`, `dy -10px -> 0`, `alpha 0 -> 1`)
/// with micro-feedback animations for absorbed outside clicks (nudge pulse) and
/// authentication errors (horizontal damped shake).
#[derive(Clone, Copy, Debug)]
pub struct ModalMotion {
    open_anim: MotionFloat,
    closing: bool,
    nudge_start: Option<Instant>,
    shake_start: Option<Instant>,
    last_now: Instant,
}

impl Default for ModalMotion {
    fn default() -> Self {
        Self::new()
    }
}

impl ModalMotion {
    /// Create a settled [`ModalMotion`] at full open state (`1.0`).
    pub fn new() -> Self {
        Self {
            open_anim: MotionFloat::new(
                1.0,
                AnimationStyle::Smooth,
                MODAL_OPEN_DURATION,
                MODAL_CLOSE_DURATION,
            ),
            closing: false,
            nudge_start: None,
            shake_start: None,
            last_now: Instant::now(),
        }
    }

    /// Start the open animation from `0.0 -> 1.0` with `style` at `now`.
    pub fn start_open(&mut self, style: AnimationStyle, now: Instant) {
        self.closing = false;
        self.nudge_start = None;
        self.shake_start = None;
        self.last_now = now;
        self.open_anim.set_style(style);
        self.open_anim.snap(0.0);
        self.open_anim.set_target(1.0, now);
    }

    /// Start the close animation toward `0.0` with `style` at `now`.
    pub fn start_close(&mut self, style: AnimationStyle, now: Instant) {
        self.closing = true;
        self.nudge_start = None;
        self.shake_start = None;
        self.last_now = now;
        self.open_anim.set_style(style);
        self.open_anim.set_target(0.0, now);
    }

    /// Trigger a brief scale pulse when an outside click is absorbed by the modal backdrop.
    pub fn trigger_nudge(&mut self, now: Instant) {
        if self.closing {
            return;
        }
        self.nudge_start = Some(now);
        self.last_now = now;
    }

    /// Trigger a short horizontal damped shake on authentication failure or mismatch.
    pub fn trigger_shake(&mut self, now: Instant) {
        if self.closing {
            return;
        }
        self.shake_start = Some(now);
        self.last_now = now;
    }

    /// Advance all active modal animations to `now`, returning `true` while still animating.
    pub fn tick(&mut self, now: Instant) -> bool {
        self.last_now = now;
        let _ = self.open_anim.step(now);

        if let Some(start) = self.nudge_start {
            if now.saturating_duration_since(start) >= MODAL_NUDGE_DURATION {
                self.nudge_start = None;
            }
        }
        if let Some(start) = self.shake_start {
            if now.saturating_duration_since(start) >= MODAL_SHAKE_DURATION {
                self.shake_start = None;
            }
        }

        self.is_animating()
    }

    /// Whether any open/close, nudge, or shake animation is currently active.
    pub fn is_animating(&self) -> bool {
        self.open_anim.is_active() || self.nudge_start.is_some() || self.shake_start.is_some()
    }

    /// Whether the modal is currently playing its close transition.
    pub fn is_closing(&self) -> bool {
        self.closing
    }

    /// Whether the close animation has finished and the surface can be destroyed.
    pub fn close_complete(&self) -> bool {
        self.closing && !self.open_anim.is_active() && self.open_anim.value() <= 0.01
    }

    /// Normalized `[0.0, 1.0]` open progress used to drive synced backdrop dim fade.
    pub fn open_progress(&self) -> f32 {
        self.open_anim.value().clamp(0.0, 1.0)
    }

    /// Compute `(dx_px, dy_px, scale, alpha)` for Option A + active micro-animations.
    pub fn transform(&self, scale: f32) -> (f32, f32, f32, f32) {
        let t = self.open_anim.value();
        let alpha = t.clamp(0.0, 1.0);
        let mut card_scale = 0.96 + 0.04 * t;
        let dy = (1.0 - t) * -10.0 * scale;
        let mut dx = 0.0_f32;

        if let Some(start) = self.nudge_start {
            let u = self.last_now.saturating_duration_since(start).as_secs_f32()
                / MODAL_NUDGE_DURATION.as_secs_f32();
            if u < 1.0 {
                let pulse = (u * PI).sin() * (-u * 1.4).exp();
                card_scale *= 1.0 - 0.024 * pulse;
            }
        }

        if let Some(start) = self.shake_start {
            let u = self.last_now.saturating_duration_since(start).as_secs_f32()
                / MODAL_SHAKE_DURATION.as_secs_f32();
            if u < 1.0 {
                let decay = 1.0 - u;
                card_scale *= 1.0 - 0.038 * decay;
                dx += (u * PI * 5.0).sin() * decay * 7.0 * scale;
            }
        }

        (dx, dy, card_scale, alpha)
    }

    /// Apply the current modal motion transform to `layout` in place.
    pub fn apply_to_layout(&self, layout: &mut LayoutOutput, w: f32, h: f32, scale: f32) {
        let (dx, dy, card_scale, alpha) = self.transform(scale);
        if (alpha - 1.0).abs() > 1e-4
            || (card_scale - 1.0).abs() > 1e-4
            || dx.abs() > 1e-3
            || dy.abs() > 1e-3
        {
            layout.apply_motion_transform(w, h, dx, dy, card_scale, alpha);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cubic_bezier_endpoints_and_monotonic_progression() {
        for curve in [CubicBezier::EASE_OUT_EXPO, CubicBezier::EASE_OUT_CUBIC] {
            assert_eq!(curve.sample(-0.5), 0.0);
            assert_eq!(curve.sample(0.0), 0.0);
            assert_eq!(curve.sample(1.0), 1.0);
            assert_eq!(curve.sample(2.0), 1.0);

            let mut prev = 0.0_f32;
            for step in 1..=20 {
                let t = step as f32 / 20.0;
                let v = curve.sample(t);
                assert!(v >= prev, "non-monotonic at t={t}: {v} < {prev}");
                assert!((0.0..=1.0).contains(&v), "out of range at t={t}: {v}");
                prev = v;
            }
            assert!(curve.sample(0.5) > 0.5, "ease-out curve should exceed linear midpoint");
        }
    }

    #[test]
    fn anim_float_and_spring_float_converge_to_target_and_become_inactive() {
        let t0 = Instant::now();
        let mut anim = AnimFloat::new(0.0, Duration::from_millis(100), CubicBezier::EASE_OUT_CUBIC);
        assert!(!anim.is_active());
        assert_eq!(anim.value(), 0.0);

        anim.set_target(10.0, t0);
        assert!(anim.is_active());
        // No-op when target equals current target.
        anim.set_target(10.0, t0 + Duration::from_millis(20));

        assert!(anim.step(t0 + Duration::from_millis(50)));
        assert!(anim.value() > 5.0 && anim.value() < 10.0);
        assert!(anim.is_active());

        assert!(anim.step(t0 + Duration::from_millis(100)));
        assert_eq!(anim.value(), 10.0);
        assert!(!anim.is_active());
        assert!(!anim.step(t0 + Duration::from_millis(150)));

        anim.snap(3.0);
        assert_eq!(anim.value(), 3.0);
        assert!(!anim.is_active());

        // Critically damped spring: k=250, c=2*sqrt(250) ~= 31.62.
        let mut spring = SpringFloat::new(0.0, 250.0, 31.62);
        assert!(!spring.is_active());
        spring.set_target(1.0);
        assert!(spring.is_active());

        // Large dt is clamped safely without exploding.
        assert!(spring.step(1.0));
        assert!(spring.value().is_finite() && spring.value() > 0.0);

        for _ in 0..120 {
            spring.step(1.0 / 60.0);
        }
        assert!(!spring.is_active());
        assert_eq!(spring.value(), 1.0);
        assert!(!spring.step(1.0 / 60.0));
    }

    #[test]
    fn lerp_rgba_interpolates_channels_and_clamps_t() {
        let a = Rgba::new(0, 100, 200, 0);
        let b = Rgba::new(100, 200, 0, 255);

        assert_eq!(lerp_rgba(a, b, -1.0), a);
        assert_eq!(lerp_rgba(a, b, 0.0), a);
        assert_eq!(lerp_rgba(a, b, 1.0), b);
        assert_eq!(lerp_rgba(a, b, 2.5), b);

        assert_eq!(lerp_rgba(a, b, 0.5), Rgba::new(50, 150, 100, 128));
    }

    #[test]
    fn motion_float_converges_in_both_smooth_and_spring_modes() {
        let t0 = Instant::now();
        let open_dur = Duration::from_millis(180);
        let close_dur = Duration::from_millis(130);

        // Smooth mode: uses open_duration when target increases and close_duration when decreasing.
        let mut smooth = MotionFloat::new(0.0, AnimationStyle::Smooth, open_dur, close_dur);
        assert!(!smooth.is_active());
        assert_eq!(smooth.value(), 0.0);
        assert_eq!(smooth.target(), 0.0);

        smooth.set_target(1.0, t0);
        assert!(smooth.is_active());
        assert_eq!(smooth.target(), 1.0);
        assert!(smooth.step(t0 + Duration::from_millis(90)));
        assert!(smooth.value() > 0.0 && smooth.value() < 1.0);
        assert!(smooth.is_active());

        assert!(smooth.step(t0 + open_dur));
        assert_eq!(smooth.value(), 1.0);
        assert!(!smooth.is_active());

        let t1 = t0 + Duration::from_millis(250);
        smooth.set_target(0.0, t1);
        assert!(smooth.is_active());
        assert_eq!(smooth.target(), 0.0);
        assert!(smooth.step(t1 + Duration::from_millis(65)));
        assert!(smooth.value() > 0.0 && smooth.value() < 1.0);
        assert!(smooth.step(t1 + close_dur));
        assert_eq!(smooth.value(), 0.0);
        assert!(!smooth.is_active());

        smooth.snap(0.4);
        assert_eq!(smooth.value(), 0.4);
        assert_eq!(smooth.target(), 0.4);
        assert!(!smooth.is_active());

        // Spring mode: first step defaults to 1/60s and converges to target.
        let mut spring = MotionFloat::new(0.0, AnimationStyle::Spring, open_dur, close_dur);
        assert!(!spring.is_active());
        spring.set_target(1.0, t0);
        assert!(spring.is_active());
        assert_eq!(spring.target(), 1.0);

        // First step works even at `t0` thanks to the 1/60s default dt.
        assert!(spring.step(t0));
        assert!(spring.value() > 0.0);

        let mut now = t0;
        for _ in 0..180 {
            now += Duration::from_millis(16);
            spring.step(now);
            if !spring.is_active() {
                break;
            }
        }
        assert!(!spring.is_active());
        assert_eq!(spring.value(), 1.0);

        // Switching style preserves settled value and converges on reverse target.
        spring.set_style(AnimationStyle::Smooth);
        assert_eq!(spring.value(), 1.0);
        spring.set_style(AnimationStyle::Spring);
        spring.set_target(0.0, now);
        assert!(spring.is_active());
        for _ in 0..180 {
            now += Duration::from_millis(16);
            spring.step(now);
            if !spring.is_active() {
                break;
            }
        }
        assert!(!spring.is_active());
        assert_eq!(spring.value(), 0.0);
    }

    #[test]
    fn modal_motion_open_close_nudge_and_shake() {
        let t0 = Instant::now();
        let mut motion = ModalMotion::new();
        assert!(!motion.is_animating());
        assert!(!motion.is_closing());
        assert!(!motion.close_complete());
        assert_eq!(motion.open_progress(), 1.0);

        motion.start_open(AnimationStyle::Smooth, t0);
        assert!(motion.is_animating());
        assert_eq!(motion.open_progress(), 0.0);

        assert!(motion.tick(t0 + Duration::from_millis(80)));
        assert!(motion.open_progress() > 0.0 && motion.open_progress() < 1.0);

        assert!(!motion.tick(t0 + MODAL_OPEN_DURATION));
        assert_eq!(motion.open_progress(), 1.0);

        let t1 = t0 + Duration::from_millis(250);
        motion.trigger_nudge(t1);
        assert!(motion.is_animating());
        assert!(motion.tick(t1 + Duration::from_millis(60)));
        let (_, _, scale_mid, _) = motion.transform(1.0);
        assert!(scale_mid < 1.0);
        assert!(!motion.tick(t1 + MODAL_NUDGE_DURATION));

        let t2 = t1 + Duration::from_millis(300);
        motion.trigger_shake(t2);
        assert!(motion.is_animating());
        assert!(motion.tick(t2 + Duration::from_millis(40)));
        let (dx_mid, _, _, _) = motion.transform(1.0);
        assert!(dx_mid.abs() > 0.5);
        assert!(!motion.tick(t2 + MODAL_SHAKE_DURATION));

        let t3 = t2 + Duration::from_millis(450);
        motion.start_close(AnimationStyle::Smooth, t3);
        assert!(motion.is_closing());
        assert!(motion.is_animating());
        assert!(!motion.close_complete());
        assert!(!motion.tick(t3 + MODAL_CLOSE_DURATION));
        assert!(motion.close_complete());
        assert_eq!(motion.open_progress(), 0.0);
    }
}
