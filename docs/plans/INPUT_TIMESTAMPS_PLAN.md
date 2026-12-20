# `input-timestamps-unstable-v1`: implementation plan

## Goal

Implement `zwp_input_timestamps_manager_v1` and `zwp_input_timestamps_v1`
(version 1). A client subscribes per `wl_keyboard` or `wl_pointer` (or
`wl_touch`) and then gets one `timestamp(tv_sec_hi, tv_sec_lo, tv_nsec)` right
before each event of that object that carries a `time` argument. Users:
toolkits and games that want sub-millisecond input timing (weston's test
clients, GTK/Qt latency tooling).

Spec: `/usr/share/wayland-protocols/unstable/input-timestamps/input-timestamps-unstable-v1.xml`
(in a toolbox: `/run/host/usr/share/...`).

| Interface | Requests (opcode) | Events (opcode) | Errors |
|---|---|---|---|
| `zwp_input_timestamps_manager_v1` | `destroy` (0, destructor), `get_keyboard_timestamps(id: new_id, keyboard: object<wl_keyboard>)` (1), `get_pointer_timestamps(id, pointer: object<wl_pointer>)` (2), `get_touch_timestamps(id, touch: object<wl_touch>)` (3) | none | none |
| `zwp_input_timestamps_v1` | `destroy` (0, destructor) | `timestamp(tv_sec_hi: uint, tv_sec_lo: uint, tv_nsec: uint)` (0) | none |

Spec points that drive the design:
- The timestamp belongs to "the first subsequent input event carrying a
  timestamp" of the subscribed set. So it is sent immediately before that
  event, once per event, on the same connection.
- It is "in the same clock domain and at least as accurate as" the event's
  32-bit `time`. tema's `time` is CLOCK_MONOTONIC milliseconds (libinput's
  clock), so the timestamp is the same CLOCK_MONOTONIC instant at full
  precision.
- When the `wl_keyboard`/`wl_pointer`/`wl_touch` is invalidated (release), the
  timestamps object becomes **inert** (stays alive, sends nothing, the client
  still destroys it). Destroying the manager does not affect the objects.
- The protocol has no error enum. Invalid object arguments are handled by
  `resolve_or_disconnect` like every object argument in tema.

**Prerequisite:** Phase 0 of `PROTOCOLS_ROUND3_PLAN.md` is done: the generated
types exist and `fake_obj!` in `src/wayland_objects/mod.rs` contains the stubs
`{ zwp_input_timestamps_manager_v1, ZwpInputTimestampsManagerV1 },` and
`{ zwp_input_timestamps_v1, ZwpInputTimestampsV1 },`. This plan runs first in
Track A (worktree `tema-wt-seat`, branch `plan/r3-seat`).

Four phases, in order, one commit each, tree green after each (`cargo build`
with no new warnings, `cargo test`). `src/main.rs` has `#![allow(dead_code)]`,
so functions that are not called yet do not warn; **unused imports do warn**,
so import only what each phase uses (the snippets below do). Every design
choice is made below. If the code differs from this plan (a function is gone,
a signature differs, a block is not near the hinted line), **stop and report**
instead of improvising. Line numbers are hints taken at commit `0e9c9eb`
(before Phase 0); search for the named symbol.

**Multi-seat note.** `MULTI_SEAT_PLAN.md` runs after this plan and moves seat
state into per-seat structs. All subscription storage added here lives in **one
struct**, `crate::input::timestamps::InputTimestampsRegistry`, held in **one
field**, `SeatState::input_timestamps`, and is read only through
`crate::input::timestamps::{send_keyboard_timestamps, send_pointer_timestamps}`.
Moving it to a per-seat struct is moving that one field and changing those two
lookups.

Reference behavior (not code):
- weston `~/github/weston/libweston/input.c` implements it: `send_timestamps_for_input_resource`
  is called right before `wl_pointer_send_motion` (`:609`), `wl_pointer_send_button`
  (`:709`), `wl_pointer_send_axis` and `wl_pointer_send_axis_stop` (`:768`, `:776`;
  one timestamp per axis event), `wl_touch_send_down/up/motion`, and
  `wl_keyboard_send_key` (`:1125`). Gestures and `axis_discrete`/`axis_source`/`frame`
  get none. A released input resource clears the user data, which makes the
  timestamps object inert (`remove_input_resource_from_timestamps`).
- jay and Hyprland do **not** implement this protocol (checked: no
  `input_timestamps` in `~/github/jay/src` or `~/github/Hyprland/src`).
  wlroots, smithay and mutter checkouts in `~/github` do not either (grep).

---

## Generated names (from Phase 0, verify in `src/protocol_generated.rs`)

Expected, from the generator's conventions (compare
`zwp_relative_pointer_manager_v1` at `src/protocol_generated.rs:19981`):

- Modules `protocol_generated::zwp_input_timestamps_manager_v1` and
  `protocol_generated::zwp_input_timestamps_v1`.
- Id types `ZwpInputTimestampsManagerV1Id`, `ZwpInputTimestampsV1Id`.
- `impl Constants for crate::wayland_objects::zwp_input_timestamps_manager_v1::ZwpInputTimestampsManagerV1`
  with `INTERFACE_NAME = "zwp_input_timestamps_manager_v1"`, `INTERFACE_VERSION = 1`;
  same for `crate::wayland_objects::zwp_input_timestamps_v1::ZwpInputTimestampsV1`
  (`"zwp_input_timestamps_v1"`, 1).
- `zwp_input_timestamps_manager_v1::Request::{Destroy, GetKeyboardTimestamps { id: ZwpInputTimestampsV1Id, keyboard: WlKeyboardId }, GetPointerTimestamps { id: ZwpInputTimestampsV1Id, pointer: WlPointerId }, GetTouchTimestamps { id: ZwpInputTimestampsV1Id, touch: WlTouchId }}`
  (opcodes 0, 1, 2, 3; wire order `id` then the object).
- `zwp_input_timestamps_v1::Request::Destroy` (opcode 0).
- `zwp_input_timestamps_v1::Event::Timestamp { tv_sec_hi: u32, tv_sec_lo: u32, tv_nsec: u32 }`
  (opcode 0), with `impl EventWriter for crate::wayland_objects::zwp_input_timestamps_v1::ZwpInputTimestampsV1`.

If a name differs or is missing, stop and report.

---

## Decisions (settled, do not revisit)

**Which events get a timestamp.** Exactly the `wl_pointer` and `wl_keyboard`
events that carry a `time` argument:

| Event | Gets a timestamp |
|---|---|
| `wl_pointer.motion` (also the `motion` that replaces `warp` for pointers older than version 11) | yes |
| `wl_pointer.button` | yes |
| `wl_pointer.axis`, `wl_pointer.axis_stop` | yes, **one per event** (a frame with two axes gets two) |
| `wl_keyboard.key` | yes |
| `wl_pointer.enter/leave/frame/warp/axis_source/axis_discrete/axis_value120/axis_relative_direction`, `wl_keyboard.keymap/enter/leave/modifiers/repeat_info` | no (no `time` argument) |
| `zwp_pointer_gesture_*`, `zwp_relative_pointer_v1`, `wl_data_device.motion`, `zwp_input_method_keyboard_grab_v2.key` | no: not `wl_pointer`/`wl_keyboard` events. A timestamps object can only name a `wl_keyboard`, `wl_pointer` or `wl_touch`, so the IME keyboard grab (its own interface) cannot subscribe. |
| `wl_touch.*` | never sent: tema's `wl_touch` is inert (`src/wayland_objects/wl_touch.rs`, the seat never advertises touch) |

All `time`-carrying `wl_pointer`/`wl_keyboard` events are written in exactly one
place: `Client::handle_seat_event` (`src/clients.rs:1699`), from
`SeatClientEvent::{PointerMotion, PointerWarp, PointerButton, PointerScroll, KeyboardKey}`
(checked: `send_motion`, `send_button`, `send_scroll`, `send_key` of `WlPointer`
/`WlKeyboard` have no other callers). The timestamps are written there, just
before each such event, for that very `wl_pointer`/`wl_keyboard` resource.

**Full-precision time: `InputTime`.** A new `Copy` type in `src/seat.rs`
holds microseconds on CLOCK_MONOTONIC (libinput's resolution; the spec only
requires "at least as accurate" as the millisecond value). Its `msec()` is
`(usec / 1000) as u32`, which is exactly what libinput's
`libinput_event_*_get_time` returns (`us2ms` truncates to `u32`), so libinput
events keep the same wire `time`. The `time` field of
`SeatClientEvent::{PointerMotion, PointerWarp, PointerButton, KeyboardKey}` and
`PointerScrollFrame::time` changes from `u32` to `InputTime`; the wire still
gets `msec()`.

Where the full value comes from:

| Source | Full time |
|---|---|
| libinput motion | `handle_pointer_motion` already receives `time` and `time_usec`; it uses `InputTime::from_msec_and_usec(time, time_usec)` (the usec when it truncates to `time`, else `from_msec(time)`, so the wire `time` never changes) |
| libinput absolute motion, button, key, scroll | `InputTime::from_usec(event.time_usec())` (`PointerEventTrait`/`KeyboardEventTrait::time_usec`, `input` 0.9) through new `*_at` seat entry points |
| `zwp_virtual_keyboard_v1.key` | the client's own ms `time`: `InputTime::from_msec(time)`, i.e. `time * 1_000_000` ns |
| `zwlr_virtual_pointer_v1` | it ignores the client's `time` and uses the compositor clock (ARCHITECTURE 5.4). Motion already passes `monotonic_time_msec()` and `monotonic_time_usec()`, so it gets µs precision when both reads agree; button, absolute motion and scroll pass `monotonic_time_msec()` and get `from_msec` (ms precision) |
| compositor-made events: scene/focus refreshes (`refresh_scene_focus`, `refresh_pointer_focus_only` and the other `monotonic_time_msec()` callers in `src/input/focus.rs`, the cross-surface branch of `pointer_warp`), warps from pointer constraints, synthetic key/button releases on session pause/lock, virtual-keyboard releases on keymap change/destroy | `InputTime::now()` (= `from_usec(monotonic_time_usec())`), µs precision |
| other callers that still pass a `u32` (e.g. `grab.rs` `refresh_pointer_focus(…, time, false)`, tests) | `from_msec(time)` through the `u32` wrappers |

**Compositor clock wraps like libinput (Q1, decided by the coordinator).**
Today `seat::monotonic_time_msec` (`src/seat.rs:2212`) and the private copy in
`src/input/focus.rs:1091` *saturate* at `u32::MAX` (after ~49.7 days of uptime),
while libinput's `time` wraps. Phase 1 makes `seat::monotonic_time_msec` return
`InputTime::now().msec()` (wraps), deletes the input-path private copies in
`focus.rs`, `pointer_lock.rs` and `pointer_confine.rs` (their only callers switch
to `InputTime::now()`), and moves compositor-made input events to
`InputTime::now()`. The other private `monotonic_time_msec` copies
(`src/wayland_objects/wl_display.rs:9`, `wl_surface.rs:66`, `src/cursor.rs:574`,
`src/drm.rs:8497`, `State::monotonic_time_msec` in `src/state.rs:935`) are
**left alone**: they time frame callbacks, cursor animation and DRM, not input
events, so they are out of this protocol's scope (cursor animation already uses
`wrapping_sub`).

`from_msec(ms).msec() == ms` for every `u32`, so the `u32` wrappers change no
wire output; the only wire change of Phase 1 is that compositor-made input
events after ~49.7 days of uptime wrap instead of sticking at `u32::MAX`. The `*_at` entry points are added next to the existing `u32` ones,
which become one-line wrappers: the ~150 existing call sites (mostly tests)
stay unchanged.

**Registry and lifetime.**
- `InputTimestampsRegistry` (new, `src/input/timestamps.rs`) maps
  `Resolved<WlKeyboardId>` and `Resolved<WlPointerId>` to the list of
  `Resolved<ZwpInputTimestampsV1Id>` subscribed to it.
- `get_*_timestamps` with an unknown or deleted object id disconnects (via
  `resolve_or_disconnect`, as `get_relative_pointer` does). Weston instead
  creates an inert object for a resource without user data; tema has no such
  half-dead input object (a released `wl_pointer`/`wl_keyboard` id is deleted),
  so the standard invalid-object handling applies.
- `wl_pointer.release` → `SeatState::unregister_pointer` also drops that
  pointer's subscriptions; same for `wl_keyboard.release` →
  `unregister_keyboard`. The `zwp_input_timestamps_v1` objects stay (inert);
  their later `destroy` is a no-op on the registry and deletes the id.
- `zwp_input_timestamps_v1.destroy` and its `on_client_disconnect` remove the
  object from its list. `SeatState::remove_client` drops every entry of the
  client.
- `get_touch_timestamps` resolves the `wl_touch` (disconnect if unknown) and
  creates an object that is never registered and never sends anything. tema's
  `wl_touch` is inert, so this is spec-conformant.
- The manager's `destroy` only deletes the manager.

**Sandbox allow-list: allowed.** Decided by the coordinator. Timestamps only
refine events the client already receives; they reveal nothing new. Implemented
by adding `"zwp_input_timestamps_manager_v1"` to `SANDBOX_ALLOWED_INTERFACES`
(`src/security_context.rs`) and its generated name to
`the_allow_list_uses_generated_interface_names`.

**Version.** Advertised at version 1 (the only version).

---

## What already exists (reuse, do not rebuild)

- Seat events and their only writer: `pub enum SeatClientEvent` (`src/seat.rs:58`),
  `Client::handle_seat_event` (`src/clients.rs:1699`).
- Time sources: `seat::handle_pointer_motion(state, dispatcher, dx, dy, dx_unaccel, dy_unaccel, time: u32, time_usec: u64)`
  (`src/seat.rs:1687`), `handle_pointer_button(.., button, button_state, time: u32)` (`:1737`),
  `handle_pointer_scroll(.., frame: PointerScrollFrame)` (`:1861`),
  `handle_pointer_motion_absolute(.., x, y, time: u32)` (`:1879`),
  `handle_keyboard_key(.., key, key_state, time: u32)` (`:1997`),
  `seat::refresh_pointer_focus(.., time: u32, send_motion)` (`:2371`, wraps
  `crate::input::refresh_pointer_focus` and adds `update_idle_pointer_cursor`),
  `crate::input::focus::refresh_pointer_focus` (`src/input/focus.rs:705`, re-exported
  in `src/input/mod.rs`), `monotonic_time_msec` / `monotonic_time_usec` (`src/seat.rs:2212`, `:2223`).
- Scroll expansion: `PointerScrollFrame` (`src/seat.rs:217`), `PointerScrollWireEvent`
  (`:228`, `pub(crate)`), `pointer_scroll_protocol_events(version, &frame)` (`:237`, `pub(crate)`),
  `WlPointer::send_scroll` and the private `scroll_wire_event` (`src/wayland_objects/wl_pointer.rs:86`, `:93`).
- Resource registries to mirror: `SeatState::{register_pointer, unregister_pointer, register_relative_pointer, unregister_relative_pointer, register_keyboard, unregister_keyboard, remove_client}`
  (`src/seat.rs:535`, `:545`, `:551`, `:564`, `:646`, `:656`, `:1142`).
- Object with a per-`wl_pointer` registration and `on_client_disconnect`:
  `src/wayland_objects/zwp_relative_pointer_v1.rs`, `zwp_pointer_gesture_hold_v1.rs`;
  manager: `zwp_relative_pointer_manager_v1.rs`.
- Template global + manager tests (Fixture / `request` / `dispatch` / `closed`):
  `src/wayland_objects/zwp_idle_inhibit_manager_v1.rs:105-161`.
- Wire capture in tests: every event is one `IoUringAction::Sendmsg { buffer, .. }`
  queued in order (`ClientDispatcher::send_event`, `src/clients.rs:3716`); buffer
  words are `[object_id, (byte_len << 16) | opcode, args…]` (`RawEvent::into_bytes`,
  `src/clients.rs:4591`). Readers: `Dispatcher::test_for_each_queued_action::<IoUringAction>`
  (`src/runner.rs:330`), example `args()` in `pointer_wire_scale_tests` (`src/clients.rs:6408`).
  Delivering a seat event in a test: `client.process(&mut state, ClientAction::SeatEvent { event }, &mut dispatcher)`
  (needs `crate::runner::Model` in scope), as in `src/wayland_objects/zwp_relative_pointer_v1.rs` tests.
- Test helpers: `test_support::{state_for_tests, test_client_and_dispatcher, fake_focus}`
  (`src/test_support.rs:21`, `:206`, `:259`), `Client::insert_object` (returns
  `(Resolved<Id>, &mut O)`), `Client::resolve`, `Client::contains_object`,
  `WlSurface::new(id, client_id, version)`, `WlSurface::test_map(buffer_object_id, x, y, w, h)`
  (`wl_surface.rs:4093`), `State::register_root_surface` (`src/state.rs:4624`).
- Wire opcodes used in tests: `wl_pointer` motion 2, button 3, axis 4, frame 5,
  axis_source 6, axis_stop 7, warp 11; `wl_keyboard` key 3, modifiers 4;
  `wl_pointer` requests set_cursor 0, release 1; `wl_keyboard` request release 0.

---

## Phase 1: `InputTime`, threaded to the send sites; the compositor clock wraps

**Goal:** every `SeatClientEvent` that becomes a timed `wl_pointer`/`wl_keyboard`
event carries an `InputTime`; libinput supplies microseconds, compositor-made
events use `InputTime::now()`. The wire output is unchanged except that the
compositor's millisecond clock now wraps like libinput's after ~49.7 days of
uptime instead of saturating (Step 5g).

### Step 1. `src/seat.rs`: the type

Insert right **before** `#[derive(Clone, Debug)] pub enum SeatClientEvent {` (`:57`):

```rust
/// Time of one input event, in microseconds on CLOCK_MONOTONIC (libinput's
/// clock and resolution). `wl_pointer` and `wl_keyboard` events carry
/// `msec()`; `zwp_input_timestamps_v1.timestamp` carries the full value.
/// A source that only has milliseconds (virtual devices, compositor-made
/// events) uses `from_msec`, so its full value is `msec * 1_000_000` ns.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InputTime {
    usec: u64,
}

impl InputTime {
    pub const fn from_usec(usec: u64) -> Self {
        Self { usec }
    }

    pub const fn from_msec(msec: u32) -> Self {
        Self { usec: msec as u64 * 1000 }
    }

    /// `usec` when it truncates to `msec`, else `from_msec(msec)`, so the
    /// 32-bit wire time stays exactly what the caller computed.
    pub fn from_msec_and_usec(msec: u32, usec: u64) -> Self {
        let precise = Self::from_usec(usec);
        if precise.msec() == msec {
            precise
        } else {
            Self::from_msec(msec)
        }
    }

    /// Now, on libinput's clock (CLOCK_MONOTONIC) at microsecond resolution.
    pub fn now() -> Self {
        Self::from_usec(monotonic_time_usec())
    }

    pub const fn usec(self) -> u64 {
        self.usec
    }

    /// Milliseconds truncated to 32 bits, like `libinput_event_*_get_time`.
    pub const fn msec(self) -> u32 {
        (self.usec / 1000) as u32
    }

    /// `(tv_sec_hi, tv_sec_lo, tv_nsec)` for `zwp_input_timestamps_v1.timestamp`.
    pub const fn timestamp_parts(self) -> (u32, u32, u32) {
        let secs = self.usec / 1_000_000;
        let nsec = (self.usec % 1_000_000) * 1000;
        ((secs >> 32) as u32, secs as u32, nsec as u32)
    }
}
```

### Step 2. `src/seat.rs`: field types

In `pub enum SeatClientEvent`, change `time: u32,` to `time: InputTime,` in
exactly these four variants: `PointerMotion`, `PointerWarp`, `PointerButton`,
`KeyboardKey`. Leave the gesture variants' `time: u32` alone.

In `pub struct PointerScrollFrame` (`:217`): `pub time: u32,` → `pub time: InputTime,`.

In `pointer_scroll_protocol_events` (`:237`): the two uses `time: frame.time`
(`PointerScrollWireEvent::Axis { time: frame.time, … }` at `:284` and
`PointerScrollWireEvent::Stop { time: frame.time, axis }` at `:292`) become
`time: frame.time.msec()`. `PointerScrollWireEvent` keeps `time: u32`.

### Step 3. `src/input/focus.rs`: `refresh_pointer_focus_at`

3a. Import: `seat::{dispatch_client_event, SeatClientEvent},` (`:9`) →
`seat::{dispatch_client_event, InputTime, SeatClientEvent},`.

3b. Rename `pub(crate) fn refresh_pointer_focus(` (`:705`) to
`pub(crate) fn refresh_pointer_focus_at(`, and its parameter `time: u32,` to
`input_time: InputTime,`. Make the first line of its body:

```rust
    let time = input_time.msec();
```

(the existing `cancel_pointer_gesture_unless_client(state, dispatcher, time, …)`
keeps using `time`). In the body change the three constructions:
- `SeatClientEvent::PointerMotion { time, x, y },` (twice, `:783` and `:805`) →
  `SeatClientEvent::PointerMotion { time: input_time, x, y },`
- `SeatClientEvent::PointerWarp { time, x: new_local.0, y: new_local.1 },` (`:822`) →
  `SeatClientEvent::PointerWarp { time: input_time, x: new_local.0, y: new_local.1 },`

3c. Right above `refresh_pointer_focus_at`, add the old name as a wrapper:

```rust
pub(crate) fn refresh_pointer_focus(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    time: u32,
    send_motion: bool,
) {
    refresh_pointer_focus_at(state, dispatcher, InputTime::from_msec(time), send_motion);
}
```

3d. `src/input/mod.rs`: in the `focus::{ … }` re-export list add
`refresh_pointer_focus_at,` right after `refresh_pointer_focus,`.

### Step 4. `src/seat.rs`: seat entry points

4a. `pub(crate) fn refresh_pointer_focus` (`:2371`): replace the whole function with:

```rust
pub(crate) fn refresh_pointer_focus(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    time: u32,
    send_motion: bool,
) {
    refresh_pointer_focus_at(state, dispatcher, InputTime::from_msec(time), send_motion);
}

pub(crate) fn refresh_pointer_focus_at(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    time: InputTime,
    send_motion: bool,
) {
    crate::input::refresh_pointer_focus_at(state, dispatcher, time, send_motion);
    update_idle_pointer_cursor(state, dispatcher);
}
```

4b. `pub fn handle_pointer_motion` (`:1687`): signature unchanged. Make the
first line of the body (before the `// The focused client receives …` comment):

```rust
    let input_time = InputTime::from_msec_and_usec(time, time_usec);
```

and change its only `refresh_pointer_focus(state, dispatcher, time, true);` line
(`:1729`) to `refresh_pointer_focus_at(state, dispatcher, input_time, true);`.
Everything else (`send_relative_pointer_motion(… time_usec)`,
`refresh_drag_focus(state, dispatcher, time, true)`, the log) is unchanged.

4c. `pub fn handle_pointer_button` (`:1737`): rename to
`pub fn handle_pointer_button_at`, parameter `time: u32,` → `input_time: InputTime,`,
first body line `let time = input_time.msec();`. In the body:
- `refresh_pointer_focus(state, dispatcher, time, false);` (`:1752`) →
  `refresh_pointer_focus_at(state, dispatcher, input_time, false);`
- `SeatClientEvent::PointerButton { serial, time, button, state: button_state },` (`:1845`) →
  `SeatClientEvent::PointerButton { serial, time: input_time, button, state: button_state },`
- every other use of `time` (logs, `finish_pointer_interactive_grab(…, time)`,
  `maybe_dismiss_popup_grab_on_button(…, time)`) stays as is.

Then add the old name right above it:

```rust
pub fn handle_pointer_button(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    button: u32,
    button_state: u32,
    time: u32,
) {
    handle_pointer_button_at(state, dispatcher, button, button_state, InputTime::from_msec(time));
}
```

4d. `pub fn handle_pointer_motion_absolute` (`:1879`): same pattern. Rename to
`handle_pointer_motion_absolute_at`, `time: u32,` → `input_time: InputTime,`,
first body line `let time = input_time.msec();`, and
`refresh_pointer_focus(state, dispatcher, time, true);` (`:1914`) →
`refresh_pointer_focus_at(state, dispatcher, input_time, true);`. Add above it:

```rust
pub fn handle_pointer_motion_absolute(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    x: f64,
    y: f64,
    time: u32,
) {
    handle_pointer_motion_absolute_at(state, dispatcher, x, y, InputTime::from_msec(time));
}
```

4e. `pub fn handle_keyboard_key` (`:1997`): rename to `handle_keyboard_key_at`,
`time: u32,` → `input_time: InputTime,`, first body line
`let time = input_time.msec();`, and
`SeatClientEvent::KeyboardKey { serial, time, key, state: key_state },` (`:2098`) →
`SeatClientEvent::KeyboardKey { serial, time: input_time, key, state: key_state },`.
Add above it:

```rust
pub fn handle_keyboard_key(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    key: u32,
    key_state: u32,
    time: u32,
) {
    handle_keyboard_key_at(state, dispatcher, key, key_state, InputTime::from_msec(time));
}
```

(`time` inside `_at` still feeds the logs and `forward_hardware_key`.)

### Step 5. Other constructors

5a. `src/input/pointer_confine.rs` `pub(crate) fn warp_pointer` (`:313`): in
`SeatClientEvent::PointerWarp { time: monotonic_time_msec(), … }` (`:326`) use
`time: crate::seat::InputTime::now(),`. Then delete the private
`fn monotonic_time_msec() -> u32 { … }` (`:342-348`); it has no other caller.

5b. `src/input/pointer_lock.rs` `fn warp_pointer` (`:305`):
`SeatClientEvent::PointerWarp { time: monotonic_time_msec(), x, y },` (`:319`) →
`SeatClientEvent::PointerWarp { time: crate::seat::InputTime::now(), x, y },`.
Then delete the private `fn monotonic_time_msec() -> u32 { … }` (`:347-353`); it
has no other caller.

5c. `src/wayland_objects/zwp_virtual_keyboard_v1.rs`:
- `fn release_pressed` (`:55`): `let time = monotonic_time_msec();` (`:64`) →
  `let time = seat::InputTime::now();`. The construction
  `seat::SeatClientEvent::KeyboardKey { serial, time, key, state: 0 }` (`:70`)
  stays textually the same (now an `InputTime`).
- `Key` arm: `seat::SeatClientEvent::KeyboardKey { serial, time, key, state: key_state }`
  (`:173`) → `seat::SeatClientEvent::KeyboardKey { serial, time: seat::InputTime::from_msec(time), key, state: key_state }`
  (the client's own millisecond time).
- Import (`:15`): `seat::{self, monotonic_time_msec},` → `seat,` (no other use of
  `monotonic_time_msec` in that file).

5d. `src/wayland_objects/zwlr_virtual_pointer_v1.rs` `fn take_frame(&mut self, time: u32)`
(`:79`): in the struct literal `time,` → `time: seat::InputTime::from_msec(time),`.
(The module already imports `seat::{self, …}`.)

5e. `src/libinput.rs`:
- Import list `seat::{ self, record_real_input, PointerAxisChange, … }` (`:27`): add `InputTime,`.
- `PointerEvent::MotionAbsolute`: replace the call
  `seat::handle_pointer_motion_absolute(state, dispatcher, x, y, motion.time(),);`
  with `seat::handle_pointer_motion_absolute_at(state, dispatcher, x, y, InputTime::from_usec(motion.time_usec()));`.
  Leave the commented-out log lines alone.
- `PointerEvent::Button`: replace `seat::handle_pointer_button(state, dispatcher, button.button(), button_state, button.time(),);`
  with `seat::handle_pointer_button_at(state, dispatcher, button.button(), button_state, InputTime::from_usec(button.time_usec()));`.
  Keep the `log::debug!` with `button.time()`.
- `KeyboardEvent::Key`: replace `seat::handle_keyboard_key(state, dispatcher, key.key(), key_state, key.time(),);`
  with `seat::handle_keyboard_key_at(state, dispatcher, key.key(), key_state, InputTime::from_usec(key.time_usec()));`.
  Keep the `log::debug!` with `key.time()`.
- `PointerEvent::Motion`: unchanged (it already passes `motion.time()` and `motion.time_usec()`).
- `fn pointer_scroll_frame(time: u32, …)` (`:546`) → `time: InputTime`.
- `fn deliver_pointer_scroll(…, time: u32, …)` (`:693`) → `time: InputTime`; in its
  `log::debug!` replace the last argument `frame.time` with `frame.time.msec()`.
- `fn deliver_wheel_scroll` (`:658`) and `fn deliver_smooth_scroll` (`:674`): the
  argument `event.time(),` → `InputTime::from_usec(event.time_usec()),`.
- Test helper `fn frame(…)` in the libinput test module (`:764`):
  `pointer_scroll_frame(12, …)` → `pointer_scroll_frame(crate::seat::InputTime::from_msec(12), …)`.

5f. `src/clients.rs` `handle_seat_event` (`:1699`), wire `time` is now `time.msec()`:
- `PointerMotion` arm: `send_motion(time, x, y, dispatcher)` → `send_motion(time.msec(), x, y, dispatcher)`.
- `PointerWarp` arm: `pointer.send_motion(time, x, y, dispatcher);` → `pointer.send_motion(time.msec(), x, y, dispatcher);`.
- `PointerButton` arm: the `send_button(serial, time, button, button_state, dispatcher)`
  call's `time,` → `time.msec(),`.
- `KeyboardKey` arm: `.send_key(serial, time, key, key_state, dispatcher);` → `.send_key(serial, time.msec(), key, key_state, dispatcher);`.

### Step 5g. Compositor clock: wrap like libinput, full precision

1. `src/seat.rs` `pub(crate) fn monotonic_time_msec` (`:2212`): replace its whole
   body with `InputTime::now().msec()` so it reads:
   ```rust
   /// CLOCK_MONOTONIC milliseconds truncated to 32 bits: wraps like libinput's
   /// event `time` (it used to saturate at `u32::MAX`).
   pub(crate) fn monotonic_time_msec() -> u32 {
       InputTime::now().msec()
   }
   ```
   Keep `monotonic_time_usec` (`:2223`) unchanged.
2. `src/seat.rs` `pub fn gate_for_session_lock` (`:1923`) and
   `pub fn quiesce_for_session_pause` (`:1948`): in each, replace
   `let time = monotonic_time_msec();` with
   ```rust
       let now = InputTime::now();
       let time = now.msec();
   ```
   and in the two loops replace `handle_keyboard_key(state, dispatcher, key, 0, time);`
   with `handle_keyboard_key_at(state, dispatcher, key, 0, now);` and
   `handle_pointer_button(state, dispatcher, button, 0, time);` with
   `handle_pointer_button_at(state, dispatcher, button, 0, now);`.
   `abort_pointer_interactive_grab(state, dispatcher, time)` keeps `time`.
3. `src/seat.rs` `pub fn refresh_scene_focus` (`:2152`):
   `refresh_pointer_focus(state, dispatcher, monotonic_time_msec(), false);` →
   `refresh_pointer_focus_at(state, dispatcher, InputTime::now(), false);`.
4. `src/input/focus.rs`:
   - the four calls `refresh_pointer_focus(state, dispatcher, monotonic_time_msec(), false);`
     (`:208` in `refresh_scene_focus`, `:287`, `:451`, `:554`) →
     `refresh_pointer_focus_at(state, dispatcher, InputTime::now(), false);`;
   - `:214` in `refresh_pointer_focus_only`:
     `crate::seat::refresh_pointer_focus(state, dispatcher, monotonic_time_msec(), false);` →
     `crate::seat::refresh_pointer_focus_at(state, dispatcher, InputTime::now(), false);`;
   - delete the private `fn monotonic_time_msec() -> u32 { … }` (`:1091-1100`); after
     the edits above it has no caller (`:482` already uses `crate::seat::monotonic_time_msec()`
     and stays).
5. `src/input/pointer_warp.rs` (`:153-158`): replace
   ```rust
           crate::input::refresh_pointer_focus(
               state,
               dispatcher,
               crate::seat::monotonic_time_msec(),
               false,
           );
   ```
   with
   ```rust
           crate::input::refresh_pointer_focus_at(
               state,
               dispatcher,
               crate::seat::InputTime::now(),
               false,
           );
   ```
6. Not changed (Q2, decided): `zwlr_virtual_pointer_v1` keeps
   `monotonic_time_msec()` for button, absolute motion and scroll (ms precision;
   it now wraps like everything else). The other private `monotonic_time_msec`
   copies listed under Decisions stay.

### Step 6. Existing tests that build these values

Only these test literals change (the value is wrapped, the asserted wire output
does not change):
- `src/clients.rs` `mod pointer_wire_scale_tests` (`:6394`): add `InputTime` to its
  `seat::{PointerAxisChange, PointerScrollFrame, PointerScrollSource, SeatClientEvent}` import;
  `SeatClientEvent::PointerMotion { time: 9, … }` and `SeatClientEvent::PointerWarp { time: 9, … }`
  → `time: InputTime::from_msec(9)`; `PointerScrollFrame { time: 40, … }` → `time: InputTime::from_msec(40)`.
- `src/seat.rs` `mod xdg_seat_tests` (`:2930`): add `InputTime,` to its `super::{ … }`
  import list; `PointerScrollFrame { time: 10, …` (`:7530`) and `time: 40,` in the three
  `PointerScrollFrame { … }` literals (`:8395`, `:8472`, `:8495`) → `InputTime::from_msec(10)` /
  `InputTime::from_msec(40)`. The `PointerScrollWireEvent::{Axis, Stop} { time: 40, … }`
  literals stay `u32`.
- `src/input/pointer_lock.rs` `mod tests` (`:356`): add `InputTime,` to its
  `seat::{ … }` import; `PointerScrollFrame { time: 22, …` (`:630`) → `time: InputTime::from_msec(22),`.

The list above is exhaustive (checked by grep for every construction of the
four variants and of `PointerScrollFrame`). Run `cargo build --tests`; any other
compile error: stop and report.

### Tests

Append to the end of `src/seat.rs`:

```rust
#[cfg(test)]
mod input_time_tests {
    use super::{
        handle_keyboard_key, handle_keyboard_key_at, handle_pointer_button_at,
        handle_pointer_motion, monotonic_time_msec, InputTime, SeatClientEvent,
    };
    use crate::{
        clients::{Client, ClientAction, ClientId},
        input::{SurfaceFocus, SurfaceFocusPick, SurfaceRect},
        protocol_generated::WlSurfaceId,
        runner::Dispatcher,
        state::{ObjectId, State},
        test_support::{fake_focus, state_for_tests, test_client_and_dispatcher},
        wayland_objects::wl_surface::WlSurface,
    };

    /// 5000 s + 123456 µs.
    const PRECISE: InputTime = InputTime::from_usec(5_000_123_456);

    fn client_got(
        dispatcher: &Dispatcher,
        client: u64,
        wanted: impl Fn(&SeatClientEvent) -> bool,
    ) -> bool {
        dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            ClientId::from_raw(client),
            |action| matches!(action, ClientAction::SeatEvent { event } if wanted(event)),
        )
    }

    /// A mapped root surface of client 3 at (0, 0, 100, 80) with pointer focus,
    /// pointer at (10, 12). Same recipe as `pointer_lock::tests::prepare`.
    fn pointer_on_surface(state: &mut State) -> Client {
        let (mut client, _) = test_client_and_dispatcher(3);
        let (surface, _) = client.insert_object(
            state,
            WlSurface::new(WlSurfaceId::from(4), ClientId::from_raw(3), 6),
        );
        surface
            .try_ref_mut(state)
            .unwrap()
            .test_map(ObjectId::from(40usize), 0, 0, 100, 80);
        state.register_root_surface(surface);
        state.seat.pointer_pos = (10.0, 12.0);
        state.seat.pointer_focus = Some(SurfaceFocusPick {
            target: SurfaceFocus::new(surface),
            rect: SurfaceRect { x: 0, y: 0, width: 100, height: 80 },
        });
        client
    }

    #[test]
    fn msec_truncates_to_32_bits_like_libinput() {
        assert_eq!(PRECISE.msec(), 5_000_123);
        assert_eq!(PRECISE.usec(), 5_000_123_456);
        let wrapped = InputTime::from_usec((u64::from(u32::MAX) + 5) * 1000 + 999);
        assert_eq!(wrapped.msec(), 4);
    }

    #[test]
    fn from_msec_keeps_the_wire_time() {
        for msec in [0, 1, 40, u32::MAX] {
            let time = InputTime::from_msec(msec);
            assert_eq!(time.msec(), msec);
            assert_eq!(time.usec(), u64::from(msec) * 1000);
        }
    }

    #[test]
    fn timestamp_parts_split_seconds_and_nanoseconds() {
        assert_eq!(PRECISE.timestamp_parts(), (0, 5000, 123_456_000));
        let big = InputTime::from_usec(((1u64 << 32) + 7) * 1_000_000 + 250);
        assert_eq!(big.timestamp_parts(), (1, 7, 250_000));
        assert_eq!(InputTime::from_msec(1999).timestamp_parts(), (0, 1, 999_000_000));
    }

    #[test]
    fn from_msec_and_usec_uses_the_usec_only_when_it_matches() {
        assert_eq!(InputTime::from_msec_and_usec(5_000_123, 5_000_123_456), PRECISE);
        assert_eq!(
            InputTime::from_msec_and_usec(77, 5_000_123_456),
            InputTime::from_msec(77)
        );
    }

    #[test]
    fn the_compositor_clock_wraps_like_input_time() {
        // Past 2^32 ms the value wraps (it used to stick at u32::MAX).
        assert_eq!(InputTime::from_usec((u64::from(u32::MAX) + 1) * 1000).msec(), 0);
        assert_eq!(InputTime::from_usec((u64::from(u32::MAX) + 2) * 1000).msec(), 1);
        let before = InputTime::now();
        let msec = monotonic_time_msec();
        let after = InputTime::now();
        assert!(before.usec() <= after.usec());
        assert!(msec.wrapping_sub(before.msec()) <= after.msec().wrapping_sub(before.msec()));
    }

    #[test]
    fn a_key_event_carries_the_full_time() {
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        state.seat.keyboard_focus = Some(fake_focus(ClientId::from_raw(7), WlSurfaceId::from(10)));

        handle_keyboard_key_at(&mut state, &mut dispatcher, 30, 1, PRECISE);
        handle_keyboard_key(&mut state, &mut dispatcher, 31, 1, 77);

        assert!(client_got(&dispatcher, 7, |event| matches!(
            event,
            SeatClientEvent::KeyboardKey { key: 30, time, .. } if *time == PRECISE
        )));
        assert!(client_got(&dispatcher, 7, |event| matches!(
            event,
            SeatClientEvent::KeyboardKey { key: 31, time, .. } if *time == InputTime::from_msec(77)
        )));
    }

    #[test]
    fn a_motion_keeps_the_usec_only_when_it_matches_the_msec() {
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let _client = pointer_on_surface(&mut state);

        handle_pointer_motion(&mut state, &mut dispatcher, 1.0, 0.0, 1.0, 0.0, 5_000_123, 5_000_123_456);
        handle_pointer_motion(&mut state, &mut dispatcher, 1.0, 0.0, 1.0, 0.0, 77, 5_000_123_456);

        assert!(client_got(&dispatcher, 3, |event| matches!(
            event,
            SeatClientEvent::PointerMotion { time, .. } if *time == PRECISE
        )));
        assert!(client_got(&dispatcher, 3, |event| matches!(
            event,
            SeatClientEvent::PointerMotion { time, .. } if *time == InputTime::from_msec(77)
        )));
    }

    #[test]
    fn a_button_carries_the_full_time() {
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let _client = pointer_on_surface(&mut state);

        handle_pointer_button_at(&mut state, &mut dispatcher, 0x111, 1, PRECISE);

        assert!(client_got(&dispatcher, 3, |event| matches!(
            event,
            SeatClientEvent::PointerButton { button: 0x111, state: 1, time, .. } if *time == PRECISE
        )));
    }
}
```

(Button `0x111` (right) as in `pointer_lock::tests::locked_pointer_keeps_relative_motion_buttons_and_scroll`,
which proves this fixture's scene pick hits the surface: `0x110` could start a
decoration action. If `a_button_carries_the_full_time` finds no `PointerButton`
for client 3, stop and report.)

**Fallback for `a_motion_keeps_the_usec_only_when_it_matches_the_msec`:** if it
fails because no `PointerMotion` reaches client 3 at all (the assertion fails
and `client_got(&dispatcher, 3, |e| matches!(e, SeatClientEvent::PointerMotion { .. }))`
is false), delete that one test; `from_msec_and_usec_uses_the_usec_only_when_it_matches`
covers the logic. Then append this line, as its own paragraph, to the end of
the commit message below:
`The seat-level motion-time test was dropped: without outputs the motion fixture yields no PointerMotion.`
If `PointerMotion` events arrive but with another time, that is a real bug:
stop and report.

**Done when:** `cargo build` (no new warnings) and `cargo test` pass; the only
changed files are `src/seat.rs`, `src/input/focus.rs`, `src/input/mod.rs`,
`src/input/pointer_confine.rs`, `src/input/pointer_lock.rs`,
`src/input/pointer_warp.rs`, `src/libinput.rs`, `src/clients.rs`,
`src/wayland_objects/zwp_virtual_keyboard_v1.rs`,
`src/wayland_objects/zwlr_virtual_pointer_v1.rs`; every pre-existing test
passes unchanged apart from the literal wrapping of Step 6.

**Commit** (run `cargo fmt` first; `git add` exactly the files named in "Done when", by name, never `-A`; write the message below to a file and `git commit -F <file>`; no attribution lines; never `--no-verify`):
```
Carry full-precision input times to the seat event writers

Add seat::InputTime (CLOCK_MONOTONIC microseconds; msec() truncates like
libinput). Pointer motion, warp, button, scroll and key events carry it
instead of a u32. libinput absolute motion, buttons, keys and scroll pass
their microsecond time through new *_at seat entry points; relative motion
keeps its usec when it matches the msec.

Compositor-made input events (focus refreshes, constraint warps, synthetic
releases) use InputTime::now(), and seat::monotonic_time_msec now wraps
like libinput instead of saturating at u32::MAX; the private copies in
focus.rs, pointer_lock.rs and pointer_confine.rs are removed. Other wire
times are unchanged.
```

---

## Phase 2: registry, objects and manager (not advertised)

**Goal:** `zwp_input_timestamps_manager_v1` and `zwp_input_timestamps_v1` exist,
subscriptions are stored and cleaned up. The global is not in
`Globals::initialize`, so no client sees it, and no `timestamp` is sent yet.

### Step 1. `src/input/timestamps.rs` (new)

Register it in `src/input/mod.rs`: add `pub(crate) mod timestamps;` right after
`pub(crate) mod resize_zone;`.

```rust
//! `zwp_input_timestamps_v1` subscriptions, per `wl_keyboard` and `wl_pointer`.
//!
//! Everything lives in one struct, `SeatState::input_timestamps`, so a
//! per-seat split moves it whole. `wl_touch` subscriptions are never stored:
//! tema sends no touch events. Releasing a `wl_keyboard`/`wl_pointer` forgets
//! its subscriptions, which leaves their objects inert until the client
//! destroys them.

use std::collections::BTreeMap;

use crate::{
    clients::{ClientId, Resolved},
    protocol_generated::{WlKeyboardId, WlPointerId, ZwpInputTimestampsV1Id},
};

type Subscribers = Vec<Resolved<ZwpInputTimestampsV1Id>>;

#[derive(Debug, Default)]
pub(crate) struct InputTimestampsRegistry {
    keyboards: BTreeMap<Resolved<WlKeyboardId>, Subscribers>,
    pointers: BTreeMap<Resolved<WlPointerId>, Subscribers>,
}

fn add<K: Ord>(
    map: &mut BTreeMap<K, Subscribers>,
    key: K,
    stamps: Resolved<ZwpInputTimestampsV1Id>,
) {
    let list = map.entry(key).or_default();
    if !list.contains(&stamps) {
        list.push(stamps);
    }
}

fn remove<K: Ord>(map: &mut BTreeMap<K, Subscribers>, key: K, stamps: ZwpInputTimestampsV1Id) {
    let Some(list) = map.get_mut(&key) else {
        return;
    };
    list.retain(|registered| registered.wayland_id() != stamps);
    if list.is_empty() {
        map.remove(&key);
    }
}

impl InputTimestampsRegistry {
    pub(crate) fn add_keyboard(
        &mut self,
        keyboard: Resolved<WlKeyboardId>,
        stamps: Resolved<ZwpInputTimestampsV1Id>,
    ) {
        add(&mut self.keyboards, keyboard, stamps);
    }

    pub(crate) fn add_pointer(
        &mut self,
        pointer: Resolved<WlPointerId>,
        stamps: Resolved<ZwpInputTimestampsV1Id>,
    ) {
        add(&mut self.pointers, pointer, stamps);
    }

    pub(crate) fn remove_keyboard(
        &mut self,
        keyboard: Resolved<WlKeyboardId>,
        stamps: ZwpInputTimestampsV1Id,
    ) {
        remove(&mut self.keyboards, keyboard, stamps);
    }

    pub(crate) fn remove_pointer(
        &mut self,
        pointer: Resolved<WlPointerId>,
        stamps: ZwpInputTimestampsV1Id,
    ) {
        remove(&mut self.pointers, pointer, stamps);
    }

    /// The `wl_keyboard` was released: its subscriptions become inert.
    pub(crate) fn forget_keyboard(&mut self, keyboard: Resolved<WlKeyboardId>) {
        self.keyboards.remove(&keyboard);
    }

    /// The `wl_pointer` was released: its subscriptions become inert.
    pub(crate) fn forget_pointer(&mut self, pointer: Resolved<WlPointerId>) {
        self.pointers.remove(&pointer);
    }

    pub(crate) fn forget_client(&mut self, client_id: ClientId) {
        self.keyboards
            .retain(|keyboard, _| keyboard.client_id() != client_id);
        self.pointers
            .retain(|pointer, _| pointer.client_id() != client_id);
    }

    pub(crate) fn for_keyboard(
        &self,
        keyboard: Resolved<WlKeyboardId>,
    ) -> &[Resolved<ZwpInputTimestampsV1Id>] {
        self.keyboards
            .get(&keyboard)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub(crate) fn for_pointer(
        &self,
        pointer: Resolved<WlPointerId>,
    ) -> &[Resolved<ZwpInputTimestampsV1Id>] {
        self.pointers
            .get(&pointer)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.keyboards.is_empty() && self.pointers.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        clients::{ClientId, Resolved},
        protocol_generated::{WlKeyboardId, WlPointerId, ZwpInputTimestampsV1Id},
        state::ObjectId,
    };

    use super::InputTimestampsRegistry;

    fn stamps(client: u64, id: u32, object: usize) -> Resolved<ZwpInputTimestampsV1Id> {
        Resolved::new(
            ClientId::from_raw(client),
            ZwpInputTimestampsV1Id::from(id),
            ObjectId::from(object),
        )
    }

    #[test]
    fn add_is_idempotent_and_remove_drops_the_empty_entry() {
        let mut registry = InputTimestampsRegistry::default();
        let pointer =
            Resolved::new(ClientId::from_raw(1), WlPointerId::from(5), ObjectId::from(1usize));
        let first = stamps(1, 20, 2);
        let second = stamps(1, 21, 3);
        registry.add_pointer(pointer, first);
        registry.add_pointer(pointer, first);
        registry.add_pointer(pointer, second);
        assert_eq!(registry.for_pointer(pointer), &[first, second]);
        registry.remove_pointer(pointer, ZwpInputTimestampsV1Id::from(20));
        assert_eq!(registry.for_pointer(pointer), &[second]);
        registry.remove_pointer(pointer, ZwpInputTimestampsV1Id::from(21));
        assert!(registry.is_empty());
    }

    #[test]
    fn forget_client_keeps_other_clients() {
        let mut registry = InputTimestampsRegistry::default();
        let keyboard_1 =
            Resolved::new(ClientId::from_raw(1), WlKeyboardId::from(5), ObjectId::from(1usize));
        let keyboard_2 =
            Resolved::new(ClientId::from_raw(2), WlKeyboardId::from(5), ObjectId::from(4usize));
        registry.add_keyboard(keyboard_1, stamps(1, 20, 2));
        registry.add_keyboard(keyboard_2, stamps(2, 20, 5));
        registry.forget_client(ClientId::from_raw(1));
        assert!(registry.for_keyboard(keyboard_1).is_empty());
        assert_eq!(registry.for_keyboard(keyboard_2), &[stamps(2, 20, 5)]);
        registry.forget_keyboard(keyboard_2);
        assert!(registry.is_empty());
    }
}
```

### Step 2. `src/seat.rs`: the field and the cleanup hooks

2a. In `pub struct SeatState`, right after
`keyboard_resources: BTreeMap<ClientId, Vec<Resolved<WlKeyboardId>>>,` (`:397`), add:

```rust
    /// `zwp_input_timestamps_v1` subscriptions per `wl_keyboard`/`wl_pointer`.
    pub(crate) input_timestamps: crate::input::timestamps::InputTimestampsRegistry,
```

2b. In `impl Default for SeatState`, right after `keyboard_resources: BTreeMap::default(),`
(`:452`), add `input_timestamps: Default::default(),`.

2c. `pub fn unregister_pointer` (`:545`): add as last line
`self.input_timestamps.forget_pointer(pointer);`.

2d. `pub fn unregister_keyboard` (`:656`): add as last line
`self.input_timestamps.forget_keyboard(keyboard);`.

2e. `pub(crate) fn remove_client` (`:1142`): right after
`self.keyboard_resources.remove(&client_id);` add
`self.input_timestamps.forget_client(client_id);`.

### Step 3. `src/wayland_objects/mod.rs`

- Add `pub mod zwp_input_timestamps_manager_v1;` and `pub mod zwp_input_timestamps_v1;`
  right after `pub mod zwp_input_popup_surface_v2;` (in that order).
- Delete the two stub lines `{ zwp_input_timestamps_manager_v1, ZwpInputTimestampsManagerV1 },`
  and `{ zwp_input_timestamps_v1, ZwpInputTimestampsV1 },` from `fake_obj! { … }`.
  Do not touch the `ext_transient_seat*` stubs.

### Step 4. New file `src/wayland_objects/zwp_input_timestamps_v1.rs`

```rust
//! `zwp_input_timestamps_v1`: one subscription to high-resolution timestamps
//! for a `wl_keyboard`, `wl_pointer` or `wl_touch`. The subscription lives in
//! `SeatState::input_timestamps`; this object only remembers what it is
//! subscribed to so `destroy` can unregister it. A touch subscription is never
//! registered (tema sends no touch events), and a released keyboard or pointer
//! leaves the object inert.

use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    object::{Object, Parser, RequestResult},
    protocol_generated::{
        zwp_input_timestamps_v1, WaylandId, WlKeyboardId, WlPointerId, ZwpInputTimestampsV1Id,
    },
    seat::InputTime,
    state::{GrabbedObject, State},
    wayland_objects::wl_display::WlDisplay,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TimestampsTarget {
    Keyboard(Resolved<WlKeyboardId>),
    Pointer(Resolved<WlPointerId>),
    Touch,
}

#[derive(Debug)]
pub struct ZwpInputTimestampsV1 {
    id: ZwpInputTimestampsV1Id,
    target: TimestampsTarget,
}

impl ZwpInputTimestampsV1 {
    pub(crate) fn new(id: ZwpInputTimestampsV1Id, target: TimestampsTarget) -> Self {
        Self { id, target }
    }

    pub(crate) fn target(&self) -> TimestampsTarget {
        self.target
    }

    /// Sent right before the input event that carries `time`.
    pub(crate) fn send_timestamp(&self, time: InputTime, dispatcher: &mut ClientDispatcher) {
        let (tv_sec_hi, tv_sec_lo, tv_nsec) = time.timestamp_parts();
        self.send_event(
            zwp_input_timestamps_v1::Event::Timestamp { tv_sec_hi, tv_sec_lo, tv_nsec },
            dispatcher,
        );
    }

    fn unregister(&self, state: &mut State) {
        match self.target {
            TimestampsTarget::Keyboard(keyboard) => state
                .seat
                .input_timestamps
                .remove_keyboard(keyboard, self.id),
            TimestampsTarget::Pointer(pointer) => state
                .seat
                .input_timestamps
                .remove_pointer(pointer, self.id),
            TimestampsTarget::Touch => {}
        }
    }
}

impl Object for ZwpInputTimestampsV1 {
    fn id(&self) -> WaylandId {
        self.id.into()
    }

    fn on(
        mut self: GrabbedObject<Self>,
        client: &mut Client,
        state: &mut State,
        req: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        match client.parse::<Self>(req, dispatcher)? {
            zwp_input_timestamps_v1::Request::Destroy => {
                self.unregister(state);
                client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
            }
        }
        Ok(())
    }

    fn on_client_disconnect(
        &mut self,
        _client: &mut Client,
        state: &mut State,
        _dispatcher: &mut ClientDispatcher,
    ) {
        self.unregister(state);
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        clients::{ClientId, Resolved},
        io_uring::model::IoUringAction,
        protocol_generated::{WlPointerId, ZwpInputTimestampsV1Id},
        runner::Dispatcher,
        seat::InputTime,
        state::ObjectId,
        test_support::{state_for_tests, test_client_and_dispatcher},
    };

    use super::{TimestampsTarget, ZwpInputTimestampsV1};

    pub(super) fn messages(dispatcher: &Dispatcher) -> Vec<Vec<u32>> {
        let mut found = Vec::new();
        dispatcher.test_for_each_queued_action::<IoUringAction>(|action| {
            if let IoUringAction::Sendmsg { buffer, .. } = action {
                found.push(
                    buffer
                        .chunks_exact(4)
                        .map(|chunk| u32::from_ne_bytes(chunk.try_into().unwrap()))
                        .collect(),
                );
            }
        });
        found
    }

    #[test]
    fn timestamp_writes_seconds_and_nanoseconds() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(3);
        let pointer =
            Resolved::new(ClientId::from_raw(3), WlPointerId::from(5), ObjectId::from(1usize));
        let (stamps, _) = client.insert_object(
            &mut state,
            ZwpInputTimestampsV1::new(
                ZwpInputTimestampsV1Id::from(20),
                TimestampsTarget::Pointer(pointer),
            ),
        );
        let time = InputTime::from_usec(((1u64 << 32) + 7) * 1_000_000 + 250);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        stamps
            .rref(&state)
            .send_timestamp(time, &mut client_dispatcher);
        drop(client_dispatcher);
        assert_eq!(messages(&dispatcher), vec![vec![20, 20 << 16, 1, 7, 250_000]]);
    }
}
```

### Step 5. New file `src/wayland_objects/zwp_input_timestamps_manager_v1.rs`

```rust
use crate::{
    clients::{Client, ClientDispatcher, RawRequest},
    globals::Global,
    object::{Object, Parser, RequestResult},
    protocol_generated::{
        zwp_input_timestamps_manager_v1, Constants, NewId, WaylandId, WlKeyboardId, WlPointerId,
        WlTouchId, ZwpInputTimestampsManagerV1Id, ZwpInputTimestampsV1Id,
    },
    state::{GrabbedObject, State},
    wayland_objects::{
        wl_display::WlDisplay,
        zwp_input_timestamps_v1::{TimestampsTarget, ZwpInputTimestampsV1},
    },
};

#[derive(Debug)]
pub struct ZwpInputTimestampsManagerV1Global;

impl ZwpInputTimestampsManagerV1Global {
    pub fn new() -> Box<dyn Global> {
        Box::new(Self)
    }
}

impl Global for ZwpInputTimestampsManagerV1Global {
    fn interface(&self) -> (&'static str, u32) {
        (
            ZwpInputTimestampsManagerV1::INTERFACE_NAME,
            ZwpInputTimestampsManagerV1::INTERFACE_VERSION,
        )
    }

    fn bind(
        &mut self,
        client: &mut Client,
        state: &mut State,
        id: NewId,
        _version: u32,
        _dispatcher: &mut ClientDispatcher,
    ) {
        client.insert_object(
            state,
            ZwpInputTimestampsManagerV1 { id: ZwpInputTimestampsManagerV1Id::from(id) },
        );
    }
}

#[derive(Debug)]
pub struct ZwpInputTimestampsManagerV1 {
    id: ZwpInputTimestampsManagerV1Id,
}

impl Object for ZwpInputTimestampsManagerV1 {
    fn id(&self) -> WaylandId {
        self.id.into()
    }

    fn on(
        mut self: GrabbedObject<Self>,
        client: &mut Client,
        state: &mut State,
        req: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        use zwp_input_timestamps_manager_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
            }
            GetKeyboardTimestamps { id, keyboard } => {
                let keyboard =
                    client.resolve_or_disconnect(WlKeyboardId::from(keyboard), state, dispatcher)?;
                let (stamps, _) = client.insert_object(
                    state,
                    ZwpInputTimestampsV1::new(
                        ZwpInputTimestampsV1Id::from(id),
                        TimestampsTarget::Keyboard(keyboard),
                    ),
                );
                state.seat.input_timestamps.add_keyboard(keyboard, stamps);
            }
            GetPointerTimestamps { id, pointer } => {
                let pointer =
                    client.resolve_or_disconnect(WlPointerId::from(pointer), state, dispatcher)?;
                let (stamps, _) = client.insert_object(
                    state,
                    ZwpInputTimestampsV1::new(
                        ZwpInputTimestampsV1Id::from(id),
                        TimestampsTarget::Pointer(pointer),
                    ),
                );
                state.seat.input_timestamps.add_pointer(pointer, stamps);
            }
            GetTouchTimestamps { id, touch } => {
                // tema's wl_touch is inert: the object is valid and never sends.
                let _touch =
                    client.resolve_or_disconnect(WlTouchId::from(touch), state, dispatcher)?;
                client.insert_object(
                    state,
                    ZwpInputTimestampsV1::new(
                        ZwpInputTimestampsV1Id::from(id),
                        TimestampsTarget::Touch,
                    ),
                );
            }
        }
        Ok(())
    }
}
```

### Tests (manager file)

Append `#[cfg(test)] mod tests` to `zwp_input_timestamps_manager_v1.rs`, modeled
on `zwp_idle_inhibit_manager_v1.rs:86-161`:

```rust
#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use crate::{
        clients::{Arguments, Client, ClientId, ClientManagerAction, RawRequest, Resolved},
        globals::Global,
        object::{Object, RequestResult},
        protocol_generated::{
            NewId, WlKeyboardId, WlPointerId, WlTouchId, ZwpInputTimestampsManagerV1Id,
            ZwpInputTimestampsV1Id,
        },
        runner::Dispatcher,
        state::{ObjectId, State},
        test_support::{state_for_tests, test_client_and_dispatcher},
        wayland_objects::{
            wl_keyboard::WlKeyboard,
            wl_pointer::WlPointer,
            wl_touch::WlTouch,
            zwp_input_timestamps_v1::{TimestampsTarget, ZwpInputTimestampsV1},
        },
    };

    use super::{ZwpInputTimestampsManagerV1, ZwpInputTimestampsManagerV1Global};

    struct Fixture {
        state: State,
        client: Client,
        dispatcher: Dispatcher,
        keyboard: Resolved<WlKeyboardId>,
        pointer: Resolved<WlPointerId>,
        manager: Resolved<ZwpInputTimestampsManagerV1Id>,
    }

    /// Client 1: wl_keyboard 5, wl_pointer 6 (v9), wl_touch 7 (v9), manager 8.
    fn new_fixture() -> Fixture {
        let mut state = state_for_tests();
        let (mut client, dispatcher) = test_client_and_dispatcher(1);
        let (keyboard, _) =
            client.insert_object(&mut state, WlKeyboard::new(WlKeyboardId::from(5)));
        let (pointer, _) =
            client.insert_object(&mut state, WlPointer::new(WlPointerId::from(6), 9));
        client.insert_object(&mut state, WlTouch::new(WlTouchId::from(7), 9));
        state.seat.register_keyboard(keyboard);
        state.seat.register_pointer(pointer);
        let (manager, _) = client.insert_object(
            &mut state,
            ZwpInputTimestampsManagerV1 { id: ZwpInputTimestampsManagerV1Id::from(8) },
        );
        Fixture { state, client, dispatcher, keyboard, pointer, manager }
    }

    fn dispatch(
        fixture: &mut Fixture,
        object: ObjectId,
        wire_id: u32,
        request_id: u16,
        words: &[u32],
    ) -> RequestResult {
        let request = RawRequest {
            object_id: wire_id,
            request_id,
            arguments: Arguments::from_words(VecDeque::from(words.to_vec())),
            fds: None,
        };
        let mut client_dispatcher = fixture.client.test_dispatcher(&mut fixture.dispatcher);
        client_dispatcher.set_requester_object_id_for_tests(wire_id.into());
        fixture.state.objects.grab(object).on(
            &mut fixture.client,
            &mut fixture.state,
            request,
            &mut client_dispatcher,
        )
    }

    /// opcode 1 keyboard, 2 pointer, 3 touch; `target` is the wire id.
    fn subscribe(fixture: &mut Fixture, opcode: u16, id: u32, target: u32) -> RequestResult {
        let manager = fixture.manager.object_id();
        dispatch(fixture, manager, 8, opcode, &[id, target])
    }

    fn stamps(fixture: &Fixture, id: u32) -> Resolved<ZwpInputTimestampsV1Id> {
        fixture
            .client
            .resolve(ZwpInputTimestampsV1Id::from(id), &fixture.state)
            .expect("timestamps object")
    }

    fn closed(fixture: &Fixture) -> bool {
        fixture.dispatcher.test_has_queued_action(|action: &ClientManagerAction| {
            matches!(action, ClientManagerAction::Close { id } if *id == ClientId::from_raw(1))
        })
    }

    #[test]
    fn binding_creates_the_manager() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(1);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let mut global = ZwpInputTimestampsManagerV1Global;
        global.bind(&mut client, &mut state, NewId::from(6), 1, &mut client_dispatcher);
        assert!(client.contains_object(ZwpInputTimestampsManagerV1Id::from(6), &state));
        assert_eq!(
            ZwpInputTimestampsManagerV1Global.interface(),
            ("zwp_input_timestamps_manager_v1", 1)
        );
    }

    #[test]
    fn keyboard_and_pointer_subscriptions_are_registered_on_their_object() {
        let mut f = new_fixture();
        subscribe(&mut f, 1, 20, 5).unwrap();
        subscribe(&mut f, 2, 21, 6).unwrap();
        subscribe(&mut f, 2, 22, 6).unwrap();
        let (s20, s21, s22) = (stamps(&f, 20), stamps(&f, 21), stamps(&f, 22));
        assert_eq!(f.state.seat.input_timestamps.for_keyboard(f.keyboard), &[s20]);
        assert_eq!(f.state.seat.input_timestamps.for_pointer(f.pointer), &[s21, s22]);
        assert_eq!(s20.rref(&f.state).target(), TimestampsTarget::Keyboard(f.keyboard));
        assert_eq!(s21.rref(&f.state).target(), TimestampsTarget::Pointer(f.pointer));
        assert!(!closed(&f));
    }

    #[test]
    fn a_touch_subscription_is_valid_and_never_registered() {
        let mut f = new_fixture();
        subscribe(&mut f, 3, 22, 7).unwrap();
        assert_eq!(stamps(&f, 22).rref(&f.state).target(), TimestampsTarget::Touch);
        assert!(f.state.seat.input_timestamps.is_empty());
        let object = stamps(&f, 22).object_id();
        dispatch(&mut f, object, 22, 0, &[]).unwrap();
        assert!(!f.client.contains_object(ZwpInputTimestampsV1Id::from(22), &f.state));
        assert!(!closed(&f));
    }

    #[test]
    fn an_unknown_input_object_disconnects_without_an_object() {
        for opcode in [1, 2, 3] {
            let mut f = new_fixture();
            assert!(subscribe(&mut f, opcode, 20, 99).is_err());
            assert!(!f.client.contains_object(ZwpInputTimestampsV1Id::from(20), &f.state));
            assert!(f.state.seat.input_timestamps.is_empty());
            assert!(closed(&f));
        }
    }

    #[test]
    fn destroy_unregisters_the_subscription() {
        let mut f = new_fixture();
        subscribe(&mut f, 2, 21, 6).unwrap();
        let object = stamps(&f, 21).object_id();
        dispatch(&mut f, object, 21, 0, &[]).unwrap();
        assert!(!f.client.contains_object(ZwpInputTimestampsV1Id::from(21), &f.state));
        assert!(f.state.seat.input_timestamps.is_empty());
        assert!(!closed(&f));
    }

    #[test]
    fn releasing_the_pointer_or_keyboard_leaves_an_inert_object() {
        let mut f = new_fixture();
        subscribe(&mut f, 1, 20, 5).unwrap();
        subscribe(&mut f, 2, 21, 6).unwrap();
        let pointer = f.pointer.object_id();
        dispatch(&mut f, pointer, 6, 1, &[]).unwrap(); // wl_pointer.release
        let keyboard = f.keyboard.object_id();
        dispatch(&mut f, keyboard, 5, 0, &[]).unwrap(); // wl_keyboard.release
        assert!(f.state.seat.input_timestamps.is_empty());
        assert!(f.client.contains_object(ZwpInputTimestampsV1Id::from(20), &f.state));
        assert!(f.client.contains_object(ZwpInputTimestampsV1Id::from(21), &f.state));
        for id in [20, 21] {
            let object = stamps(&f, id).object_id();
            dispatch(&mut f, object, id, 0, &[]).unwrap();
            assert!(!f.client.contains_object(ZwpInputTimestampsV1Id::from(id), &f.state));
        }
        assert!(!closed(&f));
    }

    #[test]
    fn destroying_the_manager_keeps_the_subscriptions() {
        let mut f = new_fixture();
        subscribe(&mut f, 2, 21, 6).unwrap();
        let manager = f.manager.object_id();
        dispatch(&mut f, manager, 8, 0, &[]).unwrap();
        assert!(!f.client.contains_object(ZwpInputTimestampsManagerV1Id::from(8), &f.state));
        assert_eq!(f.state.seat.input_timestamps.for_pointer(f.pointer).len(), 1);
        assert!(!closed(&f));
    }

    #[test]
    fn client_disconnect_forgets_every_subscription() {
        let mut f = new_fixture();
        subscribe(&mut f, 1, 20, 5).unwrap();
        subscribe(&mut f, 2, 21, 6).unwrap();
        {
            let object = stamps(&f, 21).object_id();
            let mut stamps = f
                .state
                .objects
                .try_grab_object::<ZwpInputTimestampsV1>(object)
                .unwrap();
            let mut client_dispatcher = f.client.test_dispatcher(&mut f.dispatcher);
            stamps.on_client_disconnect(&mut f.client, &mut f.state, &mut client_dispatcher);
        }
        assert!(f.state.seat.input_timestamps.for_pointer(f.pointer).is_empty());
        assert_eq!(f.state.seat.input_timestamps.for_keyboard(f.keyboard).len(), 1);
        let _ = f.state.seat.remove_client(ClientId::from_raw(1));
        assert!(f.state.seat.input_timestamps.is_empty());
    }
}
```

**Done when:** `cargo build` (no new warnings) and `cargo test` pass; the global is
**not** in `Globals::initialize`; changed files: `src/input/mod.rs`,
`src/input/timestamps.rs` (new), `src/seat.rs`, `src/wayland_objects/mod.rs`,
`src/wayland_objects/zwp_input_timestamps_v1.rs` (new),
`src/wayland_objects/zwp_input_timestamps_manager_v1.rs` (new).

**Commit** (run `cargo fmt` first; `git add` exactly the files named in "Done when", by name, never `-A`; write the message below to a file and `git commit -F <file>`; no attribution lines; never `--no-verify`):
```
Add the input-timestamps objects and their registry

Replace the generated stubs with zwp_input_timestamps_manager_v1 and
zwp_input_timestamps_v1. Subscriptions are kept per wl_keyboard and
wl_pointer in SeatState::input_timestamps; releasing the input object
leaves the timestamps object inert, and a wl_touch subscription is a valid
object that never sends. The global is not advertised and nothing is sent
yet, so behavior is unchanged.
```

---

## Phase 3: send `timestamp` before each timed event (still not advertised)

**Goal:** a subscribed `wl_pointer`/`wl_keyboard` gets one `timestamp` right
before each `motion`, `button`, `axis`, `axis_stop` and `key`.

### Step 1. `src/input/timestamps.rs`: the senders

Replace the `use crate::{ … };` block with:

```rust
use crate::{
    clients::{ClientDispatcher, ClientId, Resolved},
    protocol_generated::{WlKeyboardId, WlPointerId, ZwpInputTimestampsV1Id},
    seat::InputTime,
    state::State,
};
```

Add after `impl InputTimestampsRegistry { … }` (before `#[cfg(test)]`):

```rust
/// One `timestamp` on every subscription of `keyboard`, right before a
/// `wl_keyboard` event that carries `time`.
pub(crate) fn send_keyboard_timestamps(
    state: &State,
    keyboard: Resolved<WlKeyboardId>,
    time: InputTime,
    dispatcher: &mut ClientDispatcher,
) {
    for &stamps in state.seat.input_timestamps.for_keyboard(keyboard) {
        if let Some(stamps) = stamps.try_ref(state) {
            stamps.send_timestamp(time, dispatcher);
        }
    }
}

/// One `timestamp` on every subscription of `pointer`, right before a
/// `wl_pointer` event that carries `time`.
pub(crate) fn send_pointer_timestamps(
    state: &State,
    pointer: Resolved<WlPointerId>,
    time: InputTime,
    dispatcher: &mut ClientDispatcher,
) {
    for &stamps in state.seat.input_timestamps.for_pointer(pointer) {
        if let Some(stamps) = stamps.try_ref(state) {
            stamps.send_timestamp(time, dispatcher);
        }
    }
}
```

### Step 2. `src/wayland_objects/wl_pointer.rs`: one scroll event at a time

In `impl WlPointer`, replace `pub fn send_scroll` (`:86`) with:

```rust
    pub fn send_scroll(&self, frame: &PointerScrollFrame, dispatcher: &mut ClientDispatcher) {
        for event in pointer_scroll_protocol_events(self.version, frame) {
            self.send_scroll_wire_event(event, dispatcher);
        }
    }

    pub(crate) fn send_scroll_wire_event(
        &self,
        event: PointerScrollWireEvent,
        dispatcher: &mut ClientDispatcher,
    ) {
        self.send_event(scroll_wire_event(event), dispatcher);
    }
```

### Step 3. `src/clients.rs` `handle_seat_event` (`:1699`)

Write `crate::input::timestamps::…` with the full path (no new `use`).

3a. `SeatClientEvent::PointerMotion` arm: inside the loop, right before
`pointer.ref_mut(state).send_motion(time.msec(), x, y, dispatcher);` add
`crate::input::timestamps::send_pointer_timestamps(state, pointer, time, dispatcher);`.

3b. Replace the whole `SeatClientEvent::PointerWarp { time, x, y } => { … }` arm with:

```rust
            SeatClientEvent::PointerWarp { time, x, y } => {
                let (x, y) = Self::wire_point(scale, x, y);
                for pointer in state.seat.pointer_resources(self.id) {
                    if !pointer.exists(state) {
                        continue;
                    }
                    if pointer.rref(state).version() >= wl_pointer::WARP_SINCE {
                        // `warp` carries no time, so it gets no timestamp.
                        pointer.rref(state).send_warp(x, y, dispatcher);
                    } else {
                        crate::input::timestamps::send_pointer_timestamps(
                            state, pointer, time, dispatcher,
                        );
                        pointer
                            .rref(state)
                            .send_motion(time.msec(), x, y, dispatcher);
                    }
                }
            }
```

3c. `SeatClientEvent::PointerButton` arm: right after
`state.seat.record_client_serial(self.id, serial);` add
`crate::input::timestamps::send_pointer_timestamps(state, pointer, time, dispatcher);`.

3d. `SeatClientEvent::PointerScroll(frame)` arm: replace the loop body line
`pointer.ref_mut(state).send_scroll(&frame, dispatcher);` with:

```rust
                    let version = pointer.rref(state).version();
                    for event in crate::seat::pointer_scroll_protocol_events(version, &frame) {
                        if matches!(
                            event,
                            crate::seat::PointerScrollWireEvent::Axis { .. }
                                | crate::seat::PointerScrollWireEvent::Stop { .. }
                        ) {
                            crate::input::timestamps::send_pointer_timestamps(
                                state, pointer, frame.time, dispatcher,
                            );
                        }
                        pointer
                            .rref(state)
                            .send_scroll_wire_event(event, dispatcher);
                    }
```

3e. `SeatClientEvent::KeyboardKey` arm: right after
`state.seat.record_client_serial(self.id, serial);` add
`crate::input::timestamps::send_keyboard_timestamps(state, keyboard, time, dispatcher);`.

No other arm changes.

### Tests

In the `mod tests` of `src/wayland_objects/zwp_input_timestamps_v1.rs`, replace
the whole `use crate::{ … };` block from Phase 2 with this one (every item is
used: `ClientId`/`Resolved`/`ObjectId` by Phase 2's test and test 5,
`Client`/`ClientAction`/`Model`/`State` by the fixture, the `seat` items by
tests 1-8, `WlSurfaceId` by test 5). Keep `use super::{TimestampsTarget, ZwpInputTimestampsV1};`
unchanged.

```rust
    use crate::{
        clients::{Client, ClientAction, ClientId, Resolved},
        io_uring::model::IoUringAction,
        protocol_generated::{WlKeyboardId, WlPointerId, WlSurfaceId, ZwpInputTimestampsV1Id},
        runner::{Dispatcher, Model},
        seat::{
            InputTime, PointerAxisChange, PointerScrollFrame, PointerScrollSource,
            SeatClientEvent,
        },
        state::{ObjectId, State},
        test_support::{state_for_tests, test_client_and_dispatcher},
        wayland_objects::{wl_keyboard::WlKeyboard, wl_pointer::WlPointer},
    };
```

Then append, after Phase 2's `timestamp_writes_seconds_and_nanoseconds` test,
inside the same module:

```rust
    /// 5000 s + 123456 µs: wire msec 5_000_123, timestamp (0, 5000, 123_456_000).
    const TIME: InputTime = InputTime::from_usec(5_000_123_456);
    const STAMP: [u32; 3] = [0, 5000, 123_456_000];

    struct Fixture {
        state: State,
        client: Client,
        dispatcher: Dispatcher,
    }

    fn fixture() -> Fixture {
        let state = state_for_tests();
        let (client, dispatcher) = test_client_and_dispatcher(3);
        Fixture { state, client, dispatcher }
    }

    fn add_pointer(f: &mut Fixture, id: u32, version: u32) -> Resolved<WlPointerId> {
        let (pointer, _) =
            f.client.insert_object(&mut f.state, WlPointer::new(WlPointerId::from(id), version));
        f.state.seat.register_pointer(pointer);
        pointer
    }

    fn add_keyboard(f: &mut Fixture, id: u32) -> Resolved<WlKeyboardId> {
        let (keyboard, _) =
            f.client.insert_object(&mut f.state, WlKeyboard::new(WlKeyboardId::from(id)));
        f.state.seat.register_keyboard(keyboard);
        keyboard
    }

    fn subscribe(f: &mut Fixture, id: u32, target: TimestampsTarget) {
        let (stamps, _) = f.client.insert_object(
            &mut f.state,
            ZwpInputTimestampsV1::new(ZwpInputTimestampsV1Id::from(id), target),
        );
        match target {
            TimestampsTarget::Keyboard(keyboard) => {
                f.state.seat.input_timestamps.add_keyboard(keyboard, stamps)
            }
            TimestampsTarget::Pointer(pointer) => {
                f.state.seat.input_timestamps.add_pointer(pointer, stamps)
            }
            TimestampsTarget::Touch => {}
        }
    }

    fn deliver(f: &mut Fixture, event: SeatClientEvent) {
        f.client
            .process(&mut f.state, ClientAction::SeatEvent { event }, &mut f.dispatcher)
            .unwrap();
    }

    /// `(object id, opcode)` of every queued message, in order.
    fn heads(dispatcher: &Dispatcher) -> Vec<(u32, u32)> {
        messages(dispatcher)
            .iter()
            .map(|words| (words[0], words[1] & 0xffff))
            .collect()
    }

    fn motion() -> SeatClientEvent {
        SeatClientEvent::PointerMotion { time: TIME, x: 1.0, y: 2.0 }
    }

    #[test]
    fn motion_is_preceded_by_its_timestamp() {
        let mut f = fixture();
        let pointer5 = add_pointer(&mut f, 5, 9);
        subscribe(&mut f, 20, TimestampsTarget::Pointer(pointer5));

        deliver(&mut f, motion());

        let messages = messages(&f.dispatcher);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0], vec![20, 20 << 16, STAMP[0], STAMP[1], STAMP[2]]);
        assert_eq!(messages[1][0], 5);
        assert_eq!(messages[1][1] & 0xffff, 2); // wl_pointer.motion
        assert_eq!(messages[1][2], 5_000_123); // its 32-bit time
    }

    #[test]
    fn button_and_key_each_get_one_timestamp() {
        let mut f = fixture();
        let pointer5 = add_pointer(&mut f, 5, 9);
        subscribe(&mut f, 20, TimestampsTarget::Pointer(pointer5));
        let keyboard6 = add_keyboard(&mut f, 6);
        subscribe(&mut f, 21, TimestampsTarget::Keyboard(keyboard6));

        deliver(
            &mut f,
            SeatClientEvent::PointerButton { serial: 4, time: TIME, button: 0x110, state: 1 },
        );
        deliver(
            &mut f,
            SeatClientEvent::KeyboardKey { serial: 5, time: TIME, key: 30, state: 1 },
        );

        assert_eq!(heads(&f.dispatcher), vec![(20, 0), (5, 3), (21, 0), (6, 3)]);
        let messages = messages(&f.dispatcher);
        assert_eq!(messages[0][2..], STAMP);
        assert_eq!(messages[2][2..], STAMP);
        // button and key: [serial, time, …], so the time is word 3.
        assert_eq!(messages[1][3], 5_000_123);
        assert_eq!(messages[3][3], 5_000_123);
    }

    #[test]
    fn each_axis_and_axis_stop_gets_its_own_timestamp() {
        let mut f = fixture();
        let pointer5 = add_pointer(&mut f, 5, 9);
        subscribe(&mut f, 20, TimestampsTarget::Pointer(pointer5));

        deliver(
            &mut f,
            SeatClientEvent::PointerScroll(PointerScrollFrame {
                time: TIME,
                source: PointerScrollSource::Wheel,
                vertical: Some(PointerAxisChange::Scroll {
                    value: 1.5,
                    discrete: None,
                    value120: None,
                    relative_direction: None,
                }),
                horizontal: Some(PointerAxisChange::Stop),
            }),
        );

        // axis_source, timestamp, axis, timestamp, axis_stop, frame
        assert_eq!(
            heads(&f.dispatcher),
            vec![(5, 6), (20, 0), (5, 4), (20, 0), (5, 7), (5, 5)]
        );
    }

    #[test]
    fn warp_gets_no_timestamp_but_its_motion_fallback_does() {
        let mut f = fixture();
        let pointer5 = add_pointer(&mut f, 5, 9);
        subscribe(&mut f, 20, TimestampsTarget::Pointer(pointer5));
        let pointer7 = add_pointer(&mut f, 7, 11);
        subscribe(&mut f, 22, TimestampsTarget::Pointer(pointer7));

        deliver(&mut f, SeatClientEvent::PointerWarp { time: TIME, x: 1.0, y: 2.0 });

        // v9 pointer 5: timestamp + motion; v11 pointer 7: warp only.
        assert_eq!(heads(&f.dispatcher), vec![(20, 0), (5, 2), (7, 11)]);
    }

    #[test]
    fn untimed_events_get_no_timestamp() {
        let mut f = fixture();
        let pointer5 = add_pointer(&mut f, 5, 9);
        subscribe(&mut f, 20, TimestampsTarget::Pointer(pointer5));
        let keyboard6 = add_keyboard(&mut f, 6);
        subscribe(&mut f, 21, TimestampsTarget::Keyboard(keyboard6));
        let surface =
            Resolved::new(ClientId::from_raw(3), WlSurfaceId::from(8), ObjectId::from(1usize));

        deliver(&mut f, SeatClientEvent::PointerEnter { serial: 1, surface, x: 1.0, y: 2.0 });
        deliver(&mut f, SeatClientEvent::PointerFrame);
        deliver(
            &mut f,
            SeatClientEvent::KeyboardModifiers {
                serial: 2,
                mods_depressed: 0,
                mods_latched: 0,
                mods_locked: 0,
                group: 0,
            },
        );

        let heads = heads(&f.dispatcher);
        assert!(heads.iter().all(|(object, _)| *object != 20 && *object != 21));
        assert!(heads.iter().any(|(object, _)| *object == 5));
        assert!(heads.iter().any(|(object, _)| *object == 6));
    }

    #[test]
    fn only_the_subscribed_pointer_gets_timestamps() {
        let mut f = fixture();
        let pointer5 = add_pointer(&mut f, 5, 9);
        subscribe(&mut f, 20, TimestampsTarget::Pointer(pointer5));
        add_pointer(&mut f, 8, 9);

        deliver(&mut f, motion());

        assert_eq!(heads(&f.dispatcher), vec![(20, 0), (5, 2), (8, 2)]);
    }

    #[test]
    fn a_released_pointer_gets_no_more_timestamps() {
        let mut f = fixture();
        let pointer5 = add_pointer(&mut f, 5, 9);
        subscribe(&mut f, 20, TimestampsTarget::Pointer(pointer5));
        add_pointer(&mut f, 8, 9);

        // What wl_pointer.release does to the seat.
        f.state.seat.unregister_pointer(pointer5);
        deliver(&mut f, motion());

        assert_eq!(heads(&f.dispatcher), vec![(8, 2)]);
    }

    #[test]
    fn two_subscriptions_on_one_keyboard_both_come_first() {
        let mut f = fixture();
        let keyboard6 = add_keyboard(&mut f, 6);
        subscribe(&mut f, 21, TimestampsTarget::Keyboard(keyboard6));
        subscribe(&mut f, 23, TimestampsTarget::Keyboard(keyboard6));

        deliver(
            &mut f,
            SeatClientEvent::KeyboardKey { serial: 5, time: TIME, key: 30, state: 1 },
        );

        assert_eq!(heads(&f.dispatcher), vec![(21, 0), (23, 0), (6, 3)]);
    }
```

Why the expected orders are fixed: `SeatState::pointer_resources` is a
`BTreeMap<ClientId, Vec<Resolved<WlPointerId>>>` and `register_pointer`
(`src/seat.rs:535`) pushes onto that `Vec`, so `pointer_resources(client)`
returns the pointers in registration order (same for keyboards,
`register_keyboard` `:646`); the registry's subscriber lists are `Vec`s filled
in `subscribe` order. `messages()` reads the dispatcher queue in order.
In `button_and_key_each_get_one_timestamp`, `messages[0][2..]` is a `[u32]`
slice compared with the `[u32; 3]` array `STAMP` (`PartialEq<[U; N]> for [T]`).

The existing `pointer_wire_scale_tests` (`src/clients.rs`) must still pass
unchanged (no subscription there, so no extra message).

**Done when:** `cargo build` (no new warnings) and `cargo test` pass; the global is
still not advertised; changed files: `src/input/timestamps.rs`,
`src/wayland_objects/wl_pointer.rs`, `src/clients.rs`,
`src/wayland_objects/zwp_input_timestamps_v1.rs`.

**Commit** (run `cargo fmt` first; `git add` exactly the files named in "Done when", by name, never `-A`; write the message below to a file and `git commit -F <file>`; no attribution lines; never `--no-verify`):
```
Send input timestamps before timed pointer and keyboard events

Each wl_pointer motion, button, axis and axis_stop and each wl_keyboard key
is preceded by one zwp_input_timestamps_v1.timestamp on every subscription
of that very object. A version 11 warp carries no time and gets none; its
motion fallback for older pointers does. The global is not advertised yet.
```

---

## Phase 4: advertise, allow for sandboxes, document

**Goal:** clients see `zwp_input_timestamps_manager_v1` v1, sandboxed clients
included. Behavior change: subscribed clients receive timestamps.

1. `src/globals.rs`: in the `use crate::{ … wayland_objects::{ … } }` list add
   `zwp_input_timestamps_manager_v1::ZwpInputTimestampsManagerV1Global,` right after
   `zwp_input_method_manager_v2::ZwpInputMethodManagerV2Global,`. In `Globals::initialize`
   add `ZwpInputTimestampsManagerV1Global::new,` as the **last** entry of the array,
   after `WpContentTypeManagerV1Global::new,` (appending keeps every existing global's
   wire name unchanged).
2. `src/security_context.rs`:
   - `SANDBOX_ALLOWED_INTERFACES`: add `"zwp_input_timestamps_manager_v1",` right after
     `"zwp_idle_inhibit_manager_v1",` (end of the `// input` group, end of the list).
   - `the_allow_list_uses_generated_interface_names`: add, as the last element of
     `generated` (after the `ZwpIdleInhibitManagerV1` line),
     `<crate::wayland_objects::zwp_input_timestamps_manager_v1::ZwpInputTimestampsManagerV1 as Constants>::INTERFACE_NAME,`.
   - `allowed_globals_are_visible`: add `assert!(sandbox_may_see("zwp_input_timestamps_manager_v1"));`
     as its last line.
3. `src/wayland_objects/zwp_input_timestamps_manager_v1.rs` tests: add `globals::Globals`
   to the `use crate::{ … }` list (next to `globals::Global` → `globals::{Global, Globals}`)
   and add `protocol_generated::Constants` to its `protocol_generated::{ … }` list; add:
   ```rust
   #[test]
   fn the_timestamps_global_is_advertised_at_version_one() {
       let mut globals = Globals::new();
       globals.initialize();
       assert!(globals.contains_interface(ZwpInputTimestampsManagerV1::INTERFACE_NAME));
       assert_eq!(ZwpInputTimestampsManagerV1::INTERFACE_VERSION, 1);
   }
   ```
4. `ARCHITECTURE.md`: insert a new section right before the line
   `## 6. Linux Graphics Stack: The Lower Half` (after `## 5.6 Output management`
   and its "Known limitation" paragraph), with exactly this text:

   ```markdown
   ## 5.7 Input timestamps

   `zwp_input_timestamps_manager_v1` (v1) gives a client the full-precision time of its pointer and keyboard events. Sandboxed (security-context) clients get it too: it only gives finer timing for events they already receive while they have pointer or keyboard focus, and reveals nothing else. Input times are `seat::InputTime`: CLOCK_MONOTONIC microseconds. libinput supplies microseconds; `msec()` truncates to the 32-bit `time` exactly like libinput, so the wire `time` is unchanged. Compositor-made events (focus refreshes, constraint warps, synthetic releases on pause or lock) use `InputTime::now()`, and `seat::monotonic_time_msec` wraps like libinput. Virtual keyboards pass the client's millisecond time and virtual pointers the compositor's millisecond clock, as `InputTime::from_msec`.

   Subscriptions live in `SeatState::input_timestamps` (`src/input/timestamps.rs`), keyed by the `wl_keyboard` or `wl_pointer`. `Client::handle_seat_event` sends one `timestamp` on each subscription of that very object right before every `wl_pointer.motion` (including the `motion` that replaces `warp` before version 11), `button`, `axis`, `axis_stop` and `wl_keyboard.key`; a frame with two axes gets two. `warp`, enter/leave, frame, modifiers and gesture or relative-pointer events get none. Releasing the `wl_keyboard`/`wl_pointer` forgets its subscriptions and leaves the objects inert. `get_touch_timestamps` creates a valid object that never sends, because `wl_touch` is inert.
   ```

**Done when:** `cargo build` (no new warnings) and `cargo test` pass. (Optional
manual check for the user, not required to commit: `wayland-info` in a tema
session lists `zwp_input_timestamps_manager_v1` version 1.) Changed files: `src/globals.rs`, `src/security_context.rs`,
`src/wayland_objects/zwp_input_timestamps_manager_v1.rs`, `ARCHITECTURE.md`.

**Commit** (run `cargo fmt` first; `git add` exactly the files named in "Done when", by name, never `-A`; write the message below to a file and `git commit -F <file>`; no attribution lines; never `--no-verify`):
```
Advertise zwp_input_timestamps_manager_v1

Clients, sandboxed ones included, can now subscribe to high-resolution
timestamps for their wl_pointer and wl_keyboard events. Timestamps only
refine events the client already gets, so the allow-list includes it.
ARCHITECTURE.md describes the time sources and which events get one.
```

---

## Notes and open questions

Decided by the coordinator (implemented as written above):

- **Q1, clock mismatch: fixed in Phase 1 (Step 5g).** `seat::monotonic_time_msec`
  used to saturate at `u32::MAX` after ~49.7 days of uptime while libinput's
  `time` wraps. It now returns `InputTime::now().msec()` (wraps), compositor-made
  input events use `InputTime::now()`, and the private copies in
  `src/input/focus.rs`, `pointer_lock.rs` and `pointer_confine.rs` are deleted.
  The copies in `wl_display.rs`, `wl_surface.rs`, `cursor.rs`, `drm.rs` and
  `state.rs` stay: they time frame callbacks, cursor animation and DRM, not
  input events.
- **Q2, virtual pointer precision: kept at milliseconds** for button, absolute
  motion and scroll (`monotonic_time_msec()`, which now wraps).
- **Q3, unknown input object: disconnect** (tema's standard invalid-object
  path). weston instead creates an inert object when the input resource has no
  user data; tema never has such a live-but-dead `wl_keyboard`/`wl_pointer`
  (release deletes the id).

- Multi-seat: `MULTI_SEAT_PLAN.md` should move `SeatState::input_timestamps`
  into the per-seat struct and make `send_keyboard_timestamps` /
  `send_pointer_timestamps` look up the seat that owns the `wl_keyboard` /
  `wl_pointer`.
