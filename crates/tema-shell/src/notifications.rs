use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};

use zbus::{OwnedVariant, Variant};

pub const MAX_VISIBLE_TOASTS: usize = 4;
pub const MAX_HISTORY: usize = 50;

pub const CLOSE_REASON_EXPIRED: u32 = 1;
pub const CLOSE_REASON_DISMISSED: u32 = 2;
pub const CLOSE_REASON_CLOSED: u32 = 3;

const DEFAULT_TIMEOUT_LOW_MS: u64 = 4_000;
const DEFAULT_TIMEOUT_NORMAL_MS: u64 = 5_000;
const MAX_IMAGE_DIM: i32 = 4096;
const HINT_ICON_SIZE_PX: u32 = 32;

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
    pub icon_rgba: Option<(u32, u32, Vec<u8>)>,
    pub internal: bool,
    pub created_at: Instant,
    pub expires_at: Option<Instant>,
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
}

/// Combined active toast stack, newest-first history, and Do-Not-Disturb state.
#[derive(Clone, Debug, PartialEq)]
pub struct NotificationState {
    pub active: Vec<Notification>,
    pub history: Vec<Notification>,
    pub dnd: bool,
    next_id: u32,
}

impl Default for NotificationState {
    fn default() -> Self {
        Self {
            active: Vec::new(),
            history: Vec::new(),
            dnd: false,
            next_id: 1,
        }
    }
}

impl NotificationState {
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
        notif.icon_rgba = None;
        if replace {
            self.history.retain(|n| n.id != notif.id);
        }
        self.history.insert(0, notif);
        self.history.truncate(MAX_HISTORY);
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
        icon_rgba: Option<(u32, u32, Vec<u8>)>,
        expire_timeout_ms: i32,
        now: Instant,
    ) -> u32 {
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

        let expires_at = compute_expires_at(urgency, expire_timeout_ms, now);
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
        };

        if !self.dnd {
            self.insert_active(notif.clone(), effective_replaces_id > 0);
        }

        self.record_history(notif, effective_replaces_id > 0);

        id
    }

    /// Post or replace an internal shell notification toast, returning its assigned ID unless suppressed.
    pub fn push_internal(
        &mut self,
        spec: InternalNotificationSpec,
        session_locked: bool,
        now: Instant,
    ) -> Option<u32> {
        if (spec.suppress_when_locked && session_locked) || self.dnd {
            return None;
        }

        let replacing_active = spec.replaces_id > 0
            && self
                .active
                .iter()
                .any(|n| n.id == spec.replaces_id && n.internal);
        let id = if replacing_active { spec.replaces_id } else { self.allocate_id() };

        let expires_at = compute_expires_at(spec.urgency, spec.expire_timeout_ms, now);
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
    Dismiss { id: u32, reason: u32 },
    InvokeAction { id: u32, action_key: String },
    SetDnd(bool),
    ToggleDnd,
    ClearHistory,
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

fn compute_expires_at(urgency: Urgency, expire_timeout_ms: i32, now: Instant) -> Option<Instant> {
    if expire_timeout_ms == 0 {
        return None;
    }
    if expire_timeout_ms > 0 {
        return now.checked_add(Duration::from_millis(expire_timeout_ms as u64));
    }
    match urgency {
        Urgency::Low => now.checked_add(Duration::from_millis(DEFAULT_TIMEOUT_LOW_MS)),
        Urgency::Normal => now.checked_add(Duration::from_millis(DEFAULT_TIMEOUT_NORMAL_MS)),
        Urgency::Critical => None,
    }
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
) -> Option<(u32, u32, Vec<u8>)> {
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

    Some((width as u32, height as u32, rgba))
}

fn unwrap_variant<'a, 'b>(mut v: &'a Variant<'b>) -> &'a Variant<'b> {
    while let Variant::Variant(inner) = v {
        v = inner.as_ref();
    }
    v
}

fn decode_image_data_variant(v: &OwnedVariant) -> Option<(u32, u32, Vec<u8>)> {
    let Variant::Structure(structure) = unwrap_variant(v) else {
        return None;
    };
    let fields = structure.fields();
    if fields.len() < 7 {
        return None;
    }

    let width = i32::try_from(unwrap_variant(&fields[0])).ok()?;
    let height = i32::try_from(unwrap_variant(&fields[1])).ok()?;
    let rowstride = i32::try_from(unwrap_variant(&fields[2])).ok()?;
    let has_alpha = bool::try_from(unwrap_variant(&fields[3])).ok()?;
    let bits_per_sample = i32::try_from(unwrap_variant(&fields[4])).ok()?;
    let channels = i32::try_from(unwrap_variant(&fields[5])).ok()?;

    let data: Vec<u8> = match unwrap_variant(&fields[6]) {
        Variant::Array(arr) => arr
            .iter()
            .map(|elem| u8::try_from(unwrap_variant(elem)).ok())
            .collect::<Option<Vec<u8>>>()?,
        other => other
            .try_to_owned()
            .ok()
            .and_then(|ov| Vec::<u8>::try_from(ov).ok())?,
    };

    decode_image_data_hint(width, height, rowstride, has_alpha, bits_per_sample, channels, &data)
}

fn load_icon_hint(raw: &str) -> Option<(u32, u32, Vec<u8>)> {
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
    Some((decoded.width, decoded.height, decoded.rgba))
}

/// Extract `(urgency, resident, icon_rgba)` from notification hints and `app_icon`.
///
/// Resolves icon precedence per spec: `image-data` > `image-path` > `app_icon` > `icon_data`.
pub fn extract_hints(
    hints: &HashMap<String, OwnedVariant>,
    app_icon: &str,
) -> (Urgency, bool, Option<(u32, u32, Vec<u8>)>) {
    let urgency = hints
        .get("urgency")
        .and_then(|v| {
            let inner = unwrap_variant(v);
            u8::try_from(inner)
                .ok()
                .or_else(|| u32::try_from(inner).ok().and_then(|n| u8::try_from(n).ok()))
                .or_else(|| i32::try_from(inner).ok().and_then(|n| u8::try_from(n).ok()))
        })
        .map(Urgency::from_u8)
        .unwrap_or_default();

    let resident = hints
        .get("resident")
        .and_then(|v| bool::try_from(unwrap_variant(v)).ok())
        .unwrap_or(false);

    let icon_rgba = hints
        .get("image-data")
        .and_then(decode_image_data_variant)
        .or_else(|| {
            hints
                .get("image-path")
                .and_then(|v| <&str>::try_from(unwrap_variant(v)).ok())
                .and_then(load_icon_hint)
        })
        .or_else(|| load_icon_hint(app_icon))
        .or_else(|| hints.get("icon_data").and_then(decode_image_data_variant));

    (urgency, resident, icon_rgba)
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

    use {
        image::{ImageBuffer, Rgba},
        zbus::wire::{Array, Signature, Structure},
    };

    use super::*;

    fn make_image_variant(
        width: i32,
        height: i32,
        rowstride: i32,
        has_alpha: bool,
        bits_per_sample: i32,
        channels: i32,
        bytes: &[u8],
    ) -> OwnedVariant {
        let mut arr = Array::new(&Signature::U8);
        for &b in bytes {
            arr.append(Variant::U8(b)).unwrap();
        }
        let s = Structure::builder()
            .add_field(width)
            .add_field(height)
            .add_field(rowstride)
            .add_field(has_alpha)
            .add_field(bits_per_sample)
            .add_field(channels)
            .append_field(Variant::Array(arr))
            .build()
            .unwrap();
        Variant::Structure(s).try_to_owned().unwrap()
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
            Some((1, 1, vec![255, 0, 0, 255])),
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
            (2, 2, vec![10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 100, 110, 120, 255])
        );

        // 4-channel RGBA and 4-channel RGBX (!has_alpha forces alpha=255).
        let rgba_bytes = [1, 2, 3, 128];
        assert_eq!(
            decode_image_data_hint(1, 1, 4, true, 8, 4, &rgba_bytes),
            Some((1, 1, vec![1, 2, 3, 128]))
        );
        assert_eq!(
            decode_image_data_hint(1, 1, 4, false, 8, 4, &rgba_bytes),
            Some((1, 1, vec![1, 2, 3, 255]))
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
        hints.insert("urgency".to_string(), Variant::U8(2).try_to_owned().unwrap());
        hints.insert("resident".to_string(), Variant::Bool(true).try_to_owned().unwrap());
        hints.insert("image-data".to_string(), img_data_var);
        hints.insert(
            "image-path".to_string(),
            Variant::from(path_uri.as_str()).try_to_owned().unwrap(),
        );
        hints.insert("icon_data".to_string(), icon_data_var);

        let (urg, res, icon) = extract_hints(&hints, app_png.to_str().unwrap());
        assert_eq!(urg, Urgency::Critical);
        assert!(res);
        assert_eq!(icon, Some((1, 1, vec![9, 8, 7, 255])));

        // Removing image-data falls back to image-path (file:// stripped).
        hints.remove("image-data");
        let (_, _, icon) = extract_hints(&hints, app_png.to_str().unwrap());
        assert_eq!(icon.as_ref().map(|i| &i.2[..4]), Some(&[1, 2, 3, 255][..]));

        // Removing image-path falls back to app_icon.
        hints.remove("image-path");
        let (_, _, icon) = extract_hints(&hints, app_png.to_str().unwrap());
        assert_eq!(icon.as_ref().map(|i| &i.2[..4]), Some(&[4, 5, 6, 255][..]));

        // Empty app_icon falls back to icon_data.
        let (_, _, icon) = extract_hints(&hints, "");
        assert_eq!(icon, Some((1, 1, vec![5, 5, 5, 255])));

        let _ = std::fs::remove_dir_all(&tmp_dir);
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
}
