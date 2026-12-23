# `tema-shell` M7 Plan — Notifications Daemon (`org.freedesktop.Notifications` 1.2)

Implement the Desktop Notifications Specification 1.2 D-Bus server (`org.freedesktop.Notifications` at `/org/freedesktop/Notifications`) inside `DbusRuntime`, build the animated overlay toast stack (`ui/notifications.rs`: urgency styling, app/image icons reusing M6's `icons.rs`, action buttons, timeout progress bar, Do-Not-Disturb toggle via `tema-shell ctl toggle-dnd`, and notification history), and wire on-demand toast stack overlay + click/dismiss/timeout handling into `tema-shell`.

## Prerequisites

- Design doc: `docs/plans/TEMA_SHELL_DESIGN.md` (Sections 2.3, D7, D8, and M7).
- Base branch: `tema-shell` after M5b (`zbus 6.8.0` + `dbus.rs`) and M6 (`icons.rs`).

## Read first

- `docs/plans/TEMA_SHELL_DESIGN.md` (M7)
- `crates/tema-shell/src/dbus.rs` (`DbusRuntime`, `DbusSnapshot`)
- `crates/tema-shell/src/icons.rs` (`DecodedIcon`, `load_icon`)
- `crates/tema-shell/src/bin/tema-shell.rs`

## What it is, and what it is not

**What works when M7 is done:**
- `notifications.rs`:
  - `Notification`, `Urgency` (`Low = 0`, `Normal = 1`, `Critical = 2`), `NotificationAction { key, label }`, `NotificationState { active: Vec<Notification>, history: Vec<Notification>, dnd: bool, next_id: u32 }` (with manual `Default` setting `next_id: 1` so ID `0` is never returned!), `NotificationCommand::{Dismiss { id, reason }, InvokeAction { id, action_key }, SetDnd(bool), ToggleDnd, ClearHistory}`.
  - Pure hint decoders: `urgency` (`u8`), `resident` (`bool`), `image-data` / `icon_data` (`(iiibiiay)` → straight `RGBA8` `(u32, u32, Vec<u8>)` supporting unpadded final rows and 3-channel RGB / 4-channel RGBA / 4-channel RGBX), `image-path` / `app_icon` resolution via M6's `icons::load_icon` (stripping `file://` prefix, spec precedence `image-data` > `image-path` > `app_icon` > `icon_data`).
  - Default timeouts (5 s normal, 4 s low, no auto-expire for critical; respects explicit `expire_timeout > 0`, `0` = never expire), newest-first history capped at 50 entries (with `icon_rgba: None` stripped on history clones to avoid copying 50 RGBA buffers per snapshot!), `replaces_id` update in-place.
- `org.freedesktop.Notifications` 1.2 D-Bus server in `dbus.rs`:
  - Exported at `/org/freedesktop/Notifications` **before** requesting `org.freedesktop.Notifications` (`RequestNameFlags::ALLOW_REPLACEMENT | RequestNameFlags::DO_NOT_QUEUE`), sharing `wakeup_write_fd: Option<Arc<OwnedFd>>` so incoming `Notify`/`CloseNotification` wake the UI `poll()` loop immediately.
  - Methods: `GetCapabilities()` (`["body", "actions", "icon-static", "persistence"]`), `Notify(...) -> u32`, `CloseNotification(id)`, `GetServerInformation()` (`("tema-shell", "tema", "0.1.0", "1.2")`).
  - Signals (`#[zbus(signal)]` bodyless associated functions taking `emitter: &SignalEmitter<'_>`): `NotificationClosed(id, reason)` (`1` expired, `2` dismissed, `3` closed by call), `ActionInvoked(id, action_key)`.
- `ui/notifications.rs` (`NotificationStackView`):
  - Renders up to 4 visible toasts (`360 px` logical width) with Clear Navy card styling, urgency accent stripe, icon texture placeholder rects (`icon_rects() -> &[(RectF, u32)]`), app name + summary + body, clickable action buttons (checked **before** toast dismiss rect in `hit_test`), and remaining-time progress bar (taking `now: Instant`).
- `bin/tema-shell.rs`:
  - Maps `NotificationSurface` (`LAYER_OVERLAY`, `Anchor::TOP | Anchor::RIGHT` or `Anchor::BOTTOM | Anchor::RIGHT` respecting bar position & height + 12 px margin, `KB_NONE`, `icon_textures` + `targets` before `swapchain`) **only** when `!dnd && !active.is_empty()` and destroys it immediately when empty.
  - Tracks `pending_expired: HashSet<u32>` so async `Dismiss(EXPIRED)` never spins `poll()` at 0 ms, paces progress bars via `FrameDone` only while expiring toasts exist, and wires `CtlRequest::ToggleDnd`.

**What is out of scope:**
- Notification history viewer inside the Control Center drawer (wired in M8a using M7's `NotificationState::history`).

## Versions

No new crate dependencies.

## Dependency graph

- **Phase 1** (`notifications.rs` data model, hint/image-data parser, state machine + `ui/notifications.rs` toast stack view)
  - Touches: `crates/tema-shell/src/lib.rs`, `crates/tema-shell/src/notifications.rs`, `crates/tema-shell/src/ui/notifications.rs`, `crates/tema-shell/src/ui/mod.rs`
- **Phase 2** (`dbus.rs` `org.freedesktop.Notifications` 1.2 D-Bus server & signals) — depends on Phase 1
  - Touches: `crates/tema-shell/src/dbus.rs`
- **Phase 3** (On-demand `NotificationSurface`, expiration timers, icon textures & `CtlRequest::ToggleDnd` in `bin/tema-shell.rs`) — depends on Phase 2
  - Touches: `crates/tema-shell/src/bin/tema-shell.rs`

---

## Phase 1: Notification model (`notifications.rs`) & toast stack view (`ui/notifications.rs`)

- **Goal:** Implement the pure notification state machine (IDs starting at 1, `replaces_id`, urgency, `image-data` decoder, DND, newest-first history cap, expiration) and `NotificationStackView` layout/hit-testing.
- **Edit:**
  - `crates/tema-shell/src/lib.rs`
  - `crates/tema-shell/src/notifications.rs` (create)
  - `crates/tema-shell/src/ui/notifications.rs` (create)
  - `crates/tema-shell/src/ui/mod.rs`

### Contracts

In `crates/tema-shell/src/notifications.rs`:
- `pub const MAX_VISIBLE_TOASTS: usize = 4;` / `pub const MAX_HISTORY: usize = 50;`
- `pub const CLOSE_REASON_EXPIRED: u32 = 1;` / `CLOSE_REASON_DISMISSED: u32 = 2;` / `CLOSE_REASON_CLOSED: u32 = 3;`
- `pub enum Urgency { Low = 0, Normal = 1, Critical = 2 }`
- `pub struct NotificationAction { pub key: String, pub label: String }`
- `pub struct Notification { pub id: u32, pub app_name: String, pub summary: String, pub body: String, pub urgency: Urgency, pub resident: bool, pub actions: Vec<NotificationAction>, pub icon_rgba: Option<(u32, u32, Vec<u8>)>, pub created_at: Instant, pub expires_at: Option<Instant> }`
- `pub struct NotificationState { pub active: Vec<Notification>, pub history: Vec<Notification>, pub dnd: bool, next_id: u32 }` with manual `impl Default` setting `next_id: 1` (increment via `self.next_id = self.next_id.wrapping_add(1).max(1);`, never returning `0`!).
- `pub enum NotificationCommand { Dismiss { id: u32, reason: u32 }, InvokeAction { id: u32, action_key: String }, SetDnd(bool), ToggleDnd, ClearHistory }`
- `pub fn decode_image_data_hint(width: i32, height: i32, rowstride: i32, has_alpha: bool, bits_per_sample: i32, channels: i32, data: &[u8]) -> Option<(u32, u32, Vec<u8>)>`:
  - Reject `width <= 0 || height <= 0 || width > 4096 || height > 4096 || rowstride <= 0 || bits_per_sample != 8`.
  - Accept `(channels == 3 && !has_alpha)` (RGB → RGBA `a=255`), `(channels == 4 && has_alpha)` (RGBA), and `(channels == 4 && !has_alpha)` (RGBX → RGBA `a=255`); reject all others.
  - Checked math: `row_bytes = (width as usize).checked_mul(channels as usize)?`, require `(rowstride as usize) >= row_bytes`, and require `data.len() >= (height as usize - 1).checked_mul(rowstride as usize)?.checked_add(row_bytes)?` (allowing unpadded final row per GdkPixbuf!).
- `pub fn extract_hints(hints: &HashMap<String, zbus::OwnedVariant>, app_icon: &str) -> (Urgency, bool, Option<(u32, u32, Vec<u8>)>)`: extracts `urgency`, `resident`, and icon with spec precedence `image-data` > `image-path` > `app_icon` > `icon_data` (stripping `file://` prefix before calling `crate::icons::load_icon(..., 32, None)`).
- `pub fn parse_action_pairs(raw: &[String]) -> Vec<NotificationAction>`: pairs `(key, label)` skipping `"default"` or empty labels.
- State rules on `NotificationState`:
  - `push_or_replace(...) -> u32`: if `replaces_id > 0`, replaces matching entry in `active` (or allocates `replaces_id` bumping `next_id` if needed); always inserts a newest-first copy with `icon_rgba: None` at `history[0]` (deduplicating `replaces_id` and truncating to `MAX_HISTORY`); when `self.dnd` is `true`, still records in `history` and skips adding to `active`.
  - `dismiss(id) -> bool`, `expire_due(now) -> Vec<u32>`, `next_expiry(&self, exclude: &HashSet<u32>) -> Option<Instant>`.

In `crates/tema-shell/src/ui/notifications.rs`:
- `pub const TOAST_LOGICAL_W: u32 = 360;`
- `pub enum ToastAction { Dismiss(u32), Invoke { id: u32, key: String } }`
- `pub struct NotificationStackView`:
  - `pub fn new() -> Self` + `impl Default`
  - `pub fn preferred_height(toasts: &[Notification]) -> u32`
  - `pub fn icon_rects(&self) -> &[(RectF, u32)]` (extracted via reserved sentinel `HitId`s stripped from `last_layout.hit_rects`)
  - `pub fn layout(&mut self, config: &ShellConfig, toasts: &[Notification], now: Instant, phys_w: f32, phys_h: f32, scale: f32, text: &mut TextEngine)`
  - `pub fn build_and_render(&mut self, config: &ShellConfig, toasts: &[Notification], now: Instant, phys_w: f32, phys_h: f32, scale: f32, renderer: &mut GlesRenderer, text: &mut TextEngine)`
  - `pub fn hit_test(&self, phys_x: f32, phys_y: f32) -> Option<ToastAction>`: because `LayoutOutput::hit_test` iterates in reverse paint order, action buttons (children painted after card) naturally win over the parent card's `Dismiss(id)` hit rect — verified by unit test!

### Tests

- `notifications_replaces_id_expires_caps_history_and_decodes_image_data`
- `notification_stack_view_layouts_toasts_and_hit_tests_actions_and_dismiss`

### Done when

- `cargo fmt -- --check`, `cargo test -p tema-shell notifications::`, `cargo test -p tema-shell ui::notifications::`, and `cargo check --workspace --bins` pass with 0 warnings.

### Commit

`Add notification state machine, image-data decoder, and NotificationStackView`

---

## Phase 2: `org.freedesktop.Notifications` 1.2 D-Bus server (`dbus.rs`)

- **Goal:** Export `org.freedesktop.Notifications` at `/org/freedesktop/Notifications` on the session bus inside `DbusRuntime` and emit `NotificationClosed` / `ActionInvoked` signals.
- **Edit:**
  - `crates/tema-shell/src/dbus.rs`

### Contracts

- Share `wakeup_write_fd` as `Option<Arc<OwnedFd>>` so the `NotificationsServer` interface wakes the UI thread directly on `Notify` / `CloseNotification`.
- Add `pub notifications: NotificationState` to `DbusSnapshot` and `pub fn send_notification(&self, cmd: NotificationCommand)` to `DbusRuntime`.
- `#[zbus::interface(name = "org.freedesktop.Notifications")]` (all methods take `&self`):
  - `fn get_capabilities(&self) -> Vec<String>` (`["body", "actions", "icon-static", "persistence"]`)
  - `fn get_server_information(&self) -> (String, String, String, String)` (`("tema-shell", "tema", "0.1.0", "1.2")`)
  - `fn notify(&self, app_name: String, replaces_id: u32, app_icon: String, summary: String, body: String, actions: Vec<String>, hints: HashMap<String, zbus::OwnedVariant>, expire_timeout: i32) -> u32`
  - `async fn close_notification(&self, #[zbus(signal_emitter)] emitter: zbus::object_server::SignalEmitter<'_>, id: u32)` (if active, removes and emits `notification_closed(&emitter, id, CLOSE_REASON_CLOSED).await`)
  - Bodyless `#[zbus(signal)]` associated functions (NO `&self`):
    - `async fn notification_closed(emitter: &zbus::object_server::SignalEmitter<'_>, id: u32, reason: u32) -> zbus::Result<()>;`
    - `async fn action_invoked(emitter: &zbus::object_server::SignalEmitter<'_>, id: u32, action_key: &str) -> zbus::Result<()>;`
- Export `/org/freedesktop/Notifications` via `session_conn.object_server().at("/org/freedesktop/Notifications", server).await` **before** `session_conn.request_name_with_flags("org.freedesktop.Notifications", RequestNameFlags::ALLOW_REPLACEMENT | RequestNameFlags::DO_NOT_QUEUE)`.
- Command handling via `session_conn.object_server().interface::<_, NotificationsServer>("/org/freedesktop/Notifications").await` → `iface_ref.signal_emitter()`:
  - `Dismiss { id, reason }`: removes from `active` and emits `notification_closed`.
  - `InvokeAction { id, action_key }`: emits `action_invoked`; if not `resident`, also dismisses and emits `notification_closed(id, CLOSE_REASON_DISMISSED)`.

### Tests

- Extend `dbus::tests::dbus_snapshot_defaults_are_empty_and_absent` to assert `notifications.active.is_empty()`, `notifications.history.is_empty()`, and `!notifications.dnd`.

### Done when

- `cargo fmt -- --check`, `cargo test -p tema-shell dbus::`, and `cargo check --workspace --bins` pass with 0 warnings.

### Commit

`Add org.freedesktop.Notifications 1.2 D-Bus server to DbusRuntime`

---

## Phase 3: On-demand `NotificationSurface` & `ToggleDnd` in `tema-shell`

- **Goal:** Map `NotificationSurface` only while active toasts exist and `!dnd`, drive expiry timers & progress bar frames without busy-looping, upload toast icons, dispatch clicks/dismissals, and wire `CtlRequest::ToggleDnd`.
- **Edit:**
  - `crates/tema-shell/src/bin/tema-shell.rs`

### Steps

1. Track `notif_surface: Option<NotificationSurface>` (`icon_textures: HashMap<u32, GlesTexture>` and `targets` declared before `swapchain`, `frame_pending: bool`, `pointer_pos: Option<(f64, f64)>`, dropped before `gpu` on shutdown) and `pending_expired: HashSet<u32>` (pruned whenever `dbus.drain_wakeup()` runs so async `Dismiss(EXPIRED)` never spins `poll()` at 0 ms!).
2. Wire `CtlRequest::ToggleDnd` → `dbus.send_notification(NotificationCommand::ToggleDnd)`.
3. Map `NotificationSurface` (`LAYER_OVERLAY`, `Anchor::TOP | Anchor::RIGHT` or `Anchor::BOTTOM | Anchor::RIGHT` respecting bar position + `bar_height + 12` px margin, `KB_NONE`) only when `!snap.notifications.dnd && !snap.notifications.active.is_empty()`; resize via `set_layer_size` as toast count changes; destroy immediately when empty.
4. Paint `notif.view.icon_rects()` via `gpu.renderer.draw_texture(...)` using `icon_textures` uploaded from `Notification::icon_rgba`.
5. Include `snap.notifications.next_expiry(&pending_expired)` in `poll()` timeout; request `wl_surface.frame` and redraw on `FrameDone` while any visible toast has `expires_at.is_some()` (stopping when none expire); handle `LayerConfigured`, `LayerClosed`, `FractionalScale`, `BufferReleased`, `PointerEnter`/`Motion`/`Leave`, `PointerButton` (`wl_pointer::BTN_LEFT` → `ToastAction::Dismiss` / `Invoke`), `OutputRemoved`, config hot-reload, and shutdown cleanup before `gpu`.
6. Run full `cargo fmt -- --check`, `cargo test -p tema-ipc`, `cargo test -p tema-shell`, and `cargo build --workspace --bins`.

### Done when

- All tests and workspace binaries build with 0 warnings.

### Commit

`Integrate on-demand notification toast stack and ToggleDnd in tema-shell`
