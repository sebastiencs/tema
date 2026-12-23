# Built-in Idle & Power Management (`[idle]`) Plan

Add built-in multi-stage idle power management and `systemd-logind` sleep/lock hooks directly to `tema`'s `config.toml` under `[idle]`, eliminating the need for external `swayidle` / `hypridle` daemons while keeping `ext_idle_notifier_v1` and `zwp_idle_inhibit_manager_v1` fully functional. This plan delivers: (1) native display dimming (`dim` / `undim`) that multiplies cleanly on top of Night Light's CTM and shader brightness pipeline (working on desktop OLEDs without `brightnessctl` or DDC) plus the `[idle]` TOML schema; (2) the built-in idle policy engine wired into `IdleScheduler`, user activity, idle inhibitors, and live config reload; and (3) `systemd-logind` `PrepareForSleep` (with a `delay` sleep inhibitor FD and 5 s safety cap), `Session.Lock`, and `Session.Unlock` hooks.

**Prerequisites:** Clean checkout on `wip` (`HEAD >= 92bda61`). No new crates or external dependencies.

**Read first:**
- `src/night_light.rs` — `NightBrightness`, `NightLightState::{ctm, linear_matrix}`, `compose_ctm`
- `src/state.rs` — `State::night_light` (L1343), `insert_output` (L5468), `set_output_ctm` (L5820), `apply_effective_output_ctm` (L5844), `sync_night_light_outputs` (L5858)
- `src/drm.rs` — `output_shader_night_light_matrix` (L14865)
- `src/config.rs` — `RuntimeConfig` (L157), `CompositorAction` (L603), `ActionFile` (L637), `ConfigFile` (L687), `reload_from_disk` (L1913), `spawn_shell_command` (L2063), `execute_action` (L2083), `compositor_action_from_file` (L2185)
- `src/scheduler/idle_scheduler.rs` — `IdleDeadlineId` (L31), `IdleScheduler` (L48), `IdleSchedulerAction` (L59), `Model for IdleScheduler` (L182)
- `src/seats.rs` — `note_seat_activity` (L389)
- `src/idle_inhibit.rs` — `refresh` (L77)
- `src/dbus.rs` — `Pending` (L72), `Dbus` (L94), `handle_message` (L541), `handle_signal` (L666), `subscribe_session_signals` (L1039), `DbusAction` (L1143)
- `src/main.rs` — model startup order (L381–L437)

---

## What it is, and what it is not

**When done, this works:**
- `[idle]` section in `config.toml` with:
  - `before_sleep`, `after_sleep`, `on_lock`, `on_unlock` optional actions (`ActionFile` → `CompositorAction`).
  - `[[idle.timeouts]]` array of `{ timeout = <u64 secs>, on_timeout = <ActionFile>, on_resume = <Option<ActionFile>>, ignore_inhibitors = <bool, default false> }`.
- Native `dim` (`{ action = "dim", brightness = 0.3 }`, default `brightness = 0.3`, valid `0.1..=1.0`) and `undim` (`{ action = "undim" }`) actions usable in `[idle]` and keybindings.
- `dim` multiplies on top of Night Light's brightness (both DRM CTM and shader fallback, and works even when Night Light is disabled) without mutating `state.night_light` or its IPC status.
- Any real user activity auto-clears idle dim even if `on_resume` was omitted, runs `on_resume` for all fired timeout stages, and re-arms all timeout deadlines.
- `zwp_idle_inhibit_manager_v1` inhibitors pause timeouts with `ignore_inhibitors = false` and resume them from `now` when released; `ignore_inhibitors = true` timeouts still fire.
- Hot config reload (`reload_from_disk`) updates `[idle]` timeouts and `before_sleep` sleep inhibitor live.
- `systemd-logind` `PrepareForSleep(true)` runs `before_sleep` while holding a `logind` `delay` sleep inhibitor FD (released on child exit/failure or after a 5 s safety cap), `PrepareForSleep(false)` runs `after_sleep`, resets idle timers, and re-acquires the delay inhibitor, and `Session.Lock` / `Session.Unlock` run `on_lock` / `on_unlock`.

**Out of scope:**
- Smooth fade animation for `dim`/`undim` (instant step via CTM/shader; can be added later if desired).
- Built-in lock screen UI (use `swaylock`, `hyprlock`, or Quickshell via `on_lock` / `before_sleep` `spawn`).
- `temactl` IPC subcommands for `idle` status (not needed for MVP).
- Modifying `config.toml.example` (do not touch `config.toml.example`).

---

## Decisions this plan relies on

| ID | Summary |
|---|---|
| D1 | `dim` multiplies on top of Night Light's brightness (CTM & shader) without overwriting `state.night_light`; works whether Night Light is enabled or disabled. |
| D2 | Real user activity auto-clears `state.dim_brightness` when dimmed by an idle timeout (`dimmed_by_idle: true`), even if the `dim` timeout entry did not declare an explicit `on_resume = { action = "undim" }`, while leaving manual `dim`/`undim` keybindings intact across key release. |
| D3 | `[[idle.timeouts]]` obey `zwp_idle_inhibit_manager_v1` by default; per-entry `ignore_inhibitors = true` overrides. |
| D4 | Support all 4 `systemd-logind` hooks: `before_sleep`, `after_sleep`, `on_lock`, `on_unlock`. |
| D5 | `before_sleep` holds a `logind` `Inhibit("sleep", ..., "delay")` FD; released immediately after non-spawn actions, or on `ProcessEvent::{Exited, Failed, Lost}` for `Spawn`, capped at 5 seconds via `IdleScheduler`. |
| D6 | `IdleDeadlineId` becomes a collision-proof enum (`ExtNotification(u64)`, `PolicyTimeout(usize)`, `SleepDelayCap`) so `IdleScheduler` serves protocol notifications, built-in idle timeouts, and the `before_sleep` safety cap on one `TimerFd`. |

---

## Versions

No new dependencies.

---

## Dependency Graph

```
Phase 1 (Dimming + [idle] Config)
   │
   ▼
Phase 2 (Idle Policy Engine + IdleScheduler Integration)
   │
   ▼
Phase 3 (logind Sleep/Lock Hooks + Sleep Delay Inhibitor)
```

Phases run sequentially (Phase 2 depends on `IdleConfig` and `CompositorAction::{Dim, Undim}` from Phase 1; Phase 3 depends on `IdleDeadlineId::SleepDelayCap` and `idle_policy::on_activity` from Phase 2).

| Phase | Files Edited / Created |
|---|---|
| Phase 1 | `src/night_light.rs`, `src/state.rs`, `src/drm.rs`, `src/config.rs` |
| Phase 2 | `src/idle_policy.rs` (new), `src/main.rs`, `src/state.rs`, `src/scheduler/idle_scheduler.rs`, `src/seats.rs`, `src/idle_inhibit.rs`, `src/config.rs` |
| Phase 3 | `src/dbus.rs`, `src/config.rs`, `src/scheduler/idle_scheduler.rs` |

---

## Phase 1: Display Dimming (`dim`/`undim`) & `[idle]` Config Schema

**Goal:** Add display dimming (`dim_brightness` multiplying cleanly over Night Light on both CTM and shader paths) and the `[idle]` / `dim` / `undim` configuration schema and validation.

**Edit:**
- `src/night_light.rs`
- `src/state.rs`
- `src/drm.rs`
- `src/config.rs`

### Contracts

In `src/night_light.rs`:
```rust
/// Default brightness used by `{ action = "dim" }` when `brightness` is omitted.
pub const DEFAULT_DIM_BRIGHTNESS: NightBrightness = NightBrightness(300); // 0.3

impl NightLightState {
    /// Effective sRGB-space CTM combining Night Light (if enabled) with an optional
    /// display dim multiplier (`dim_brightness`). Returns `None` when both are identity.
    pub fn effective_ctm(self, dim_brightness: Option<NightBrightness>) -> Option<ColorTransformMatrix>;

    /// Effective linear-space 3x3 matrix for shader fallback combining Night Light (if enabled)
    /// with an optional display dim multiplier (`dim_brightness`). Returns `None` when identity.
    pub fn effective_linear_matrix(self, dim_brightness: Option<NightBrightness>) -> Option<[[f64; 3]; 3]>;
}
```
- Math for `effective_ctm(self, dim)`:
  - Base sRGB gains: if `self.enabled`, `kelvin_to_srgb(self.temperature)` scaled by `self.brightness.as_f64()`, else `[1.0, 1.0, 1.0]`.
  - If `let Some(dim) = dim`: multiply each channel by `dim.as_f64()`.
  - If `self.is_noop() && dim.is_none_or(|d| d.as_per_mille() == 1000)`: return `None`.
  - Otherwise return `Some(ColorTransformMatrix { values: [r, 0.0, 0.0, 0.0, g, 0.0, 0.0, 0.0, b] })` (cast to `f32`, matching `Self::ctm` in `src/night_light.rs:121`).
- Math for `effective_linear_matrix(self, dim)`:
  - Base linear gains: if `self.enabled`, `kelvin_to_linear_rgb(self.temperature)` scaled by `srgb_to_linear(self.brightness.as_f64())`, else `[1.0, 1.0, 1.0]`.
  - If `let Some(dim) = dim`: multiply each channel by `srgb_to_linear(dim.as_f64())`.
  - If `self.is_noop() && dim.is_none_or(|d| d.as_per_mille() == 1000)`: return `None`.
  - Otherwise return `Some([[r, 0.0, 0.0], [0.0, g, 0.0], [0.0, 0.0, b]])`.

In `src/state.rs`:
```rust
// On `pub struct State`:
pub dim_brightness: Option<crate::night_light::NightBrightness>,

// On `impl State`:
pub fn effective_night_light_ctm(&self) -> Option<ColorTransformMatrix> {
    self.night_light.effective_ctm(self.dim_brightness)
}

pub fn effective_night_light_linear_matrix(&self) -> Option<[[f64; 3]; 3]> {
    self.night_light.effective_linear_matrix(self.dim_brightness)
}

pub fn set_dim_brightness(
    &mut self,
    brightness: Option<crate::night_light::NightBrightness>,
    dispatcher: &mut crate::runner::Dispatcher,
) {
    let normalized = brightness.filter(|b| b.as_per_mille() < 1000);
    if self.dim_brightness == normalized {
        return;
    }
    self.dim_brightness = normalized;
    self.sync_night_light_outputs(dispatcher);
}
```

In `src/config.rs`:
```rust
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IdleConfig {
    pub before_sleep: Option<CompositorAction>,
    pub after_sleep: Option<CompositorAction>,
    pub on_lock: Option<CompositorAction>,
    pub on_unlock: Option<CompositorAction>,
    pub timeouts: Vec<IdleTimeoutConfig>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdleTimeoutConfig {
    pub timeout_secs: u64,
    pub on_timeout: CompositorAction,
    pub on_resume: Option<CompositorAction>,
    pub ignore_inhibitors: bool,
}

// New variants on `CompositorAction`:
Dim { brightness: crate::night_light::NightBrightness },
Undim,

// New field on `ActionFile`:
#[serde(default)]
brightness: Option<f32>,

// New field on `RuntimeConfig`:
pub idle: IdleConfig,

// New field on `ConfigFile`:
idle: IdleConfigFile,

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct IdleConfigFile {
    before_sleep: Option<ActionFile>,
    after_sleep: Option<ActionFile>,
    on_lock: Option<ActionFile>,
    on_unlock: Option<ActionFile>,
    timeouts: Vec<IdleTimeoutFile>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct IdleTimeoutFile {
    timeout: u64,
    on_timeout: ActionFile,
    #[serde(default)]
    on_resume: Option<ActionFile>,
    #[serde(default)]
    ignore_inhibitors: bool,
}
```

### Steps
1. In `src/night_light.rs`, add `DEFAULT_DIM_BRIGHTNESS` (0.3 = 300 per-mille), `NightLightState::effective_ctm`, and `NightLightState::effective_linear_matrix`. Keep existing `ctm()` and `linear_matrix()` delegating to `effective_ctm(None)` / `effective_linear_matrix(None)` so existing callers/tests stay green.
2. In `src/state.rs`:
   - Add `pub dim_brightness: Option<crate::night_light::NightBrightness>` to `State` (initialized to `None` in `State::new`).
   - Add `effective_night_light_ctm`, `effective_night_light_linear_matrix`, and `set_dim_brightness`.
   - Replace `self.night_light.ctm()` with `self.effective_night_light_ctm()` at all 3 sites: `insert_output`, `set_output_ctm`, and `apply_effective_output_ctm`.
3. In `src/drm.rs`, update `output_shader_night_light_matrix` (L14870) to call `state.effective_night_light_linear_matrix()` instead of `state.night_light.linear_matrix()`.
4. In `src/config.rs`:
   - Add `#[serde(default)] brightness: Option<f32>` to `ActionFile` and reject `brightness` on actions other than `"dim"` (add a helper `reject_brightness(description, action, brightness)?` and pass `brightness` to `unit_action` and `indexed_action`, and call `reject_brightness` in `"spawn"`).
   - In `compositor_action_from_file`:
     - `"dim"` → reject `command` and `index`; parse `brightness` via `match brightness { Some(v) => NightBrightness::from_f32(v).map_err(|_| anyhow!("binding `{description}` action `dim` brightness must be in 0.1..=1.0"))?, None => DEFAULT_DIM_BRIGHTNESS }`; return `Ok(CompositorAction::Dim { brightness })`.
     - `"undim"` → `unit_action` returning `CompositorAction::Undim`.
   - In `execute_action`:
     - `CompositorAction::Dim { brightness } => state.set_dim_brightness(Some(brightness), dispatcher)`
     - `CompositorAction::Undim => state.set_dim_brightness(None, dispatcher)`
   - Add `IdleConfig`, `IdleTimeoutConfig`, `IdleConfigFile`, `IdleTimeoutFile`, and `parse_idle_config(file: IdleConfigFile) -> anyhow::Result<IdleConfig>`:
     - Validate every `IdleTimeoutFile` has `timeout > 0` (else `bail!("idle.timeouts[{idx}].timeout must be greater than 0")`).
     - Parse `before_sleep`, `after_sleep`, `on_lock`, `on_unlock`, `on_timeout`, and `on_resume` via `compositor_action_from_file`.
   - Wire `idle` into `RuntimeConfig::compile` and `RuntimeConfig::defaults_with_path`.

### Tests
- `night_light::tests::effective_ctm_and_linear_matrix_apply_dim_with_and_without_night_light` (verifies: Night Light off + dim 0.3 → `[0.3, 0.3, 0.3]` CTM and `[srgb_to_linear(0.3), ...]` shader; Night Light on at 4000K / 0.8 + dim 0.5 → product of both; dim `1.0` with Night Light off → `None`).
- `state::tests::set_dim_brightness_updates_outputs_without_mutating_night_light` (verifies `state.night_light` fields are unchanged while effective CTM updates and `set_dim_brightness(None)` restores Night Light CTM).
- `config::tests::idle_config_defaults_and_parses_timeouts_and_hooks` (parses all 4 hooks, multiple `[[idle.timeouts]]`, `dim` with explicit & default brightness, `undim`, `ignore_inhibitors`).
- `config::tests::idle_config_rejects_zero_timeout_and_invalid_dim_brightness` (rejects `timeout = 0`, `brightness = 0.05`, `brightness = 1.5`, unknown fields, `brightness` on non-`dim` action).

### Done when
```sh
cargo test --bin tema -- night_light::tests:: state::tests::set_dim_brightness config::tests::idle_config && cargo fmt -- --check
```

**Commit:** `Add display dimming and [idle] configuration schema`

---

## Phase 2: Built-in Idle Policy Engine & `IdleScheduler` Integration

**Goal:** Implement the multi-stage idle timeout engine (`src/idle_policy.rs`) on `IdleScheduler`, wired to user activity, idle inhibitors, startup, and live config reload.

**Edit:**
- `src/idle_policy.rs` (new)
- `src/main.rs`
- `src/state.rs`
- `src/scheduler/idle_scheduler.rs`
- `src/seats.rs`
- `src/idle_inhibit.rs`
- `src/config.rs`

### Contracts

In `src/scheduler/idle_scheduler.rs`:
```rust
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum IdleDeadlineId {
    ExtNotification(u64),
    PolicyTimeout(usize),
    SleepDelayCap,
}

impl IdleDeadlineId {
    pub const fn from_raw(raw: u64) -> Self {
        Self::ExtNotification(raw)
    }

    pub const fn raw(self) -> u64 {
        match self {
            Self::ExtNotification(raw) => raw,
            Self::PolicyTimeout(idx) => idx as u64,
            Self::SleepDelayCap => u64::MAX,
        }
    }
}
```
(Keeping `from_raw` / `raw` preserves existing `ext_idle_notification_v1` and `idle_scheduler` test ergonomics with minimal churn while making all 3 deadline namespaces 100% collision-proof.)

In `src/idle_policy.rs`:
```rust
use std::time::{Duration, Instant};

use crate::{
    config::{execute_action, CompositorAction, IdleTimeoutConfig},
    runner::Dispatcher,
    scheduler::idle_scheduler::{IdleDeadlineId, IdleSchedulerAction},
    seats::SeatId,
    state::State,
};

#[derive(Clone, Debug, Default)]
pub(crate) struct IdlePolicyState {
    entries: Vec<IdleTimeoutEntry>,
    /// True when `state.dim_brightness` was applied by an idle timeout entry (so
    /// `on_activity` auto-undims even without an explicit `on_resume`, without
    /// breaking manual `dim` keybindings on key release).
    dimmed_by_idle: bool,
}

#[derive(Clone, Debug)]
struct IdleTimeoutEntry {
    config: IdleTimeoutConfig,
    deadline: Option<Instant>,
    fired: bool,
}

/// Replace active timeout entries from `state.config.idle.timeouts`, clearing old
/// deadlines and scheduling new ones from `now` (respecting `state.idle_inhibitors_honored`).
pub(crate) fn sync_config(state: &mut State, dispatcher: &mut Dispatcher, now: Instant);

/// Called on real user activity: runs `on_resume` for every fired entry (in order),
/// auto-clears `state.dim_brightness` if still set, and re-arms all entries from `now`.
pub(crate) fn on_activity(state: &mut State, dispatcher: &mut Dispatcher, now: Instant);

/// Called when `state.idle_inhibitors_honored` flips: pauses (`ClearDeadline`) non-ignoring
/// unfired entries when inhibited, or re-arms them from `now` when uninhibited.
pub(crate) fn on_inhibit_changed(state: &mut State, dispatcher: &mut Dispatcher, now: Instant);

/// Called from `IdleScheduler` on `Evaluate`/`Fired`: fires every unfired entry whose
/// `deadline <= now` (and is not currently inhibited unless `ignore_inhibitors`), in index order.
pub(crate) fn evaluate(state: &mut State, dispatcher: &mut Dispatcher, now: Instant);
```

### Steps
1. In `src/scheduler/idle_scheduler.rs`:
   - Change `IdleDeadlineId` from a tuple struct to the 3-variant enum above.
   - Update `SetDeadline` (binding `let now = Instant::now();`), `Evaluate`, and `Fired` handlers in `Model for IdleScheduler` to call `crate::idle_policy::evaluate(state, dispatcher, now)` right after `crate::wayland_objects::ext_idle_notification_v1::evaluate(state, dispatcher, now)`.
   - In `IdleScheduler::process(IdleSchedulerAction::Start)` (after `self.arm(dispatcher)`), call `crate::idle_policy::sync_config(state, dispatcher, Instant::now());` so initial `[idle]` timeouts are scheduled at startup (with no effect when `state.config.idle.timeouts` is empty, preserving `start_with_no_deadlines_leaves_the_timer_disarmed`).
2. Create `src/idle_policy.rs` and declare `mod idle_policy;` in `src/main.rs`:
   - `sync_config(state, dispatcher, now)`:
     - Clear `IdleDeadlineId::PolicyTimeout(i)` for `0..state.idle_policy.entries.len()`.
     - Build new `entries` from `state.config.idle.timeouts.clone()` with `fired: false`, `deadline: None`. Preserve `state.idle_policy.dimmed_by_idle` if `state.dim_brightness.is_some()` (otherwise clear it to `false`).
     - For each `(i, entry)`: if `entry.config.ignore_inhibitors || !state.idle_inhibitors_honored`, set `deadline = Some(now + Duration::from_secs(entry.config.timeout_secs))` and dispatch `IdleSchedulerAction::SetDeadline { id: IdleDeadlineId::PolicyTimeout(i), at }`.
   - `on_activity(state, dispatcher, now)`:
     - Collect `resume_actions: Vec<CompositorAction>` from entries with `entry.fired == true` (setting `entry.fired = false` on each).
     - Re-arm every entry `(i, entry)`:
       - If `entry.config.ignore_inhibitors || !state.idle_inhibitors_honored`: set `deadline = Some(now + Duration::from_secs(entry.config.timeout_secs))` and dispatch `SetDeadline`.
       - Else: set `deadline = None` and dispatch `ClearDeadline`.
     - Execute each collected `resume_actions` via `execute_action(state, dispatcher, SeatId::SEAT0, action)`.
     - If `state.idle_policy.dimmed_by_idle`: set `state.idle_policy.dimmed_by_idle = false;` and if `state.dim_brightness.is_some()`, call `state.set_dim_brightness(None, dispatcher)` (Decision D2: auto-undim idle-triggered dim on activity even when `on_resume` was omitted, without undimming manual `dim` keybindings on key release).
   - `on_inhibit_changed(state, dispatcher, now)`:
     - For each `(i, entry)` where `!entry.config.ignore_inhibitors && !entry.fired`:
       - If `state.idle_inhibitors_honored`: set `entry.deadline = None` and dispatch `ClearDeadline`.
       - Else: set `entry.deadline = Some(now + Duration::from_secs(entry.config.timeout_secs))` and dispatch `SetDeadline`.
   - `evaluate(state, dispatcher, now)`:
     - Collect `(i, action)` for every entry where `!entry.fired`, `entry.deadline.is_some_and(|d| d <= now)`, and `(entry.config.ignore_inhibitors || !state.idle_inhibitors_honored)`.
     - Mark those entries `fired = true`, `deadline = None`, dispatch `ClearDeadline` for each, and then execute each `action` via `execute_action(state, dispatcher, SeatId::SEAT0, action)` (in order, releasing mutable borrow of `state.idle_policy` before calling `execute_action`). If an executed `action` is `CompositorAction::Dim { .. }`, set `state.idle_policy.dimmed_by_idle = true`; if `CompositorAction::Undim`, set `state.idle_policy.dimmed_by_idle = false`.
3. In `src/state.rs`, add `pub(crate) idle_policy: crate::idle_policy::IdlePolicyState` to `State` (initialized to `IdlePolicyState::default()`).
4. In `src/seats.rs`, in `note_seat_activity(state, dispatcher, seat, now)`, call `crate::idle_policy::on_activity(state, dispatcher, now);` once per activity event (avoid double-calling on transient seats by calling it once at the end of `note_seat_activity`).
5. In `src/idle_inhibit.rs`, in `refresh(state, dispatcher, now)`, right after updating `state.idle_notifications` on `state.idle_inhibitors_honored != honored`, call `crate::idle_policy::on_inhibit_changed(state, dispatcher, now);`.
6. In `src/config.rs`, in `reload_from_disk`:
   - Detect `let idle_timeouts_changed = state.config.idle.timeouts != next.idle.timeouts;` before `state.config = next;`.
   - If `idle_timeouts_changed`, call `crate::idle_policy::sync_config(state, dispatcher, std::time::Instant::now());`.

### Tests
- `idle_policy::tests::multi_stage_timeouts_fire_in_order_and_resume_on_activity` (dim at 180s → dpms-off at 300s → spawn at 600s; activity at 350s runs `on_resume` for dim & dpms-off, not spawn, and re-arms all 3).
- `idle_policy::tests::activity_auto_undims_without_explicit_on_resume` (timeout with `Dim` and `on_resume: None`; activity clears `state.dim_brightness` back to `None`; also verifies that manual `execute_action(..., Dim)` is NOT cleared by `on_activity`).
- `idle_policy::tests::inhibitor_pauses_normal_timeouts_but_not_ignore_inhibitors` (honored inhibitor clears normal timeout deadline while `ignore_inhibitors = true` timeout still fires; releasing inhibitor re-arms normal timeout from `now`).
- `idle_policy::tests::config_reload_replaces_deadlines_and_clears_removed_entries` (shrinking/changing `timeouts` clears stale `PolicyTimeout` IDs and schedules new ones).

### Done when
```sh
cargo test --bin tema -- idle_policy:: idle_scheduler:: idle_inhibit:: ext_idle_notifier_v1:: && cargo fmt -- --check
```

**Commit:** `Add built-in multi-stage idle policy engine on IdleScheduler`

---

## Phase 3: `systemd-logind` Hooks (`before_sleep`, `after_sleep`, `on_lock`, `on_unlock`)

**Goal:** Wire `systemd-logind` `PrepareForSleep` (with a `delay` sleep inhibitor FD and 5 s safety cap), `Session.Lock`, and `Session.Unlock` to `[idle]` hooks, including live reload of `before_sleep`.

**Edit:**
- `src/dbus.rs`
- `src/config.rs`
- `src/scheduler/idle_scheduler.rs`

### Contracts

In `src/dbus.rs`:
```rust
const BEFORE_SLEEP_SAFETY_CAP: Duration = Duration::from_secs(5);

// New variant on `Pending` (AddMatch calls reuse `Pending::SubscribeSessionSignals`):
InhibitSleep,

// New fields on `Dbus` (initialized in both `fn init()` and `session_release_tests::dbus_pair`):
sleep_inhibitor_fd: Option<OwnedFd>,
sleep_inhibitor_pending: bool,
before_sleep_token: u64,
active_before_sleep_token: Option<u64>,

// New variants on `DbusAction`:
SyncSleepInhibitor,
BeforeSleepSpawned,
BeforeSleepFinished { token: u64 },
BeforeSleepSafetyTimeout,
```

D-Bus match rule added in `subscribe_session_signals` (sent with `Pending::SubscribeSessionSignals`, matching existing `AddMatch` calls):
```
type='signal',sender='org.freedesktop.login1',path='/org/freedesktop/login1',interface='org.freedesktop.login1.Manager',member='PrepareForSleep'
```
(Session `Lock` and `Unlock` are already covered by the existing `interface='org.freedesktop.login1.Session'` match rule.)

D-Bus `Inhibit` method call:
- Destination: `"org.freedesktop.login1"`
- Object path: `"/org/freedesktop/login1"`
- Interface: `"org.freedesktop.login1.Manager"`
- Member: `"Inhibit"`
- Args: `[Value::String("sleep".into()), Value::String("tema".into()), Value::String("Run before_sleep hook".into()), Value::String("delay".into())]`
- Reply: `fds.len() >= 1 && matches!(msg.get_body(), [Value::UnixFD(_)])` → store `Some(fds.remove(0))` in `self.sleep_inhibitor_fd` (unless `state.config.idle.before_sleep.is_none()` or `self.active_before_sleep_token.is_some()` by the time the reply arrives, in which case drop it immediately).

In `src/scheduler/idle_scheduler.rs`:
- Update `IdleScheduler::expire(&mut self, now: Instant, dispatcher: &mut Dispatcher)` so **every** caller (`arm()`, `Evaluate`, and `Fired`) runs the same expiry logic: before removing due entries, check `let sleep_cap_expired = self.deadlines.get(&IdleDeadlineId::SleepDelayCap).is_some_and(|&at| at <= now);`, remove due entries as before, and if `sleep_cap_expired`, dispatch `crate::dbus::DbusAction::BeforeSleepSafetyTimeout`.

### Steps
1. In `src/dbus.rs`:
   - Add `Pending::InhibitSleep`, the 4 new `Dbus` fields (initialized to `None` / `false` / `0` in both free function `fn init()` and `session_release_tests::dbus_pair`), and the 4 new `DbusAction` variants.
   - In `subscribe_session_signals`, add the `AddMatch` call for `org.freedesktop.login1.Manager.PrepareForSleep` using `Pending::SubscribeSessionSignals`.
   - Add helper `fn sync_sleep_inhibitor(&mut self, state: &State, dispatcher: &mut Dispatcher)`:
     - If `state.config.idle.before_sleep.is_some()`: if `self.sleep_inhibitor_fd.is_none() && !self.sleep_inhibitor_pending && self.active_before_sleep_token.is_none()`, set `self.sleep_inhibitor_pending = true`, build the `Inhibit` method call, call `msg.set_serial(self.next_serial().as_u32())`, add `Value::String("sleep".into())`, `Value::String("tema".into())`, `Value::String("Run before_sleep hook".into())`, `Value::String("delay".into())`, and call `self.send_message(msg, Pending::InhibitSleep, dispatcher)`.
     - Else: drop `self.sleep_inhibitor_fd = None`, clear `self.active_before_sleep_token = None`, and dispatch `IdleSchedulerAction::ClearDeadline { id: IdleDeadlineId::SleepDelayCap }`.
   - Call `self.sync_sleep_inhibitor(state, dispatcher)` on `DbusAction::Start` (after `subscribe_session_signals`) and on `DbusAction::SyncSleepInhibitor`.
   - Update `handle_name_owner_changed(&mut self, state: &State, msg: &Message, dispatcher: &mut Dispatcher)` (and its call site in `handle_signal`): when `name == LOGIN_NAME`, clear `self.sleep_inhibitor_fd = None; self.sleep_inhibitor_pending = false; self.active_before_sleep_token = None;` and dispatch `IdleSchedulerAction::ClearDeadline { id: IdleDeadlineId::SleepDelayCap }` (clearing any stale FD or in-flight sleep hook from the old `logind` instance), update `self.login_owner`, and if `self.login_owner.is_some()`, call `self.sync_sleep_inhibitor(state, dispatcher)`.
   - In `handle_message`:
     - In the `MethodReturn` arm for `Pending::InhibitSleep`: clear `self.sleep_inhibitor_pending = false`; if `fds.len() >= 1 && matches!(msg.get_body(), [Value::UnixFD(_)]) && state.config.idle.before_sleep.is_some() && self.active_before_sleep_token.is_none()`, store `self.sleep_inhibitor_fd = Some(fds.remove(0))`; else drop `fds`.
     - In the `Error` arm for `Some(Pending::InhibitSleep)`: clear `self.sleep_inhibitor_pending = false` and log a warning (`log::warn!("logind Inhibit(sleep) failed: ...")`) so future `sync_sleep_inhibitor` calls can retry.
   - Add helper `is_login_manager_signal(&self, msg: &Message) -> bool`: checks `path == "/org/freedesktop/login1"` and `interface == "org.freedesktop.login1.Manager"`.
   - In `handle_signal`:
     - `Some("PrepareForSleep") if self.is_login_manager_signal(&msg)` → parse `[Value::Boolean(sleeping)]`:
       - If `sleeping`:
         - If `let Some(action) = state.config.idle.before_sleep.clone()`:
           - If `let CompositorAction::Spawn { command } = action`:
             - Increment `self.before_sleep_token += 1`; let `token = self.before_sleep_token; self.active_before_sleep_token = Some(token);`
             - Dispatch `ProcessManagerAction::Spawn(SpawnRequest { program: "sh".into(), args: vec!["-lc".into(), command], env: Vec::new(), fds: Vec::new(), notify: Some(Redispatcher::to::<Dbus>(move |event| match event { ProcessEvent::Spawned { .. } => DbusAction::BeforeSleepSpawned, ProcessEvent::Exited { .. } | ProcessEvent::Failed { .. } | ProcessEvent::Lost => DbusAction::BeforeSleepFinished { token } })) })`.
             - Dispatch `IdleSchedulerAction::SetDeadline { id: IdleDeadlineId::SleepDelayCap, at: Instant::now() + BEFORE_SLEEP_SAFETY_CAP }`.
           - Else (non-spawn action like `PowerOffOutputs`, `Dim`, etc.):
             - Call `crate::config::execute_action(state, dispatcher, SeatId::SEAT0, action);`
             - Drop `self.sleep_inhibitor_fd = None;` immediately.
         - Else: drop `self.sleep_inhibitor_fd = None;`.
       - If `!sleeping` (waking up from suspend):
         - Clear `self.active_before_sleep_token = None;`
         - Dispatch `IdleSchedulerAction::ClearDeadline { id: IdleDeadlineId::SleepDelayCap }`.
         - If `let Some(action) = state.config.idle.after_sleep.clone()`: call `crate::config::execute_action(state, dispatcher, SeatId::SEAT0, action);`.
         - Call `crate::idle_policy::on_activity(state, dispatcher, Instant::now());` (resets idle timers on wake).
         - Call `self.sync_sleep_inhibitor(state, dispatcher);` (re-acquires delay inhibitor for the next sleep cycle).
     - `Some("Lock") if self.is_login_session_signal(&msg)`:
       - If `let Some(action) = state.config.idle.on_lock.clone()`: call `crate::config::execute_action(state, dispatcher, SeatId::SEAT0, action);`.
     - `Some("Unlock") if self.is_login_session_signal(&msg)`:
       - If `let Some(action) = state.config.idle.on_unlock.clone()`: call `crate::config::execute_action(state, dispatcher, SeatId::SEAT0, action);`.
   - In `Model for Dbus`:
     - `DbusAction::SyncSleepInhibitor => self.sync_sleep_inhibitor(state, dispatcher)`
     - `DbusAction::BeforeSleepSpawned => {}`
     - `DbusAction::BeforeSleepFinished { token }` → if `self.active_before_sleep_token == Some(token)`: set `self.active_before_sleep_token = None; self.sleep_inhibitor_fd = None;` and dispatch `IdleSchedulerAction::ClearDeadline { id: IdleDeadlineId::SleepDelayCap }`.
     - `DbusAction::BeforeSleepSafetyTimeout` → if `self.active_before_sleep_token.is_some()`: log warning, set `self.active_before_sleep_token = None; self.sleep_inhibitor_fd = None;`.
2. In `src/scheduler/idle_scheduler.rs`:
   - Change `IdleScheduler::expire(&mut self, now: Instant, dispatcher: &mut Dispatcher)` to check `self.deadlines.get(&IdleDeadlineId::SleepDelayCap).is_some_and(|&at| at <= now)` before retaining remaining deadlines, and dispatch `crate::dbus::DbusAction::BeforeSleepSafetyTimeout` when due. Update all `self.expire(...)` call sites (`arm()`, `Evaluate`, `Fired`, and any unit test calls) to pass `dispatcher`.
3. In `src/config.rs`, in `reload_from_disk`:
   - Detect `let before_sleep_presence_changed = state.config.idle.before_sleep.is_some() != next.idle.before_sleep.is_some();` before `state.config = next;`.
   - If `before_sleep_presence_changed`, dispatch `crate::dbus::DbusAction::SyncSleepInhibitor`.

### Tests (in `dbus::session_release_tests`)
- `dbus::session_release_tests::prepare_for_sleep_spawn_holds_inhibitor_until_exit_or_safety_cap` (verifies `sleep_inhibitor_fd` stays held while `before_sleep` `Spawn` is running, is dropped on `BeforeSleepFinished { token }` with matching token, ignores stale tokens, and is dropped on `BeforeSleepSafetyTimeout`).
- `dbus::session_release_tests::prepare_for_sleep_non_spawn_runs_and_releases_inhibitor_immediately` (verifies `before_sleep = PowerOffOutputs` turns off outputs and drops `sleep_inhibitor_fd` immediately).
- `dbus::session_release_tests::prepare_for_sleep_false_runs_after_sleep_resets_idle_and_reacquires_inhibitor` (verifies `after_sleep` executes, `idle_policy` timers reset, and a new `Inhibit` call is queued).
- `dbus::session_release_tests::session_lock_and_unlock_signals_execute_configured_hooks` (verifies `Lock` and `Unlock` signals from `login_owner` execute `on_lock` / `on_unlock`, and signals from non-`login_owner` are ignored).
- `dbus::session_release_tests::sync_sleep_inhibitor_drops_fd_when_before_sleep_removed` (verifies reload clearing `before_sleep` drops `sleep_inhibitor_fd`).

### Done when
```sh
cargo test --bin tema -- dbus::session_release_tests:: idle_policy:: idle_scheduler:: config::tests::idle_config && cargo fmt -- --check
```

**Commit:** `Add logind sleep and lock hooks with delay sleep inhibitor`
