use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};

use tema_dbus::wire::Value;

use crate::config::{NotificationAppMode, NotificationAppRule, NotificationSoundPreset};

pub const CHIME_SAMPLE_RATE_HZ: u32 = 48_000;

pub const MAX_VISIBLE_TOASTS: usize = 4;
pub const MAX_HISTORY: usize = 50;
pub const MAX_SEEN_APPS: usize = 64;

pub const CLOSE_REASON_EXPIRED: u32 = 1;
pub const CLOSE_REASON_DISMISSED: u32 = 2;
pub const CLOSE_REASON_CLOSED: u32 = 3;

const DEFAULT_TIMEOUT_LOW_MS: u64 = 4_000;
const DEFAULT_TIMEOUT_NORMAL_MS: u64 = 5_000;
const MAX_IMAGE_DIM: i32 = 4096;
const HINT_ICON_SIZE_PX: u32 = 32;

/// Maximum pixel width or height retained for a notification toast icon
/// (covers `34` logical px up to 3× HiDPI without upscaling -> at most 64 KiB per active toast).
pub const MAX_NOTIFICATION_ICON_DIM: u32 = 128;

/// Notification urgency level per Desktop Notifications Specification 1.2.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[repr(u8)]
pub enum Urgency {
    Low = 0,
    #[default]
    Normal = 1,
    Critical = 2,
}

impl Urgency {
    /// Convert a D-Bus `urgency` hint byte (`0`, `1`, `2`) into [`Urgency`].
    pub fn from_u8(raw: u8) -> Self {
        match raw {
            0 => Self::Low,
            2 => Self::Critical,
            _ => Self::Normal,
        }
    }
}

/// Interactive action button carried by a [`Notification`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NotificationAction {
    pub key: String,
    pub label: String,
}

/// Structured two-column diagnostic payload rendered in Toast N2 critical alerts.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NotificationDiagnostic {
    pub badge: String,
    pub trigger_label: String,
    pub trigger_value: String,
    pub offender_label: String,
    pub offender_value: String,
}

/// Desktop notification state shared between the D-Bus runtime and UI thread.
#[derive(Clone, Debug, PartialEq)]
pub struct Notification {
    pub id: u32,
    pub app_name: String,
    pub summary: String,
    pub body: String,
    pub urgency: Urgency,
    pub resident: bool,
    pub actions: Vec<NotificationAction>,
    pub icon_rgba: Option<(u32, u32, Arc<[u8]>)>,
    pub internal: bool,
    pub created_at: Instant,
    pub expires_at: Option<Instant>,
    pub timeout_duration: Option<Duration>,
    pub diagnostic: Option<NotificationDiagnostic>,
}

/// Admission, timeout, and history retention policy derived from [`crate::config::NotificationsConfig`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NotificationPolicy {
    pub enabled: bool,
    pub history_limit: usize,
    pub timeout_low_ms: u64,
    pub timeout_normal_ms: u64,
    pub critical_bypass_dnd: bool,
    pub silence_in_fullscreen: bool,
    pub app_rules: Vec<NotificationAppRule>,
}

impl Default for NotificationPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            history_limit: MAX_HISTORY,
            timeout_low_ms: DEFAULT_TIMEOUT_LOW_MS,
            timeout_normal_ms: DEFAULT_TIMEOUT_NORMAL_MS,
            critical_bypass_dnd: true,
            silence_in_fullscreen: false,
            app_rules: Vec::new(),
        }
    }
}

impl From<&crate::config::NotificationsConfig> for NotificationPolicy {
    fn from(cfg: &crate::config::NotificationsConfig) -> Self {
        Self {
            enabled: cfg.enabled,
            history_limit: cfg.history_limit as usize,
            timeout_low_ms: u64::from(cfg.timeout_low_ms),
            timeout_normal_ms: u64::from(cfg.timeout_normal_ms),
            critical_bypass_dnd: cfg.critical_bypass_dnd,
            silence_in_fullscreen: cfg.silence_in_fullscreen,
            app_rules: cfg.app_rules.clone(),
        }
    }
}

impl NotificationPolicy {
    /// Look up the effective per-application rule matching `app_name` case-insensitively.
    pub fn rule_for_app(&self, app_name: &str) -> Option<&NotificationAppRule> {
        let trimmed = app_name.trim();
        if trimmed.is_empty() {
            return None;
        }
        self.app_rules
            .iter()
            .rev()
            .find(|r| r.app_name.eq_ignore_ascii_case(trimmed))
    }
}

/// Specification for posting or replacing a local shell notification toast.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InternalNotificationSpec {
    pub replaces_id: u32,
    pub app_name: String,
    pub summary: String,
    pub body: String,
    pub urgency: Urgency,
    pub resident: bool,
    pub actions: Vec<NotificationAction>,
    pub expire_timeout_ms: i32,
    pub suppress_when_locked: bool,
    pub diagnostic: Option<NotificationDiagnostic>,
}

/// Combined active toast stack, newest-first history, policy, and suppression state.
#[derive(Clone, Debug, PartialEq)]
pub struct NotificationState {
    pub active: Vec<Notification>,
    pub history: Vec<Notification>,
    pub dnd: bool,
    pub policy: NotificationPolicy,
    pub fullscreen_active: bool,
    pub seen_apps: Vec<String>,
    pub sound_seq: u64,
    next_id: u32,
}

impl Default for NotificationState {
    fn default() -> Self {
        Self {
            active: Vec::new(),
            history: Vec::new(),
            dnd: false,
            policy: NotificationPolicy::default(),
            fullscreen_active: false,
            seen_apps: Vec::new(),
            sound_seq: 0,
            next_id: 1,
        }
    }
}

impl NotificationState {
    /// Whether popups from `app_name` of `urgency` are currently allowed to enter/stay in `active`.
    pub fn should_show_popup(&self, app_name: &str, urgency: Urgency) -> bool {
        policy_allows_popup(&self.policy, self.dnd, self.fullscreen_active, app_name, urgency)
    }

    /// Record a non-empty `app_name` in `seen_apps` (case-insensitively deduplicated, bounded by [`MAX_SEEN_APPS`]).
    pub fn record_seen_app(&mut self, app_name: &str) {
        let trimmed = app_name.trim();
        if trimmed.is_empty() {
            return;
        }
        if self
            .seen_apps
            .iter()
            .any(|seen| seen.eq_ignore_ascii_case(trimmed))
        {
            return;
        }
        self.seen_apps.push(trimmed.to_string());
        if self.seen_apps.len() > MAX_SEEN_APPS {
            self.seen_apps.remove(0);
        }
    }

    /// Return all seen application names sorted case-insensitively (tie-breaking on exact string).
    pub fn sorted_seen_apps(&self) -> Vec<String> {
        let mut apps = self.seen_apps.clone();
        apps.sort_by(|a, b| {
            a.to_ascii_lowercase()
                .cmp(&b.to_ascii_lowercase())
                .then_with(|| a.cmp(b))
        });
        apps
    }

    /// Prune any active toasts no longer allowed by current policy/DND/fullscreen state,
    /// returning their IDs so the D-Bus server can emit `NotificationClosed`.
    pub fn prune_suppressed(&mut self) -> Vec<u32> {
        let mut pruned = Vec::new();
        let policy = &self.policy;
        let dnd = self.dnd;
        let fullscreen_active = self.fullscreen_active;
        self.active.retain(|n| {
            if policy_allows_popup(policy, dnd, fullscreen_active, &n.app_name, n.urgency) {
                true
            } else {
                pruned.push(n.id);
                false
            }
        });
        pruned
    }

    /// Update `policy`, truncating history to `policy.history_limit` and pruning suppressed active toasts.
    /// Returns `(changed, pruned_ids)`.
    pub fn set_policy(&mut self, policy: NotificationPolicy) -> (bool, Vec<u32>) {
        let policy_changed = self.policy != policy;
        let history_truncated = self.history.len() > policy.history_limit;
        self.policy = policy;
        self.history.truncate(self.policy.history_limit);
        let pruned = self.prune_suppressed();
        (policy_changed || history_truncated || !pruned.is_empty(), pruned)
    }

    /// Update `fullscreen_active`, pruning suppressed active toasts if needed.
    /// Returns `(changed, pruned_ids)`.
    pub fn set_fullscreen(&mut self, fullscreen: bool) -> (bool, Vec<u32>) {
        let state_changed = self.fullscreen_active != fullscreen;
        self.fullscreen_active = fullscreen;
        let pruned = self.prune_suppressed();
        (state_changed || !pruned.is_empty(), pruned)
    }

    /// Update `dnd`, pruning suppressed active toasts if needed.
    /// Returns `(changed, pruned_ids)`.
    pub fn set_dnd(&mut self, dnd: bool) -> (bool, Vec<u32>) {
        let state_changed = self.dnd != dnd;
        self.dnd = dnd;
        let pruned = self.prune_suppressed();
        (state_changed || !pruned.is_empty(), pruned)
    }

    fn allocate_id(&mut self) -> u32 {
        loop {
            let candidate = self.next_id.max(1);
            self.next_id = candidate.wrapping_add(1).max(1);
            if !self.active.iter().any(|n| n.id == candidate)
                && !self.history.iter().any(|n| n.id == candidate)
            {
                return candidate;
            }
        }
    }

    fn insert_active(&mut self, notif: Notification, replace: bool) {
        if replace {
            if let Some(slot) = self.active.iter_mut().find(|n| n.id == notif.id) {
                *slot = notif;
                return;
            }
        }
        self.active.push(notif);
    }

    fn record_history(&mut self, mut notif: Notification, replace: bool) {
        if self.policy.history_limit == 0 {
            self.history.clear();
            return;
        }
        notif.icon_rgba = None;
        if replace {
            self.history.retain(|n| n.id != notif.id);
        }
        self.history.insert(0, notif);
        self.history.truncate(self.policy.history_limit);
    }

    /// Insert or replace a notification, returning its non-zero assigned ID.
    #[allow(clippy::too_many_arguments)]
    pub fn push_or_replace(
        &mut self,
        replaces_id: u32,
        app_name: String,
        summary: String,
        body: String,
        urgency: Urgency,
        resident: bool,
        actions: Vec<NotificationAction>,
        icon_rgba: Option<(u32, u32, Arc<[u8]>)>,
        expire_timeout_ms: i32,
        now: Instant,
    ) -> u32 {
        self.push_or_replace_with_sound(
            replaces_id,
            app_name,
            summary,
            body,
            urgency,
            resident,
            actions,
            icon_rgba,
            expire_timeout_ms,
            false,
            now,
        )
    }

    /// Insert or replace a notification with explicit `suppress_sound` hint handling,
    /// returning its non-zero assigned ID.
    #[allow(clippy::too_many_arguments)]
    pub fn push_or_replace_with_sound(
        &mut self,
        replaces_id: u32,
        app_name: String,
        summary: String,
        body: String,
        urgency: Urgency,
        resident: bool,
        actions: Vec<NotificationAction>,
        icon_rgba: Option<(u32, u32, Arc<[u8]>)>,
        expire_timeout_ms: i32,
        suppress_sound: bool,
        now: Instant,
    ) -> u32 {
        self.record_seen_app(&app_name);

        let effective_replaces_id =
            if replaces_id > 0 && !self.is_internal(replaces_id) { replaces_id } else { 0 };
        let id = if effective_replaces_id > 0 {
            if self.next_id <= effective_replaces_id {
                self.next_id = effective_replaces_id.wrapping_add(1).max(1);
            }
            effective_replaces_id
        } else {
            self.allocate_id()
        };

        if self
            .policy
            .rule_for_app(&app_name)
            .is_some_and(|r| r.mode == NotificationAppMode::Blocked)
        {
            if effective_replaces_id > 0 {
                self.active.retain(|n| n.id != id);
            }
            return id;
        }

        let (expires_at, timeout_duration) =
            compute_expiry(urgency, expire_timeout_ms, &self.policy, now);
        let notif = Notification {
            id,
            app_name,
            summary,
            body,
            urgency,
            resident,
            actions,
            icon_rgba,
            internal: false,
            created_at: now,
            expires_at,
            timeout_duration,
            diagnostic: None,
        };

        if self.should_show_popup(&notif.app_name, urgency) {
            self.insert_active(notif.clone(), effective_replaces_id > 0);
            if !suppress_sound
                && self
                    .policy
                    .rule_for_app(&notif.app_name)
                    .and_then(|r| r.sound)
                    != Some(false)
            {
                self.sound_seq = self.sound_seq.wrapping_add(1);
            }
        } else if effective_replaces_id > 0 {
            self.active.retain(|n| n.id != id);
        }

        self.record_history(notif, effective_replaces_id > 0);

        id
    }

    /// Insert a synthetic test preview notification directly into `active`, bypassing
    /// DND, `enabled = false`, and `silence_in_fullscreen`, and skipping `history`.
    pub fn push_test(&mut self, now: Instant) -> u32 {
        let id = self.allocate_id();
        let (expires_at, timeout_duration) = compute_expiry(Urgency::Normal, -1, &self.policy, now);
        self.active.push(Notification {
            id,
            app_name: "Tema Settings".into(),
            summary: "Test Notification".into(),
            body: "This is a preview of your notification settings.".into(),
            urgency: Urgency::Normal,
            resident: false,
            actions: Vec::new(),
            icon_rgba: None,
            internal: true,
            created_at: now,
            expires_at,
            timeout_duration,
            diagnostic: None,
        });
        id
    }

    /// Post or replace an internal shell notification toast, returning its assigned ID unless suppressed.
    pub fn push_internal(
        &mut self,
        spec: InternalNotificationSpec,
        session_locked: bool,
        now: Instant,
    ) -> Option<u32> {
        if (spec.suppress_when_locked && session_locked)
            || (self.dnd && !(spec.urgency == Urgency::Critical && self.policy.critical_bypass_dnd))
        {
            return None;
        }

        let replacing_active = spec.replaces_id > 0
            && self
                .active
                .iter()
                .any(|n| n.id == spec.replaces_id && n.internal);
        let id = if replacing_active { spec.replaces_id } else { self.allocate_id() };

        let (expires_at, timeout_duration) =
            compute_expiry(spec.urgency, spec.expire_timeout_ms, &self.policy, now);
        let notif = Notification {
            id,
            app_name: spec.app_name,
            summary: spec.summary,
            body: spec.body,
            urgency: spec.urgency,
            resident: spec.resident,
            actions: spec.actions,
            icon_rgba: None,
            internal: true,
            created_at: now,
            expires_at,
            timeout_duration,
            diagnostic: spec.diagnostic,
        };

        self.insert_active(notif.clone(), replacing_active);
        self.record_history(notif, replacing_active);

        Some(id)
    }

    /// Return `true` if `id` belongs to an internal shell notification in `active` or `history`.
    pub fn is_internal(&self, id: u32) -> bool {
        self.active.iter().any(|n| n.id == id && n.internal)
            || self.history.iter().any(|n| n.id == id && n.internal)
    }

    /// Dismiss only if the notification is NOT internal (for external D-Bus `CloseNotification`).
    pub fn dismiss_external(&mut self, id: u32) -> bool {
        if self.active.iter().any(|n| n.id == id && n.internal) {
            return false;
        }
        self.dismiss(id)
    }

    /// Remove an active notification by `id`, returning `true` if one was present.
    pub fn dismiss(&mut self, id: u32) -> bool {
        let before = self.active.len();
        self.active.retain(|n| n.id != id);
        self.active.len() != before
    }

    /// Remove and return all active notification IDs whose `expires_at <= now`.
    pub fn expire_due(&mut self, now: Instant) -> Vec<u32> {
        let mut expired = Vec::new();
        self.active.retain(|n| {
            if n.expires_at.is_some_and(|exp| exp <= now) {
                expired.push(n.id);
                false
            } else {
                true
            }
        });
        expired
    }

    /// Return the earliest expiration instant across active notifications not in `exclude`.
    pub fn next_expiry(&self, exclude: &HashSet<u32>) -> Option<Instant> {
        self.active
            .iter()
            .filter(|n| !exclude.contains(&n.id))
            .filter_map(|n| n.expires_at)
            .min()
    }
}

/// Commands dispatched from the UI/control socket to the D-Bus notifications server.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum NotificationCommand {
    Dismiss {
        id: u32,
        reason: u32,
    },
    /// Internal command queued after synchronous dismissal to emit `NotificationClosed`.
    EmitClosed {
        id: u32,
        reason: u32,
    },
    InvokeAction {
        id: u32,
        action_key: String,
    },
    SetDnd(bool),
    ToggleDnd,
    ClearHistory,
    SetPolicy(NotificationPolicy),
    SetFullscreen(bool),
    SendTest,
}

/// In-process registry mapping `(notification_id, action_key)` to typed shell actions
/// for internal `tema-shell` notifications.
#[derive(Debug)]
pub struct InternalActionRegistry<A> {
    entries: HashMap<u32, Vec<(String, A)>>,
}

impl<A> Default for InternalActionRegistry<A> {
    fn default() -> Self {
        Self::new()
    }
}

impl<A> InternalActionRegistry<A> {
    /// Create an empty internal action registry.
    pub fn new() -> Self {
        Self { entries: HashMap::new() }
    }

    /// Register or replace the action map for internal notification `id`.
    pub fn register(&mut self, id: u32, actions: Vec<(String, A)>) {
        self.entries.insert(id, actions);
    }

    /// Remove all registered actions for `id`.
    pub fn remove(&mut self, id: u32) {
        self.entries.remove(&id);
    }

    /// Drop entries whose notification IDs are no longer in `active_ids`.
    pub fn retain_active(&mut self, active_ids: &[u32]) {
        self.entries.retain(|id, _| active_ids.contains(id));
    }

    /// Return `true` if `id` currently has registered actions.
    pub fn contains(&self, id: u32) -> bool {
        self.entries.contains_key(&id)
    }
}

impl<A: Clone> InternalActionRegistry<A> {
    /// Resolve `(id, key)`. When `resident` is `false`, removes all callbacks for `id`;
    /// when `resident` is `true`, keeps callbacks registered and returns a clone.
    pub fn resolve(&mut self, id: u32, key: &str, resident: bool) -> Option<A> {
        if resident {
            self.entries.get(&id).and_then(|actions| {
                actions
                    .iter()
                    .find(|(k, _)| k == key)
                    .map(|(_, a)| a.clone())
            })
        } else {
            self.entries
                .remove(&id)
                .and_then(|actions| actions.into_iter().find(|(k, _)| k == key).map(|(_, a)| a))
        }
    }
}

fn policy_allows_popup(
    policy: &NotificationPolicy,
    dnd: bool,
    fullscreen_active: bool,
    app_name: &str,
    urgency: Urgency,
) -> bool {
    if !policy.enabled {
        return false;
    }
    let rule = policy.rule_for_app(app_name);
    if rule.is_some_and(|r| {
        matches!(r.mode, NotificationAppMode::Silent | NotificationAppMode::Blocked)
    }) {
        return false;
    }
    let silenced = dnd || (policy.silence_in_fullscreen && fullscreen_active);
    if silenced {
        (urgency == Urgency::Critical && policy.critical_bypass_dnd)
            || rule.is_some_and(|r| r.bypass_dnd)
    } else {
        true
    }
}

fn compute_expiry(
    urgency: Urgency,
    expire_timeout_ms: i32,
    policy: &NotificationPolicy,
    now: Instant,
) -> (Option<Instant>, Option<Duration>) {
    if expire_timeout_ms == 0 {
        return (None, None);
    }
    if expire_timeout_ms > 0 {
        let dur = Duration::from_millis(expire_timeout_ms as u64);
        return (now.checked_add(dur), Some(dur));
    }
    let ms = match urgency {
        Urgency::Low => policy.timeout_low_ms,
        Urgency::Normal => policy.timeout_normal_ms,
        Urgency::Critical => return (None, None),
    };
    if ms == 0 {
        (None, None)
    } else {
        let dur = Duration::from_millis(ms);
        (now.checked_add(dur), Some(dur))
    }
}

fn bound_notification_icon(
    width: u32,
    height: u32,
    rgba: Vec<u8>,
) -> Option<(u32, u32, Arc<[u8]>)> {
    if width == 0 || height == 0 {
        return None;
    }
    let expected_len = (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)?;
    if rgba.len() != expected_len {
        return None;
    }
    if width <= MAX_NOTIFICATION_ICON_DIM && height <= MAX_NOTIFICATION_ICON_DIM {
        return Some((width, height, Arc::from(rgba)));
    }
    let scale = (f64::from(MAX_NOTIFICATION_ICON_DIM) / f64::from(width))
        .min(f64::from(MAX_NOTIFICATION_ICON_DIM) / f64::from(height));
    let dst_w = ((f64::from(width) * scale).round() as u32).clamp(1, MAX_NOTIFICATION_ICON_DIM);
    let dst_h = ((f64::from(height) * scale).round() as u32).clamp(1, MAX_NOTIFICATION_ICON_DIM);
    let img = image::RgbaImage::from_raw(width, height, rgba)?;
    let resized =
        image::imageops::resize(&img, dst_w, dst_h, image::imageops::FilterType::Triangle);
    Some((dst_w, dst_h, Arc::from(resized.into_raw())))
}

/// Decode a Desktop Notifications `iiibiiay` (`image-data` / `icon_data`) payload into straight `RGBA8`.
///
/// Supports 3-channel RGB, 4-channel RGBA, and 4-channel RGBX (ignoring padding alpha and forcing `255`),
/// including unpadded final rows per GdkPixbuf convention.
pub fn decode_image_data_hint(
    width: i32,
    height: i32,
    rowstride: i32,
    has_alpha: bool,
    bits_per_sample: i32,
    channels: i32,
    data: &[u8],
) -> Option<(u32, u32, Arc<[u8]>)> {
    if width <= 0
        || height <= 0
        || width > MAX_IMAGE_DIM
        || height > MAX_IMAGE_DIM
        || rowstride <= 0
        || bits_per_sample != 8
    {
        return None;
    }

    match (channels, has_alpha) {
        (3, false) | (4, true) | (4, false) => {}
        _ => return None,
    }

    let w = width as usize;
    let h = height as usize;
    let stride = rowstride as usize;
    let ch = channels as usize;

    let row_bytes = w.checked_mul(ch)?;
    if stride < row_bytes {
        return None;
    }

    let min_len = (h - 1).checked_mul(stride)?.checked_add(row_bytes)?;
    if data.len() < min_len {
        return None;
    }

    let out_len = w.checked_mul(h)?.checked_mul(4)?;
    let mut rgba = Vec::with_capacity(out_len);

    for y in 0..h {
        let start = y * stride;
        let row = &data[start..start + row_bytes];
        if ch == 3 {
            for px in row.chunks_exact(3) {
                rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
        } else if has_alpha {
            rgba.extend_from_slice(row);
        } else {
            for px in row.chunks_exact(4) {
                rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
        }
    }

    bound_notification_icon(width as u32, height as u32, rgba)
}

fn unwrap_value(mut v: &Value) -> &Value {
    while let Value::Variant(inner) = v {
        v = inner.as_ref();
    }
    v
}

fn decode_image_data_value(v: &Value) -> Option<(u32, u32, Arc<[u8]>)> {
    let Value::Struct(fields) = unwrap_value(v) else {
        return None;
    };
    if fields.len() < 7 {
        return None;
    }

    let Value::Int32(width) = *unwrap_value(&fields[0]) else {
        return None;
    };
    let Value::Int32(height) = *unwrap_value(&fields[1]) else {
        return None;
    };
    let Value::Int32(rowstride) = *unwrap_value(&fields[2]) else {
        return None;
    };
    let Value::Boolean(has_alpha) = *unwrap_value(&fields[3]) else {
        return None;
    };
    let Value::Int32(bits_per_sample) = *unwrap_value(&fields[4]) else {
        return None;
    };
    let Value::Int32(channels) = *unwrap_value(&fields[5]) else {
        return None;
    };

    let Value::Bytes(data) = unwrap_value(&fields[6]) else {
        return None;
    };

    decode_image_data_hint(width, height, rowstride, has_alpha, bits_per_sample, channels, data)
}

fn load_icon_hint(raw: &str) -> Option<(u32, u32, Arc<[u8]>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let name_or_path = trimmed
        .strip_prefix("file://localhost")
        .filter(|rest| rest.starts_with('/'))
        .or_else(|| trimmed.strip_prefix("file://"))
        .unwrap_or(trimmed);
    let decoded = crate::icons::load_icon(name_or_path, HINT_ICON_SIZE_PX, None)?;
    bound_notification_icon(decoded.width, decoded.height, decoded.rgba)
}

/// Synthesize a mono 48 kHz `f32` PCM notification chime for built-in presets.
///
/// Returns an empty vector when `volume_pct == 0` or `preset == NotificationSoundPreset::Custom`.
pub fn synthesize_notification_chime(preset: NotificationSoundPreset, volume_pct: u32) -> Vec<f32> {
    if volume_pct == 0 || preset == NotificationSoundPreset::Custom {
        return Vec::new();
    }
    let gain = (volume_pct.min(100) as f32 / 100.0).powi(2) * 0.35;
    let sr = CHIME_SAMPLE_RATE_HZ as f32;
    let two_pi = std::f32::consts::TAU;

    match preset {
        NotificationSoundPreset::Subtle => {
            let len = (CHIME_SAMPLE_RATE_HZ as usize * 150) / 1000;
            (0..len)
                .map(|i| {
                    let t = i as f32 / sr;
                    let attack = (t / 0.008).min(1.0);
                    let env = attack * (-t * 24.0).exp();
                    (two_pi * 880.0 * t).sin() * env * gain
                })
                .collect()
        }
        NotificationSoundPreset::Chime => {
            let len = (CHIME_SAMPLE_RATE_HZ as usize * 260) / 1000;
            (0..len)
                .map(|i| {
                    let t = i as f32 / sr;
                    let env1 = (t / 0.006).min(1.0) * (-t * 16.0).exp();
                    let tone1 = (two_pi * 659.25 * t).sin() * env1;
                    let tone2 = if t >= 0.070 {
                        let t2 = t - 0.070;
                        let env2 = (t2 / 0.006).min(1.0) * (-t2 * 18.0).exp();
                        (two_pi * 987.77 * t2).sin() * env2
                    } else {
                        0.0
                    };
                    (0.55 * tone1 + 0.45 * tone2) * gain
                })
                .collect()
        }
        NotificationSoundPreset::Pop => {
            let len = (CHIME_SAMPLE_RATE_HZ as usize * 95) / 1000;
            (0..len)
                .map(|i| {
                    let t = i as f32 / sr;
                    let attack = (t / 0.004).min(1.0);
                    let env = attack * (-t * 36.0).exp();
                    let phase = two_pi * (520.0 * t + (130.0 / 0.095) * t * t);
                    phase.sin() * env * gain
                })
                .collect()
        }
        NotificationSoundPreset::Custom => Vec::new(),
    }
}

/// Extract `(urgency, resident, suppress_sound, icon_rgba)` from notification hints and `app_icon`.
///
/// Resolves icon precedence per spec: `image-data` > `image-path` > `app_icon` > `icon_data`.
pub fn extract_hints(
    hints: &HashMap<String, Value>,
    app_icon: &str,
) -> (Urgency, bool, bool, Option<(u32, u32, Arc<[u8]>)>) {
    let urgency = hints
        .get("urgency")
        .and_then(|v| match *unwrap_value(v) {
            Value::Byte(b) => Some(b),
            Value::Uint32(n) => u8::try_from(n).ok(),
            Value::Int32(n) => u8::try_from(n).ok(),
            _ => None,
        })
        .map(Urgency::from_u8)
        .unwrap_or_default();

    let resident = hints
        .get("resident")
        .and_then(|v| match *unwrap_value(v) {
            Value::Boolean(b) => Some(b),
            _ => None,
        })
        .unwrap_or(false);

    let suppress_sound = hints
        .get("suppress-sound")
        .and_then(|v| match *unwrap_value(v) {
            Value::Boolean(b) => Some(b),
            _ => None,
        })
        .unwrap_or(false);

    let icon_rgba = hints
        .get("image-data")
        .and_then(decode_image_data_value)
        .or_else(|| {
            hints
                .get("image-path")
                .and_then(|v| match unwrap_value(v) {
                    Value::String(s) => Some(s.as_str()),
                    _ => None,
                })
                .and_then(load_icon_hint)
        })
        .or_else(|| load_icon_hint(app_icon))
        .or_else(|| hints.get("icon_data").and_then(decode_image_data_value));

    (urgency, resident, suppress_sound, icon_rgba)
}

/// Pair `[key, label, ...]` action strings, skipping `"default"` keys and empty keys/labels.
pub fn parse_action_pairs(raw: &[String]) -> Vec<NotificationAction> {
    raw.chunks_exact(2)
        .filter_map(|pair| {
            let key = pair[0].trim();
            let label = pair[1].trim();
            if key.is_empty() || key == "default" || label.is_empty() {
                return None;
            }
            Some(NotificationAction { key: pair[0].clone(), label: pair[1].clone() })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use image::{ImageBuffer, Rgba};

    use super::*;

    fn make_image_variant(
        width: i32,
        height: i32,
        rowstride: i32,
        has_alpha: bool,
        bits_per_sample: i32,
        channels: i32,
        bytes: &[u8],
    ) -> Value {
        Value::Struct(vec![
            Value::Int32(width),
            Value::Int32(height),
            Value::Int32(rowstride),
            Value::Boolean(has_alpha),
            Value::Int32(bits_per_sample),
            Value::Int32(channels),
            Value::Bytes(bytes.to_vec()),
        ])
    }

    #[test]
    fn notifications_replaces_id_expires_caps_history_and_decodes_image_data() {
        let t0 = Instant::now();
        let mut state = NotificationState::default();

        // First assigned ID is 1 (never 0).
        let id1 = state.push_or_replace(
            0,
            "notify-send".to_string(),
            "First".to_string(),
            "Body 1".to_string(),
            Urgency::Normal,
            false,
            vec![],
            Some((1, 1, Arc::from(vec![255, 0, 0, 255]))),
            -1,
            t0,
        );
        assert_eq!(id1, 1);
        assert_eq!(state.active.len(), 1);
        assert_eq!(state.active[0].expires_at, Some(t0 + Duration::from_millis(5_000)));
        assert_eq!(state.history.len(), 1);
        assert_eq!(state.history[0].icon_rgba, None);

        // Low urgency uses 4 s default; Critical never auto-expires; explicit 0 never expires.
        let id2 = state.push_or_replace(
            0,
            "low-app".to_string(),
            "Low".to_string(),
            String::new(),
            Urgency::Low,
            false,
            vec![],
            None,
            -1,
            t0,
        );
        assert_eq!(id2, 2);
        assert_eq!(state.active[1].expires_at, Some(t0 + Duration::from_millis(4_000)));

        let id3 = state.push_or_replace(
            0,
            "crit-app".to_string(),
            "Critical".to_string(),
            String::new(),
            Urgency::Critical,
            true,
            vec![],
            None,
            -1,
            t0,
        );
        assert_eq!(id3, 3);
        assert_eq!(state.active[2].expires_at, None);

        // replaces_id updates active in-place and deduplicates history newest-first.
        let t1 = t0 + Duration::from_millis(500);
        let replaced = state.push_or_replace(
            id1,
            "notify-send".to_string(),
            "First Updated".to_string(),
            "Body 1b".to_string(),
            Urgency::Normal,
            false,
            vec![],
            None,
            2_000,
            t1,
        );
        assert_eq!(replaced, id1);
        assert_eq!(state.active.len(), 3);
        assert_eq!(state.active[0].summary, "First Updated");
        assert_eq!(state.history.len(), 3);
        assert_eq!(state.history[0].id, id1);
        assert_eq!(state.history[0].summary, "First Updated");
        assert_eq!(state.history[1].id, id3);
        assert_eq!(state.history[2].id, id2);

        // Explicit replaces_id not currently active allocates that ID and bumps next_id.
        let id10 = state.push_or_replace(
            10,
            "app".to_string(),
            "Explicit".to_string(),
            String::new(),
            Urgency::Normal,
            false,
            vec![],
            None,
            0,
            t1,
        );
        assert_eq!(id10, 10);
        assert_eq!(state.active[3].expires_at, None);
        let id11 = state.push_or_replace(
            0,
            "app".to_string(),
            "After 10".to_string(),
            String::new(),
            Urgency::Normal,
            false,
            vec![],
            None,
            6_000,
            t1,
        );
        assert_eq!(id11, 11);

        // next_expiry respects excluded IDs and expire_due removes due entries.
        let mut exclude = HashSet::new();
        assert_eq!(state.next_expiry(&exclude), Some(t1 + Duration::from_millis(2_000)));
        exclude.insert(id1);
        assert_eq!(state.next_expiry(&exclude), Some(t0 + Duration::from_millis(4_000)));

        let expired_at_3s = state.expire_due(t1 + Duration::from_millis(2_500));
        assert_eq!(expired_at_3s, vec![id1]);
        assert!(state.dismiss(id2));
        assert!(!state.dismiss(id2));

        // DND skips adding to active while still recording in history; history caps at MAX_HISTORY.
        state.dnd = true;
        let active_len_before_dnd = state.active.len();
        for i in 0..(MAX_HISTORY + 10) {
            state.push_or_replace(
                0,
                "dnd-app".to_string(),
                format!("Item {i}"),
                String::new(),
                Urgency::Normal,
                false,
                vec![],
                None,
                -1,
                t1,
            );
        }
        assert_eq!(state.active.len(), active_len_before_dnd);
        assert_eq!(state.history.len(), MAX_HISTORY);
        assert_eq!(state.history[0].summary, format!("Item {}", MAX_HISTORY + 9));
        assert!(state.history.iter().all(|n| n.icon_rgba.is_none()));

        // Action pair parsing skips "default" and empty labels.
        let actions = parse_action_pairs(&[
            "default".to_string(),
            "Open".to_string(),
            "reply".to_string(),
            "Reply".to_string(),
            "empty".to_string(),
            "".to_string(),
            "archive".to_string(),
            "Archive".to_string(),
            "dangling".to_string(),
        ]);
        assert_eq!(
            actions,
            vec![
                NotificationAction { key: "reply".to_string(), label: "Reply".to_string() },
                NotificationAction { key: "archive".to_string(), label: "Archive".to_string() },
            ]
        );

        // decode_image_data_hint: 3-channel RGB with unpadded final row (width=2, height=2, rowstride=8).
        let rgb_unpadded = [
            10, 20, 30, 40, 50, 60, 0xAA, 0xBB, // row 0 (6 bytes + 2 padding)
            70, 80, 90, 100, 110, 120, // row 1 (6 bytes, unpadded!)
        ];
        let decoded_rgb =
            decode_image_data_hint(2, 2, 8, false, 8, 3, &rgb_unpadded).expect("valid RGB");
        assert_eq!(
            decoded_rgb,
            (
                2,
                2,
                Arc::from(vec![
                    10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 100, 110, 120, 255,
                ]),
            )
        );

        // 4-channel RGBA and 4-channel RGBX (!has_alpha forces alpha=255).
        let rgba_bytes = [1, 2, 3, 128];
        assert_eq!(
            decode_image_data_hint(1, 1, 4, true, 8, 4, &rgba_bytes),
            Some((1, 1, Arc::from(vec![1, 2, 3, 128])))
        );
        assert_eq!(
            decode_image_data_hint(1, 1, 4, false, 8, 4, &rgba_bytes),
            Some((1, 1, Arc::from(vec![1, 2, 3, 255])))
        );

        // Reject invalid geometry, channel/alpha combos, bits_per_sample, and short buffers.
        assert!(decode_image_data_hint(0, 1, 4, true, 8, 4, &rgba_bytes).is_none());
        assert!(decode_image_data_hint(4097, 1, 16388, true, 8, 4, &[]).is_none());
        assert!(decode_image_data_hint(1, 1, 4, true, 16, 4, &rgba_bytes).is_none());
        assert!(decode_image_data_hint(1, 1, 3, true, 8, 3, &[1, 2, 3]).is_none());
        assert!(decode_image_data_hint(2, 2, 8, false, 8, 3, &rgb_unpadded[..13]).is_none());

        // extract_hints: urgency, resident, and image-data > image-path > app_icon > icon_data precedence.
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp_dir = std::env::temp_dir().join(format!("tema-notif-test-{nanos}"));
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let path_png = tmp_dir.join("path.png");
        let app_png = tmp_dir.join("app.png");
        ImageBuffer::from_pixel(2, 2, Rgba([1u8, 2, 3, 255]))
            .save(&path_png)
            .unwrap();
        ImageBuffer::from_pixel(2, 2, Rgba([4u8, 5, 6, 255]))
            .save(&app_png)
            .unwrap();

        let img_data_var = make_image_variant(1, 1, 4, true, 8, 4, &[9, 8, 7, 255]);
        let icon_data_var = make_image_variant(1, 1, 4, true, 8, 4, &[5, 5, 5, 255]);
        let path_uri = format!("file://{}", path_png.display());

        let mut hints = HashMap::new();
        hints.insert("urgency".to_string(), Value::Byte(2));
        hints.insert("resident".to_string(), Value::Boolean(true));
        hints.insert("suppress-sound".to_string(), Value::Boolean(true));
        hints.insert("image-data".to_string(), img_data_var);
        hints.insert("image-path".to_string(), Value::String(path_uri));
        hints.insert("icon_data".to_string(), icon_data_var);

        let (urg, res, suppress_sound, icon) = extract_hints(&hints, app_png.to_str().unwrap());
        assert_eq!(urg, Urgency::Critical);
        assert!(res);
        assert!(suppress_sound);
        assert_eq!(icon, Some((1, 1, Arc::from(vec![9, 8, 7, 255]))));

        // Removing image-data falls back to image-path (file:// stripped).
        hints.remove("image-data");
        hints.remove("suppress-sound");
        let (_, _, suppress_sound, icon) = extract_hints(&hints, app_png.to_str().unwrap());
        assert!(!suppress_sound);
        assert_eq!(icon.as_ref().map(|i| &i.2[..4]), Some(&[1, 2, 3, 255][..]));

        // Removing image-path falls back to app_icon.
        hints.remove("image-path");
        let (_, _, _, icon) = extract_hints(&hints, app_png.to_str().unwrap());
        assert_eq!(icon.as_ref().map(|i| &i.2[..4]), Some(&[4, 5, 6, 255][..]));

        // Empty app_icon falls back to icon_data.
        let (_, _, _, icon) = extract_hints(&hints, "");
        assert_eq!(icon, Some((1, 1, Arc::from(vec![5, 5, 5, 255]))));

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn policy_dnd_and_critical_bypass() {
        let t0 = Instant::now();
        let mut state = NotificationState::default();

        // Active Normal + Critical before DND.
        let id_norm = state.push_or_replace(
            0,
            "app".into(),
            "Norm".into(),
            String::new(),
            Urgency::Normal,
            false,
            vec![],
            None,
            -1,
            t0,
        );
        let id_crit = state.push_or_replace(
            0,
            "app".into(),
            "Crit".into(),
            String::new(),
            Urgency::Critical,
            false,
            vec![],
            None,
            -1,
            t0,
        );
        assert_eq!(state.active.len(), 2);

        // Enabling DND with default critical_bypass_dnd=true prunes Normal, keeps Critical.
        let (changed, pruned) = state.set_dnd(true);
        assert!(changed);
        assert_eq!(pruned, vec![id_norm]);
        assert_eq!(state.active.iter().map(|n| n.id).collect::<Vec<_>>(), vec![id_crit]);

        // Under DND, Normal is suppressed while Critical is admitted.
        let id_norm2 = state.push_or_replace(
            0,
            "app".into(),
            "Norm2".into(),
            String::new(),
            Urgency::Normal,
            false,
            vec![],
            None,
            -1,
            t0,
        );
        let id_crit2 = state.push_or_replace(
            0,
            "app".into(),
            "Crit2".into(),
            String::new(),
            Urgency::Critical,
            false,
            vec![],
            None,
            -1,
            t0,
        );
        assert_eq!(state.active.iter().map(|n| n.id).collect::<Vec<_>>(), vec![id_crit, id_crit2]);
        assert!(state.history.iter().any(|n| n.id == id_norm2));

        // Replacing an active Critical toast with a suppressed Normal toast removes it from active.
        let replaced = state.push_or_replace(
            id_crit2,
            "app".into(),
            "Downgraded".into(),
            String::new(),
            Urgency::Normal,
            false,
            vec![],
            None,
            -1,
            t0,
        );
        assert_eq!(replaced, id_crit2);
        assert_eq!(state.active.iter().map(|n| n.id).collect::<Vec<_>>(), vec![id_crit]);

        // Disabling critical_bypass_dnd prunes remaining Critical and blocks new Critical popups.
        let mut policy = state.policy.clone();
        policy.critical_bypass_dnd = false;
        let (changed, pruned) = state.set_policy(policy);
        assert!(changed);
        assert_eq!(pruned, vec![id_crit]);
        assert!(state.active.is_empty());

        state.push_or_replace(
            0,
            "app".into(),
            "Crit3".into(),
            String::new(),
            Urgency::Critical,
            false,
            vec![],
            None,
            -1,
            t0,
        );
        assert!(state.active.is_empty());
    }

    #[test]
    fn policy_fullscreen_silence_and_pruning() {
        let t0 = Instant::now();
        let mut state = NotificationState::default();

        let id_norm = state.push_or_replace(
            0,
            "app".into(),
            "Normal".into(),
            String::new(),
            Urgency::Normal,
            false,
            vec![],
            None,
            -1,
            t0,
        );
        let id_crit = state.push_or_replace(
            0,
            "app".into(),
            "Critical".into(),
            String::new(),
            Urgency::Critical,
            false,
            vec![],
            None,
            -1,
            t0,
        );

        // With silence_in_fullscreen = false, entering fullscreen keeps Normal active.
        let (changed, pruned) = state.set_fullscreen(true);
        assert!(changed);
        assert!(pruned.is_empty());
        assert_eq!(state.active.len(), 2);

        // Enabling silence_in_fullscreen while fullscreen is active prunes Normal and keeps Critical.
        let mut policy = state.policy.clone();
        policy.silence_in_fullscreen = true;
        let (changed, pruned) = state.set_policy(policy);
        assert!(changed);
        assert_eq!(pruned, vec![id_norm]);
        assert_eq!(state.active.iter().map(|n| n.id).collect::<Vec<_>>(), vec![id_crit]);

        // Leaving fullscreen allows Normal popups again, and re-entering prunes Normal.
        let (changed, pruned) = state.set_fullscreen(false);
        assert!(changed);
        assert!(pruned.is_empty());
        let id_norm2 = state.push_or_replace(
            0,
            "app".into(),
            "Normal 2".into(),
            String::new(),
            Urgency::Normal,
            false,
            vec![],
            None,
            -1,
            t0,
        );
        assert_eq!(state.active.iter().map(|n| n.id).collect::<Vec<_>>(), vec![id_crit, id_norm2]);

        let (changed, pruned) = state.set_fullscreen(true);
        assert!(changed);
        assert_eq!(pruned, vec![id_norm2]);
        assert_eq!(state.active.iter().map(|n| n.id).collect::<Vec<_>>(), vec![id_crit]);
    }

    #[test]
    fn policy_enabled_false_records_history_only() {
        let t0 = Instant::now();
        let mut state = NotificationState::default();

        let id_crit = state.push_or_replace(
            0,
            "app".into(),
            "Active Critical".into(),
            String::new(),
            Urgency::Critical,
            false,
            vec![],
            None,
            -1,
            t0,
        );

        // enabled = false prunes even Critical toasts and caps history at history_limit.
        let (changed, pruned) = state.set_policy(NotificationPolicy {
            enabled: false,
            history_limit: 2,
            ..NotificationPolicy::default()
        });
        assert!(changed);
        assert_eq!(pruned, vec![id_crit]);
        assert!(state.active.is_empty());

        for (summary, urgency) in [("N1", Urgency::Normal), ("C2", Urgency::Critical)] {
            state.push_or_replace(
                0,
                "app".into(),
                summary.into(),
                String::new(),
                urgency,
                false,
                vec![],
                None,
                -1,
                t0,
            );
        }
        assert!(state.active.is_empty());
        assert_eq!(state.history.len(), 2);
        assert_eq!(state.history[0].summary, "C2");
        assert_eq!(state.history[1].summary, "N1");

        // history_limit = 0 truncates existing history and keeps new history empty.
        let (changed, pruned) = state.set_policy(NotificationPolicy {
            enabled: false,
            history_limit: 0,
            ..NotificationPolicy::default()
        });
        assert!(changed);
        assert!(pruned.is_empty());
        assert!(state.history.is_empty());

        state.push_or_replace(
            0,
            "app".into(),
            "Dropped".into(),
            String::new(),
            Urgency::Critical,
            false,
            vec![],
            None,
            -1,
            t0,
        );
        assert!(state.active.is_empty());
        assert!(state.history.is_empty());
    }

    #[test]
    fn policy_custom_timeouts_and_never_expire() {
        let t0 = Instant::now();
        let mut state = NotificationState::default();

        let cfg = crate::config::NotificationsConfig {
            timeout_low_ms: 1_500,
            timeout_normal_ms: 8_000,
            ..Default::default()
        };
        let (changed, _) = state.set_policy(NotificationPolicy::from(&cfg));
        assert!(changed);

        state.push_or_replace(
            0,
            "app".into(),
            "Low".into(),
            String::new(),
            Urgency::Low,
            false,
            vec![],
            None,
            -1,
            t0,
        );
        state.push_or_replace(
            0,
            "app".into(),
            "Normal".into(),
            String::new(),
            Urgency::Normal,
            false,
            vec![],
            None,
            -1,
            t0,
        );
        state.push_or_replace(
            0,
            "app".into(),
            "Explicit".into(),
            String::new(),
            Urgency::Normal,
            false,
            vec![],
            None,
            2_500,
            t0,
        );
        state.push_or_replace(
            0,
            "app".into(),
            "Zero".into(),
            String::new(),
            Urgency::Normal,
            false,
            vec![],
            None,
            0,
            t0,
        );
        state.push_or_replace(
            0,
            "app".into(),
            "Crit".into(),
            String::new(),
            Urgency::Critical,
            false,
            vec![],
            None,
            -1,
            t0,
        );

        assert_eq!(state.active[0].expires_at, Some(t0 + Duration::from_millis(1_500)));
        assert_eq!(state.active[0].timeout_duration, Some(Duration::from_millis(1_500)));
        assert_eq!(state.active[1].expires_at, Some(t0 + Duration::from_millis(8_000)));
        assert_eq!(state.active[1].timeout_duration, Some(Duration::from_millis(8_000)));
        assert_eq!(state.active[2].expires_at, Some(t0 + Duration::from_millis(2_500)));
        assert_eq!(state.active[2].timeout_duration, Some(Duration::from_millis(2_500)));
        assert_eq!(state.active[3].expires_at, None);
        assert_eq!(state.active[3].timeout_duration, None);
        assert_eq!(state.active[4].expires_at, None);
        assert_eq!(state.active[4].timeout_duration, None);

        // Policy timeout of 0 means never expire for that urgency when expire_timeout_ms < 0.
        state.set_policy(NotificationPolicy {
            timeout_low_ms: 0,
            timeout_normal_ms: 0,
            ..NotificationPolicy::default()
        });
        state.push_or_replace(
            0,
            "app".into(),
            "LowNever".into(),
            String::new(),
            Urgency::Low,
            false,
            vec![],
            None,
            -1,
            t0,
        );
        state.push_or_replace(
            0,
            "app".into(),
            "NormNever".into(),
            String::new(),
            Urgency::Normal,
            false,
            vec![],
            None,
            -1,
            t0,
        );
        assert_eq!(state.active[5].expires_at, None);
        assert_eq!(state.active[5].timeout_duration, None);
        assert_eq!(state.active[6].expires_at, None);
        assert_eq!(state.active[6].timeout_duration, None);
    }

    #[test]
    fn push_test_bypasses_dnd_disabled_fullscreen_and_skips_history() {
        let t0 = Instant::now();
        let mut state = NotificationState::default();
        state.set_dnd(true);
        state.set_fullscreen(true);
        state.set_policy(NotificationPolicy {
            enabled: false,
            silence_in_fullscreen: true,
            timeout_normal_ms: 7_500,
            ..NotificationPolicy::default()
        });

        let id = state.push_test(t0);
        assert!(id >= 1);
        assert!(state.history.is_empty());
        assert_eq!(state.active.len(), 1);
        let notif = &state.active[0];
        assert_eq!(notif.id, id);
        assert_eq!(notif.app_name, "Tema Settings");
        assert_eq!(notif.summary, "Test Notification");
        assert_eq!(notif.body, "This is a preview of your notification settings.");
        assert_eq!(notif.urgency, Urgency::Normal);
        assert!(!notif.resident);
        assert!(notif.actions.is_empty());
        assert!(notif.icon_rgba.is_none());
        assert_eq!(notif.created_at, t0);
        assert_eq!(notif.expires_at, Some(t0 + Duration::from_millis(7_500)));
        assert_eq!(notif.timeout_duration, Some(Duration::from_millis(7_500)));
    }

    #[test]
    fn per_app_rules_silent_blocked_bypass_and_pruning() {
        let t0 = Instant::now();
        let mut state = NotificationState::default();
        state.set_policy(NotificationPolicy {
            silence_in_fullscreen: true,
            app_rules: vec![
                NotificationAppRule {
                    app_name: "Slack".into(),
                    mode: NotificationAppMode::Silent,
                    bypass_dnd: true,
                    sound: None,
                },
                NotificationAppRule {
                    app_name: "SpamApp".into(),
                    mode: NotificationAppMode::Blocked,
                    bypass_dnd: true,
                    sound: None,
                },
                NotificationAppRule {
                    app_name: "Calendar".into(),
                    mode: NotificationAppMode::Default,
                    bypass_dnd: true,
                    sound: None,
                },
            ],
            ..NotificationPolicy::default()
        });

        // Blocked drops both popup and history, returns valid non-zero ID, and records seen_apps.
        let blocked_id = state.push_or_replace(
            0,
            "spamapp".into(),
            "Buy now".into(),
            String::new(),
            Urgency::Critical,
            false,
            vec![],
            None,
            -1,
            t0,
        );
        assert!(blocked_id >= 1);
        assert!(state.active.is_empty());
        assert!(state.history.is_empty());

        // Silent records history only (even if bypass_dnd is true).
        let silent_id = state.push_or_replace(
            0,
            "SLACK".into(),
            "Ping".into(),
            String::new(),
            Urgency::Normal,
            false,
            vec![],
            None,
            -1,
            t0,
        );
        assert!(state.active.is_empty());
        assert_eq!(state.history.len(), 1);
        assert_eq!(state.history[0].id, silent_id);

        // Empty/whitespace app_name and push_test are excluded from seen_apps.
        state.push_or_replace(
            0,
            "   ".into(),
            "Anon".into(),
            String::new(),
            Urgency::Normal,
            false,
            vec![],
            None,
            -1,
            t0,
        );
        let test_id = state.push_test(t0);
        assert!(state.dismiss(test_id));

        // Default + bypass_dnd passes through DND and fullscreen silence, while regular apps are suppressed.
        state.set_dnd(true);
        let cal_id = state.push_or_replace(
            0,
            "calendar".into(),
            "Meeting".into(),
            String::new(),
            Urgency::Normal,
            false,
            vec![],
            None,
            -1,
            t0,
        );
        let other_id = state.push_or_replace(
            0,
            "Firefox".into(),
            "Download".into(),
            String::new(),
            Urgency::Normal,
            false,
            vec![],
            None,
            -1,
            t0,
        );
        assert_eq!(state.active.iter().map(|n| n.id).collect::<Vec<_>>(), vec![cal_id]);
        assert!(state.history.iter().any(|n| n.id == other_id));

        state.set_dnd(false);
        state.set_fullscreen(true);
        let cal_id2 = state.push_or_replace(
            0,
            "Calendar".into(),
            "Meeting 2".into(),
            String::new(),
            Urgency::Low,
            false,
            vec![],
            None,
            -1,
            t0,
        );
        let ff_id = state.push_or_replace(
            0,
            "Firefox".into(),
            "Alert".into(),
            String::new(),
            Urgency::Normal,
            false,
            vec![],
            None,
            -1,
            t0,
        );
        assert_eq!(state.active.iter().map(|n| n.id).collect::<Vec<_>>(), vec![cal_id, cal_id2]);
        assert!(state.history.iter().any(|n| n.id == ff_id));

        // Leaving fullscreen admits Firefox; changing policy to Silent/Blocked prunes active toasts.
        state.set_fullscreen(false);
        let ff_active_id = state.push_or_replace(
            0,
            "firefox".into(),
            "Visible".into(),
            String::new(),
            Urgency::Normal,
            false,
            vec![],
            None,
            -1,
            t0,
        );
        assert_eq!(
            state.active.iter().map(|n| n.id).collect::<Vec<_>>(),
            vec![cal_id, cal_id2, ff_active_id]
        );

        let (changed, pruned) = state.set_policy(NotificationPolicy {
            app_rules: vec![
                NotificationAppRule {
                    app_name: "Calendar".into(),
                    mode: NotificationAppMode::Silent,
                    bypass_dnd: false,
                    sound: None,
                },
                NotificationAppRule {
                    app_name: "Firefox".into(),
                    mode: NotificationAppMode::Blocked,
                    bypass_dnd: false,
                    sound: None,
                },
            ],
            ..NotificationPolicy::default()
        });
        assert!(changed);
        assert_eq!(pruned, vec![cal_id, cal_id2, ff_active_id]);
        assert!(state.active.is_empty());

        // seen_apps is case-insensitively deduplicated, skips empty/push_test, and sorts case-insensitively.
        assert_eq!(state.sorted_seen_apps(), vec!["calendar", "Firefox", "SLACK", "spamapp"]);

        // Replacing an active toast with a Blocked app removes it from active without adding history.
        let mut repl_state = NotificationState::default();
        let active_id = repl_state.push_or_replace(
            0,
            "MyApp".into(),
            "Initial".into(),
            String::new(),
            Urgency::Normal,
            false,
            vec![],
            None,
            -1,
            t0,
        );
        assert_eq!(repl_state.active.len(), 1);
        repl_state.set_policy(NotificationPolicy {
            app_rules: vec![NotificationAppRule {
                app_name: "MyApp".into(),
                mode: NotificationAppMode::Blocked,
                bypass_dnd: false,
                sound: None,
            }],
            ..NotificationPolicy::default()
        });
        let returned_id = repl_state.push_or_replace(
            active_id,
            "MyApp".into(),
            "Replaced".into(),
            String::new(),
            Urgency::Normal,
            false,
            vec![],
            None,
            -1,
            t0,
        );
        assert_eq!(returned_id, active_id);
        assert!(repl_state.active.is_empty());

        // seen_apps is capped at MAX_SEEN_APPS, evicting the oldest entry.
        let mut capped = NotificationState::default();
        for i in 0..=MAX_SEEN_APPS {
            capped.record_seen_app(&format!("App{i:02}"));
        }
        assert_eq!(capped.seen_apps.len(), MAX_SEEN_APPS);
        assert!(!capped.seen_apps.iter().any(|a| a == "App00"));
        assert!(capped.seen_apps.iter().any(|a| a == "App64"));
    }

    #[test]
    fn synthesize_chime_presets_and_sound_seq_gating() {
        for (preset, expected_len) in [
            (NotificationSoundPreset::Subtle, 7_200),
            (NotificationSoundPreset::Chime, 12_480),
            (NotificationSoundPreset::Pop, 4_560),
        ] {
            let pcm = synthesize_notification_chime(preset, 70);
            assert_eq!(pcm.len(), expected_len);
            assert!(pcm
                .iter()
                .all(|&s| s.is_finite() && (-1.0..=1.0).contains(&s)));
            assert!(pcm.iter().any(|&s| s.abs() > 0.01));
            assert!(synthesize_notification_chime(preset, 0).is_empty());
        }
        assert!(synthesize_notification_chime(NotificationSoundPreset::Custom, 100).is_empty());

        let t0 = Instant::now();
        let mut state = NotificationState::default();
        assert_eq!(state.sound_seq, 0);
        state.set_policy(NotificationPolicy {
            app_rules: vec![
                NotificationAppRule {
                    app_name: "MutedApp".into(),
                    mode: NotificationAppMode::Default,
                    bypass_dnd: false,
                    sound: Some(false),
                },
                NotificationAppRule {
                    app_name: "SilentApp".into(),
                    mode: NotificationAppMode::Silent,
                    bypass_dnd: false,
                    sound: Some(true),
                },
                NotificationAppRule {
                    app_name: "BlockedApp".into(),
                    mode: NotificationAppMode::Blocked,
                    bypass_dnd: false,
                    sound: Some(true),
                },
                NotificationAppRule {
                    app_name: "LoudApp".into(),
                    mode: NotificationAppMode::Default,
                    bypass_dnd: false,
                    sound: Some(true),
                },
            ],
            ..NotificationPolicy::default()
        });

        // Normal admitted notification increments sound_seq.
        state.push_or_replace_with_sound(
            0,
            "RegularApp".into(),
            "Hello".into(),
            String::new(),
            Urgency::Normal,
            false,
            vec![],
            None,
            -1,
            false,
            t0,
        );
        assert_eq!(state.sound_seq, 1);

        // suppress-sound hint keeps active toast but does not increment sound_seq.
        state.push_or_replace_with_sound(
            0,
            "RegularApp".into(),
            "Quiet".into(),
            String::new(),
            Urgency::Normal,
            false,
            vec![],
            None,
            -1,
            true,
            t0,
        );
        assert_eq!(state.sound_seq, 1);

        // push_test, Blocked, Silent, and app rule sound=Some(false) do not increment sound_seq.
        state.push_test(t0);
        assert_eq!(state.sound_seq, 1);

        for app in ["BlockedApp", "SilentApp", "MutedApp"] {
            state.push_or_replace_with_sound(
                0,
                app.into(),
                "Msg".into(),
                String::new(),
                Urgency::Normal,
                false,
                vec![],
                None,
                -1,
                false,
                t0,
            );
        }
        assert_eq!(state.sound_seq, 1);

        // Admitted notification with sound=Some(true) increments sound_seq.
        state.push_or_replace_with_sound(
            0,
            "LoudApp".into(),
            "Loud".into(),
            String::new(),
            Urgency::Normal,
            false,
            vec![],
            None,
            -1,
            false,
            t0,
        );
        assert_eq!(state.sound_seq, 2);

        // DND suppresses normal notifications (no sound_seq bump), while critical bypasses and bumps.
        state.set_dnd(true);
        state.push_or_replace_with_sound(
            0,
            "LoudApp".into(),
            "Suppressed by DND".into(),
            String::new(),
            Urgency::Normal,
            false,
            vec![],
            None,
            -1,
            false,
            t0,
        );
        assert_eq!(state.sound_seq, 2);

        state.push_or_replace_with_sound(
            0,
            "LoudApp".into(),
            "Critical".into(),
            String::new(),
            Urgency::Critical,
            false,
            vec![],
            None,
            -1,
            false,
            t0,
        );
        assert_eq!(state.sound_seq, 3);
    }

    fn internal_spec(
        replaces_id: u32,
        summary: &str,
        suppress_when_locked: bool,
    ) -> InternalNotificationSpec {
        InternalNotificationSpec {
            replaces_id,
            app_name: "tema-shell".to_string(),
            summary: summary.to_string(),
            body: "Device event".to_string(),
            urgency: Urgency::Normal,
            resident: false,
            actions: vec![NotificationAction {
                key: "open".to_string(),
                label: "Open".to_string(),
            }],
            expire_timeout_ms: -1,
            suppress_when_locked,
            diagnostic: None,
        }
    }

    #[test]
    fn push_internal_respects_lock_and_dnd() {
        let t0 = Instant::now();
        let mut state = NotificationState::default();

        // Suppressed when locked and suppress_when_locked == true.
        assert_eq!(state.push_internal(internal_spec(0, "Suppressed", true), true, t0), None);
        assert!(state.active.is_empty());
        assert!(state.history.is_empty());

        // Allowed when locked if suppress_when_locked == false.
        let id = state
            .push_internal(internal_spec(0, "Allowed Locked", false), true, t0)
            .expect("should post when suppress_when_locked is false");
        assert!(state.is_internal(id));
        assert_eq!(state.active.len(), 1);
        assert_eq!(state.history.len(), 1);

        // Suppressed when DND is enabled (even when unlocked and suppress_when_locked == false).
        state.dnd = true;
        assert_eq!(state.push_internal(internal_spec(0, "DND Blocked", false), false, t0), None);
        assert_eq!(state.active.len(), 1);
        assert_eq!(state.history.len(), 1);
    }

    #[test]
    fn push_internal_critical_bypasses_dnd_when_policy_allows() {
        let t0 = Instant::now();
        let mut state = NotificationState::default();
        state.dnd = true;

        let mut crit = internal_spec(0, "Critical Battery", false);
        crit.urgency = Urgency::Critical;

        // With default critical_bypass_dnd == true, Critical bypasses DND.
        assert!(state.policy.critical_bypass_dnd);
        let id = state
            .push_internal(crit.clone(), false, t0)
            .expect("critical internal toast should bypass DND when policy allows");
        assert!(state.is_internal(id));
        assert_eq!(state.active.len(), 1);
        assert_eq!(state.active[0].urgency, Urgency::Critical);
        assert_eq!(state.history.len(), 1);

        // Normal internal notification is still blocked by DND.
        assert_eq!(state.push_internal(internal_spec(0, "Normal Blocked", false), false, t0), None);
        assert_eq!(state.active.len(), 1);

        // When critical_bypass_dnd == false, Critical is also suppressed by DND.
        state.policy.critical_bypass_dnd = false;
        assert_eq!(state.push_internal(crit.clone(), false, t0), None);
        assert_eq!(state.active.len(), 1);

        // suppress_when_locked still suppresses Critical when locked even if critical_bypass_dnd == true.
        state.policy.critical_bypass_dnd = true;
        crit.suppress_when_locked = true;
        assert_eq!(state.push_internal(crit, true, t0), None);
        assert_eq!(state.active.len(), 1);
    }

    #[test]
    fn push_internal_replaces_existing_internal_toast() {
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(1);
        let mut state = NotificationState::default();

        let id = state
            .push_internal(internal_spec(0, "Initial", true), false, t0)
            .expect("initial internal push");
        assert_eq!(state.active.len(), 1);
        assert_eq!(state.history.len(), 1);

        let replaced = state
            .push_internal(internal_spec(id, "Updated", true), false, t1)
            .expect("replace internal push");
        assert_eq!(replaced, id);
        assert_eq!(state.active.len(), 1);
        assert_eq!(state.active[0].summary, "Updated");
        assert!(state.active[0].internal);
        assert_eq!(state.history.len(), 1);
        assert_eq!(state.history[0].summary, "Updated");
    }

    #[test]
    fn external_dbus_cannot_overwrite_or_close_internal_toast() {
        let t0 = Instant::now();
        let mut state = NotificationState::default();

        let internal_id = state
            .push_internal(internal_spec(0, "Internal Toast", true), false, t0)
            .expect("internal push");
        assert!(state.is_internal(internal_id));

        // External CloseNotification cannot dismiss internal toast.
        assert!(!state.dismiss_external(internal_id));
        assert_eq!(state.active.len(), 1);
        assert_eq!(state.active[0].id, internal_id);

        // External Notify(replaces_id = internal_id) allocates a new ID and leaves internal untouched.
        let ext_id = state.push_or_replace(
            internal_id,
            "evil-app".to_string(),
            "Spoofed".to_string(),
            String::new(),
            Urgency::Normal,
            false,
            vec![],
            None,
            -1,
            t0,
        );
        assert_ne!(ext_id, internal_id);
        assert!(!state.is_internal(ext_id));
        assert_eq!(state.active.len(), 2);
        assert_eq!(state.active[0].id, internal_id);
        assert_eq!(state.active[0].summary, "Internal Toast");
        assert!(state.active[0].internal);
        assert_eq!(state.active[1].id, ext_id);
        assert!(!state.active[1].internal);

        // External toast can still be dismissed externally; internal toast remains.
        assert!(state.dismiss_external(ext_id));
        assert_eq!(state.active.len(), 1);
        assert_eq!(state.active[0].id, internal_id);

        // Dismissing internal toast leaves it in history; external replace still cannot hijack its ID.
        assert!(state.dismiss(internal_id));
        assert!(state.active.is_empty());
        assert!(state.is_internal(internal_id));
        let ext_id2 = state.push_or_replace(
            internal_id,
            "evil-app".to_string(),
            "Spoofed After Dismiss".to_string(),
            String::new(),
            Urgency::Normal,
            false,
            vec![],
            None,
            -1,
            t0,
        );
        assert_ne!(ext_id2, internal_id);
        assert_eq!(
            state
                .history
                .iter()
                .find(|n| n.id == internal_id)
                .unwrap()
                .summary,
            "Internal Toast"
        );
    }

    #[test]
    fn internal_action_registry_resolve_non_resident_removes_all_actions_for_id() {
        let mut reg = InternalActionRegistry::new();
        reg.register(7, vec![("open".to_string(), 10), ("eject".to_string(), 20)]);
        assert!(reg.contains(7));

        assert_eq!(reg.resolve(7, "open", false), Some(10));
        assert!(!reg.contains(7));
        assert_eq!(reg.resolve(7, "eject", false), None);

        // Even an unknown key removes all callbacks for a non-resident toast.
        reg.register(8, vec![("open".to_string(), 30)]);
        assert_eq!(reg.resolve(8, "missing", false), None);
        assert!(!reg.contains(8));
    }

    #[test]
    fn internal_action_registry_resolve_resident_keeps_actions() {
        let mut reg = InternalActionRegistry::new();
        reg.register(11, vec![("retry".to_string(), "Retry"), ("cancel".to_string(), "Cancel")]);

        assert_eq!(reg.resolve(11, "retry", true), Some("Retry"));
        assert!(reg.contains(11));
        assert_eq!(reg.resolve(11, "cancel", true), Some("Cancel"));
        assert!(reg.contains(11));
        assert_eq!(reg.resolve(11, "missing", true), None);
        assert!(reg.contains(11));
    }

    #[test]
    fn internal_action_registry_retain_active_prunes_expired_ids() {
        let mut reg = InternalActionRegistry::new();
        reg.register(1, vec![("a".to_string(), 1)]);
        reg.register(2, vec![("b".to_string(), 2)]);
        reg.register(3, vec![("c".to_string(), 3)]);

        reg.retain_active(&[2, 99]);
        assert!(!reg.contains(1));
        assert!(reg.contains(2));
        assert!(!reg.contains(3));

        reg.remove(2);
        assert!(!reg.contains(2));
    }

    #[test]
    fn internal_action_registry_register_replaces_previous_actions_for_id() {
        let mut reg = InternalActionRegistry::new();
        reg.register(5, vec![("old".to_string(), 1)]);
        reg.register(5, vec![("new".to_string(), 2)]);

        assert_eq!(reg.resolve(5, "old", true), None);
        assert_eq!(reg.resolve(5, "new", true), Some(2));
    }

    #[test]
    fn push_internal_preserves_diagnostic_payload() {
        let t0 = Instant::now();
        let mut state = NotificationState::default();
        let diag = NotificationDiagnostic {
            badge: "CRITICAL".to_string(),
            trigger_label: "TRIGGER".to_string(),
            trigger_value: "PROCHOT · 97°C".to_string(),
            offender_label: "TOP PROCESS".to_string(),
            offender_value: "rustc (192% CPU)".to_string(),
        };

        let mut spec = internal_spec(0, "CPU Thermal Throttling (97°C)", true);
        spec.urgency = Urgency::Critical;
        spec.body = String::new();
        spec.diagnostic = Some(diag.clone());

        let id = state
            .push_internal(spec, false, t0)
            .expect("diagnostic internal toast should post");
        assert_eq!(state.active.len(), 1);
        assert_eq!(state.active[0].id, id);
        assert_eq!(state.active[0].diagnostic.as_ref(), Some(&diag));
        assert_eq!(state.history.len(), 1);
        assert_eq!(state.history[0].diagnostic.as_ref(), Some(&diag));
    }

    #[test]
    fn decode_image_data_hint_downscales_oversized_images_to_128px_arc() {
        // Oversized rectangular image (256x128) downscales preserving aspect ratio -> 128x64.
        let wide_rgba: Vec<u8> = [12u8, 34, 56, 200].repeat(256 * 128);
        let (w, h, rgba) = decode_image_data_hint(256, 128, 256 * 4, true, 8, 4, &wide_rgba)
            .expect("oversized 256x128 image should decode and downscale");
        assert_eq!((w, h), (128, 64));
        assert_eq!(rgba.len(), 128 * 64 * 4);
        assert_eq!(&rgba[..4], &[12, 34, 56, 200]);

        // Small image (32x32) passes through unchanged without resizing.
        let small_rgba: Vec<u8> = [99u8, 88, 77, 255].repeat(32 * 32);
        let (sw, sh, srgba) = decode_image_data_hint(32, 32, 32 * 4, true, 8, 4, &small_rgba)
            .expect("32x32 image should pass through");
        assert_eq!((sw, sh), (32, 32));
        assert_eq!(&*srgba, small_rgba.as_slice());

        // Cloning Notification shares the underlying Arc<[u8]> pixel buffer.
        let t0 = Instant::now();
        let mut state = NotificationState::default();
        state.push_or_replace(
            0,
            "img-app".to_string(),
            "Icon".to_string(),
            String::new(),
            Urgency::Normal,
            false,
            vec![],
            Some((w, h, Arc::clone(&rgba))),
            -1,
            t0,
        );
        let cloned = state.active[0].clone();
        let orig_buf = &state.active[0].icon_rgba.as_ref().unwrap().2;
        let cloned_buf = &cloned.icon_rgba.as_ref().unwrap().2;
        assert!(Arc::ptr_eq(orig_buf, cloned_buf));
        assert!(Arc::ptr_eq(orig_buf, &rgba));
    }

    #[test]
    fn load_icon_hint_downscales_oversized_raster_file_to_128px() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp_dir = std::env::temp_dir().join(format!("tema-notif-icon-cap-test-{nanos}"));
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let big_png = tmp_dir.join("big.png");
        ImageBuffer::from_pixel(256, 256, Rgba([10u8, 20, 30, 255]))
            .save(&big_png)
            .unwrap();

        let uri = format!("file://{}", big_png.display());
        let (w, h, rgba) = load_icon_hint(&uri).expect("oversized PNG should load and downscale");
        assert_eq!((w, h), (MAX_NOTIFICATION_ICON_DIM, MAX_NOTIFICATION_ICON_DIM));
        assert_eq!(
            rgba.len(),
            (MAX_NOTIFICATION_ICON_DIM as usize) * (MAX_NOTIFICATION_ICON_DIM as usize) * 4
        );
        assert_eq!(&rgba[..4], &[10, 20, 30, 255]);

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}
