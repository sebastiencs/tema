# wlr-virtual-pointer-unstable-v1 — implementation plan

## Goal

Implement `zwlr_virtual_pointer_manager_v1` (version 2) and
`zwlr_virtual_pointer_v1` (version 2) so that wayvnc, KDE Connect, `wlrctl` and
similar tools can move the pointer, click and scroll. Their requests enter the
same seat functions as libinput pointer events, so compositor bindings,
decoration clicks, interactive grabs, drag-and-drop, pointer lock/confine, the
session-lock gate and idle notification treat them exactly like a mouse.

Spec: `/usr/share/wlr-protocols/unstable/wlr-virtual-pointer-unstable-v1.xml`
(in the toolbox: `/run/host/usr/share/wlr-protocols/unstable/…`).

Prerequisite: `PROTOCOLS_ROUND2_PLAN.md` Phase 0 is done (generated types exist,
the two interfaces are stubs in `fake_obj!`).

Three phases (1a, 1b, 2), in order, one commit each, tree green after each (`cargo build` with
no new warnings, `cargo test`). Every design choice is made below. If the code
does not match what this plan describes, stop and report instead of improvising.
Line numbers are hints; search for the named symbol.

Reference behavior (not code):
- jay `~/github/jay/src/ifs/zwlr_virtual_pointer_v1.rs` (queues every request
  until `frame`, releases held buttons on destroy, absolute motion maps onto the
  bound output else the whole layout, required capability
  `CAP_VIRTUAL_POINTER_MANAGER` in `zwlr_virtual_pointer_manager_v1.rs`).
- Hyprland `~/github/Hyprland/src/protocols/VirtualPointer.cpp` (motion and
  buttons emitted at once, axis collected until `frame`, zero extent ignored,
  `invalid_axis` on axis > 1), `src/devices/VirtualPointer.cpp` (a normal
  pointer device, so it resets idle like hardware),
  `src/managers/ProtocolManager.cpp` `isGlobalPrivileged` (virtual pointer is
  not on the sandbox allow-list).
- sway `~/github/sway/sway/input/input-manager.c` `handle_virtual_pointer` (a
  normal input device; `cursor.c` `cursor_handle_activity_from_idle_source`
  notifies idle for it).

---

## Generated names (from Phase 0, verify in `src/protocol_generated.rs`)

- Ids: `ZwlrVirtualPointerManagerV1Id`, `ZwlrVirtualPointerV1Id`.
- `zwlr_virtual_pointer_manager_v1::Request::{CreateVirtualPointer { seat: WlSeatId, id: ZwlrVirtualPointerV1Id }, Destroy, CreateVirtualPointerWithOutput { seat: WlSeatId, output: WlOutputId, id: ZwlrVirtualPointerV1Id }}`.
  Wire opcodes: `create_virtual_pointer` = 0 (args `seat`, `id`),
  `destroy` = 1, `create_virtual_pointer_with_output` = 2 (args `seat`,
  `output`, `id`).
- `zwlr_virtual_pointer_manager_v1::CREATE_VIRTUAL_POINTER_WITH_OUTPUT_SINCE`
  (`u32`, = 2).
- `zwlr_virtual_pointer_v1::Request` variants and opcodes:
  - 0 `Motion { time: u32, dx: f32, dy: f32 }`
  - 1 `MotionAbsolute { time: u32, x: u32, y: u32, x_extent: u32, y_extent: u32 }`
  - 2 `Button { time: u32, button: u32, state: u32 }`
  - 3 `Axis { time: u32, axis: u32, value: f32 }`
  - 4 `Frame`
  - 5 `AxisSource { axis_source: u32 }`
  - 6 `AxisStop { time: u32, axis: u32 }`
  - 7 `AxisDiscrete { time: u32, axis: u32, value: f32, discrete: i32 }`
  - 8 `Destroy`
- `zwlr_virtual_pointer_v1::Error::{InvalidAxis = 0, InvalidAxisSource = 1}`.
- `INTERFACE_VERSION` is 2 for both interfaces, `INTERFACE_NAME`
  `"zwlr_virtual_pointer_manager_v1"` / `"zwlr_virtual_pointer_v1"`.
- `fixed` arguments are `f32` (`RawRequest::fixed`, `src/clients.rs`), on the
  wire `(value * 256) as i32`.

If one differs or is missing, stop and report.

---

## Decisions (settled, do not revisit)

**One seat, one path**
- tema has one logical seat. The `seat` argument is a suggestion: when non-null
  it is resolved with `resolve_or_disconnect` (an unknown id disconnects, like
  every object argument) and otherwise ignored. Null is accepted.
- Requests call the libinput entry points in `src/seat.rs` directly:
  `handle_pointer_motion`, `handle_pointer_motion_absolute`,
  `handle_pointer_button`, `handle_pointer_scroll`. Nothing is duplicated.
  Consequences, all intended and identical to a mouse: a `Super`+button binding
  held on the hardware keyboard fires on a virtual click (`binding_for_pointer_button`
  in `handle_pointer_button`); a press on a server-side title bar starts a move;
  a press/release during an interactive grab or a drag drives it; motion while
  a pointer lock is active only sends relative motion; the session-lock gate
  (`state.session_lock.input_gated()`) applies inside those functions.
- This differs on purpose from `zwp_virtual_keyboard_v1`, whose keys bypass
  `handle_keyboard_key`: a virtual keyboard has its own keymap and must not loop
  into the input-method grab. A virtual pointer has no such state; wayvnc and
  KDE Connect need the remote user to reach bindings and grabs.

**Session gate**
- Like the libinput `Event` handler (`src/libinput.rs`, `if !state.session_active`),
  every input from a virtual pointer is dropped while `state.session_active` is
  false (VT switched away). A button release while paused only updates the
  pointer's own `pressed` set; the seat already released everything in
  `quiesce_for_session_pause`.
- Also like that handler (`if dispatcher.shutdown_requested()`, `src/libinput.rs`
  arms `Event` and `OpenInput`), input is dropped once a shutdown is requested.
  `accepts_input(state, dispatcher)` checks both, plus the inert flag.

**Frame batching**
- `motion`, `motion_absolute` and `button` are applied immediately, each as its
  own seat event. tema's seat functions already emit `wl_pointer.frame` after
  each motion and button, exactly as for a libinput event, and have no "open
  frame" state. (Hyprland does the same; jay queues everything until `frame`.)
- `axis`, `axis_discrete`, `axis_stop` and `axis_source` are collected in a
  `PendingScroll` and turned into one `PointerScrollFrame` on `frame`, which is
  passed to `seat::handle_pointer_scroll`. A client that never sends `frame`
  never scrolls (spec: `frame` ends the group).
- Within one frame, several `axis`/`axis_discrete` on the same axis add up
  (values summed, discrete steps summed with `saturating_add`), like jay.
  `axis_stop` on an axis with no pending scroll records a stop; on an axis with
  a pending scroll it is ignored (a frame cannot carry both for one axis in
  `PointerAxisChange`).
- `axis_source` is per frame and reset after `frame`. DEFAULT: a frame without
  `axis_source` uses `PointerScrollSource::Wheel` — wlroots zero-initialises the
  source to `WL_POINTER_AXIS_SOURCE_WHEEL`, Hyprland too.
- `axis_discrete(value, discrete)` becomes `PointerAxisChange::Scroll { value,
  discrete: Some(discrete), value120: Some(discrete * 120), .. }` (jay and
  Hyprland both use `discrete * 120`). Plain `axis` has `discrete: None,
  value120: None`. A scroll whose summed value is `0.0` and summed discrete is
  0 is dropped. `relative_direction` is `Some(PointerScrollDirection::Identical)`:
  a virtual device has no natural-scroll setting (wlroots sends identical too).
- `value` is forwarded unchanged (same unit as `wl_pointer.axis`, and the
  libinput path also forwards libinput's value unchanged).

**Absolute motion**
- `create_virtual_pointer`: `x/x_extent`, `y/y_extent` span
  `state.output_layout_bounds()` (the bounding box of all enabled outputs), the
  same rect libinput absolute devices use (`current_output_layout_bounds`).
- `create_virtual_pointer_with_output` with a non-null output: they span
  `state.output_bounds(output_id)` (that output's logical rect in the layout).
  The `OutputId` is read once at creation from `WlOutput::output_id()` and
  stored. `OutputId` is generational, so a removed output never aliases a new one.
- Output gone (removed, disabled, or the `wl_output` was already inert at
  creation): DEFAULT fall back to the whole layout, like jay
  (`OutputGlobalOpt::node()` → `root.extents`) and wlroots (an unmapped device
  uses the whole layout). wayvnc stops on its own when its output goes away.
- Mapping: `raw = rect.origin + coord / extent * rect.size` in `f64`, rounded
  and clamped into `[rect.x, rect.x + rect.width - 1] × [rect.y, rect.y +
  rect.height - 1]` (so `x == x_extent` on an output-bound pointer stays on its
  output's last column instead of landing on the neighbour), then
  `state.clamp_point_to_outputs` exactly like the libinput `MotionAbsolute`
  arm, then `seat::handle_pointer_motion_absolute`.
- `x_extent == 0` or `y_extent == 0`: the request is ignored (no error), like
  Hyprland. The spec defines no error for it.
- No outputs at all: the request is ignored, like libinput.

**Buttons**
- `state` other than 0 (released) or 1 (pressed): disconnect with
  `wl_display::Error::InvalidMethod`, same as `zwp_virtual_keyboard_v1.key`
  (the spec has no error code for it).
- Each virtual pointer keeps `pressed: BTreeSet<u32>`, the buttons it pressed
  that the seat accepted.
  - Press of a button already in `pressed`, or already held on the seat by any
    device (`SeatState::pointer_button_pressed`, new): dropped. The focused
    client never sees two presses of one button.
  - Release of a button not in `pressed`: dropped. Otherwise it is removed from
    `pressed`, and forwarded only if the seat still holds it (a session pause or
    a lock gate may have released it already).
- On `destroy` and on client disconnect, every button still in `pressed` that
  the seat still holds is released through `handle_pointer_button(…, 0,
  monotonic_time_msec())` — the same synthetic release `quiesce_for_session_pause`
  uses. Synthetic releases are not activity.

**Timestamps**
- DEFAULT: the client's `time` arguments are ignored. Events use the
  compositor's `CLOCK_MONOTONIC` (`seat::monotonic_time_msec()`, and the new
  `seat::monotonic_time_usec()` for relative motion). Reason: the focused client
  receives hardware and virtual events interleaved; one clock keeps them
  monotonic for double-click and kinetic-scroll logic. (jay, Hyprland and
  wlroots pass the client time through; the virtual keyboard does too. This is
  the one place tema differs.)
- Relative motion: `dx_unaccel = dx`, `dy_unaccel = dy` (no acceleration on a
  virtual device; jay and Hyprland do the same).

**Idle**
- Every accepted `motion`, `motion_absolute`, `button` request and every `frame`
  that delivers a scroll counts as user activity: it calls
  `seat::record_real_input` (moved from `src/libinput.rs`), which updates
  `SeatState::last_real_input` and calls
  `ext_idle_notification_v1::on_activity`. Reason: a remote VNC user is a real
  user; the screen must not lock under them. sway and Hyprland do the same.
  The virtual keyboard keeps its current behavior (not activity) — out of scope,
  see Open questions.
- Intended consequence: `OUTPUT_POWER_PLAN.md` (runs after this plan) adds
  explicit `output_power::wake_on_input` calls in this plan's motion, scroll
  frame and button-press paths (not releases), next to `record_real_input`.
  Virtual pointer input will therefore wake powered-off outputs, like a mouse.
  This plan does not implement that; it only keeps every accepted virtual
  input going through `record_real_input`.

**Security**
- `zwlr_virtual_pointer_manager_v1` is **hidden** from sandboxed clients: it is
  not added to `SANDBOX_ALLOWED_INTERFACES` (`src/security_context.rs`), exactly
  like `zwp_virtual_keyboard_manager_v1`, and it is added to the test
  `hidden_globals_from_the_decision_table_are_hidden`. Hyprland also keeps it
  off its allow-list (input injection). jay requires a capability.
- For other clients, `State::client_allows_virtual_pointer` (new, returns
  `true`, next to `client_allows_virtual_keyboard`) is the single gate, checked
  in `bind`. The protocol has no `unauthorized` error, so DEFAULT: a refused
  bind still creates the manager, with `allowed = false`, and every virtual
  pointer it creates is inert (drops all input). Today that branch never runs.

**Lifetime**
- Destroying the manager leaves its virtual pointers working (spec says nothing;
  jay and Hyprland behave so).
- `create_virtual_pointer_with_output` on a manager bound at version 1:
  disconnect with `wl_display::Error::InvalidMethod`, like
  `ext_idle_notifier_v1.get_input_idle_notification` does for its `since`.

---

## What already exists (reuse)

- `src/libinput.rs` `Libinput::process`, arm `LibinputAction::Event`: the
  hardware path this plan mirrors (motion, `MotionAbsolute` mapping with
  `current_output_layout_bounds` + `clamp_point_to_outputs`, buttons, scroll
  frames built by `pointer_scroll_frame`), and `fn record_real_input` (`:216`).
- `src/seat.rs`: `handle_pointer_motion` (`:1657`), `handle_pointer_button`
  (`:1707`), `handle_pointer_scroll` (`:1822`), `handle_pointer_motion_absolute`
  (`:1840`), `monotonic_time_msec` (`:2173`), types `PointerScrollFrame`,
  `PointerAxisChange`, `PointerScrollSource` (has `WheelTilt`),
  `PointerScrollAxis`, `PointerScrollDirection` (`:176-222`), field
  `SeatState::pressed_buttons` (private, `:361`), `SeatState::note_real_input`
  (`:498`), `quiesce_for_session_pause` (synthetic releases).
- `src/state.rs`: `State::output_layout_bounds`, `State::output_bounds(OutputId)`,
  `State::clamp_point_to_outputs` (`:4793-4810`), `client_allows_virtual_keyboard`
  (`:4898`), `State::insert_output` / `remove_output` (tests).
- `src/wayland_objects/wl_output.rs` `WlOutput::output_id() -> Option<OutputId>`
  (`None` after the output was removed), `WlOutput::new` (tests).
- `src/wayland_objects/zwp_virtual_keyboard_manager_v1.rs` and
  `zwp_virtual_keyboard_v1.rs`: structure, gate, `release_pressed`, disconnect
  hook and test helpers (`call`, `events`, `closed`, `error_code`) to copy.
- `src/wayland_objects/zwlr_layer_shell_v1.rs` `resolve_output_id`: the
  nullable `wl_output` pattern (`.to_opt()`, defined in `src/main.rs`).
- `src/wayland_objects/ext_idle_notification_v1.rs` `on_activity`.
- `src/test_support.rs`: `state_for_tests`, `test_output_drm1_crtc`,
  `test_client_and_dispatcher`.
- `src/region.rs` `RectI { x, y, width, height }`.

---

## Phase 1a — Manager object and placeholder pointer

**Goal:** the manager object, its gate and the sandbox classification exist
and are tested. The global is not registered, so nothing is advertised and
behavior is unchanged.

### Steps

1. **`src/wayland_objects/mod.rs`.**
   - Delete the two stub lines inside `fake_obj! { … }`:
     `{ zwlr_virtual_pointer_manager_v1, ZwlrVirtualPointerManagerV1 },` and
     `{ zwlr_virtual_pointer_v1, ZwlrVirtualPointerV1 },`.
   - Add, after `pub mod zwlr_screencopy_manager_v1;` and before
     `pub mod zwp_confined_pointer_v1;`:
     ```rust
     pub mod zwlr_virtual_pointer_manager_v1;
     pub mod zwlr_virtual_pointer_v1;
     ```

2. **`src/state.rs`** — after `pub fn client_allows_virtual_keyboard(…) { true }` add:
   ```rust
   /// `zwlr_virtual_pointer_manager_v1` is advertised to every client that is
   /// not sandboxed. The check stays in one place so a later privilege model
   /// can make a client's virtual pointers inert.
   pub fn client_allows_virtual_pointer(&self, _client: &crate::clients::Client) -> bool {
       true
   }
   ```

3. **New file `src/wayland_objects/zwlr_virtual_pointer_manager_v1.rs`:**
   ```rust
   //! `zwlr_virtual_pointer_manager_v1`.
   //!
   //! Hidden from sandboxed clients. Advertised to every other client;
   //! [`State::client_allows_virtual_pointer`] is the gate, and today it returns
   //! true. The protocol has no refusal error, so a refused client gets inert
   //! virtual pointers.

   use crate::{
       clients::{Client, ClientDispatcher, RawRequest},
       globals::Global,
       object::{Object, Parser, RequestResult},
       protocol_generated::{
           wl_display, zwlr_virtual_pointer_manager_v1, Constants, NewId, WaylandId, WlOutputId,
           WlSeatId, ZwlrVirtualPointerManagerV1Id, ZwlrVirtualPointerV1Id,
       },
       state::{GrabbedObject, State},
       wayland_objects::{wl_display::WlDisplay, zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1},
   };

   #[derive(Debug)]
   pub struct ZwlrVirtualPointerManagerV1Global;

   impl ZwlrVirtualPointerManagerV1Global {
       pub fn new() -> Box<dyn Global> {
           Box::new(Self)
       }
   }

   impl Global for ZwlrVirtualPointerManagerV1Global {
       fn interface(&self) -> (&'static str, u32) {
           (
               ZwlrVirtualPointerManagerV1::INTERFACE_NAME,
               ZwlrVirtualPointerManagerV1::INTERFACE_VERSION,
           )
       }

       fn bind(
           &mut self,
           client: &mut Client,
           state: &mut State,
           id: NewId,
           version: u32,
           _dispatcher: &mut ClientDispatcher,
       ) {
           let allowed = state.client_allows_virtual_pointer(client);
           if !allowed {
               log::warn!(
                   "client {:?} may not inject pointer input; its virtual pointers are inert",
                   client.client_id()
               );
           }
           let _ = client.insert_object(
               state,
               ZwlrVirtualPointerManagerV1::new(
                   ZwlrVirtualPointerManagerV1Id::from(id),
                   version,
                   allowed,
               ),
           );
       }
   }

   #[derive(Debug)]
   pub struct ZwlrVirtualPointerManagerV1 {
       id: ZwlrVirtualPointerManagerV1Id,
       version: u32,
       allowed: bool,
   }

   impl ZwlrVirtualPointerManagerV1 {
       pub fn new(id: ZwlrVirtualPointerManagerV1Id, version: u32, allowed: bool) -> Self {
           Self { id, version, allowed }
       }

       fn create(
           &self,
           client: &mut Client,
           state: &mut State,
           seat: WlSeatId,
           output: Option<WlOutputId>,
           id: ZwlrVirtualPointerV1Id,
           dispatcher: &mut ClientDispatcher,
       ) -> RequestResult {
           if let Some(seat) = seat.to_opt() {
               client.resolve_or_disconnect(seat, state, dispatcher)?;
           }
           let output_id = match output {
               Some(output) => client
                   .resolve_or_disconnect(output, state, dispatcher)?
                   .rref(state)
                   .output_id(),
               None => None,
           };
           let _ = client.insert_object(
               state,
               ZwlrVirtualPointerV1::new(id, output_id, !self.allowed),
           );
           Ok(())
       }
   }

   impl Object for ZwlrVirtualPointerManagerV1 {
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
           use zwlr_virtual_pointer_manager_v1::Request::*;

           match client.parse::<Self>(req, dispatcher)? {
               CreateVirtualPointer { seat, id } => {
                   self.create(client, state, seat, None, id, dispatcher)?;
               }
               CreateVirtualPointerWithOutput { seat, output, id } => {
                   if self.version
                       < zwlr_virtual_pointer_manager_v1::CREATE_VIRTUAL_POINTER_WITH_OUTPUT_SINCE
                   {
                       client.protocol_violation_disconnect(
                           dispatcher,
                           self.id.into(),
                           wl_display::Error::InvalidMethod as u32,
                           "zwlr_virtual_pointer_manager_v1.create_virtual_pointer_with_output requires version >= 2",
                       );
                       return Ok(());
                   }
                   self.create(client, state, seat, output.to_opt(), id, dispatcher)?;
               }
               Destroy => {
                   client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
               }
           }
           Ok(())
       }
   }
   ```
   `mut self` mirrors `ZwpVirtualKeyboardManagerV1::on`. If `cargo build`
   reports `variable does not need to be mutable` on it, remove that `mut`
   (same rule for `ZwlrVirtualPointerV1::on` below: it does mutate, keep `mut`).
   The `Parser` import is what `client.parse::<Self>` needs, as in the virtual
   keyboard files.

4. **New file `src/wayland_objects/zwlr_virtual_pointer_v1.rs`** (placeholder,
   replaced in Phase 1b; it exists so the manager can create the object):
   ```rust
   //! `zwlr_virtual_pointer_v1`. Placeholder: every request but `destroy` is
   //! ignored. The real handler replaces this file in the next commit.

   use crate::{
       clients::{Client, ClientDispatcher, RawRequest},
       object::{Object, Parser, RequestResult},
       protocol_generated::{zwlr_virtual_pointer_v1, WaylandId, ZwlrVirtualPointerV1Id},
       state::{GrabbedObject, OutputId, State},
       wayland_objects::wl_display::WlDisplay,
   };

   #[derive(Debug)]
   pub struct ZwlrVirtualPointerV1 {
       id: ZwlrVirtualPointerV1Id,
       output: Option<OutputId>,
       inert: bool,
   }

   impl ZwlrVirtualPointerV1 {
       pub(crate) fn new(id: ZwlrVirtualPointerV1Id, output: Option<OutputId>, inert: bool) -> Self {
           Self { id, output, inert }
       }
   }

   impl Object for ZwlrVirtualPointerV1 {
       fn id(&self) -> WaylandId {
           self.id.into()
       }

       fn on(
           self: GrabbedObject<Self>,
           client: &mut Client,
           state: &mut State,
           req: RawRequest,
           dispatcher: &mut ClientDispatcher,
       ) -> RequestResult {
           use zwlr_virtual_pointer_v1::Request::*;

           match client.parse::<Self>(req, dispatcher)? {
               Destroy => {
                   client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
               }
               _ => {}
           }
           Ok(())
       }
   }
   ```
   The never-read fields `output` and `inert` raise no warning: `src/main.rs`
   (the crate root; there is no `lib.rs`) has `#![allow(dead_code)]`, which
   covers unread fields and the not-yet-registered
   `ZwlrVirtualPointerManagerV1Global`. Every `use` above is used.

5. **`src/security_context.rs`.** Do **not** touch `SANDBOX_ALLOWED_INTERFACES`
   or `the_allow_list_uses_generated_interface_names`. In the test
   `hidden_globals_from_the_decision_table_are_hidden`, add
   `"zwlr_virtual_pointer_manager_v1",` anywhere inside the array after
   `"zwp_virtual_keyboard_manager_v1",`; order is irrelevant (other plans edit
   the same array).

### Tests

**In `src/wayland_objects/zwlr_virtual_pointer_manager_v1.rs`, add `#[cfg(test)] mod tests`:**
```rust
#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use crate::{
        clients::{Arguments, Client, ClientId, ClientManagerAction, RawRequest},
        globals::Global,
        io_uring::model::IoUringAction,
        object::{Object, RequestResult},
        protocol_generated::{
            wl_display, Constants, NewId, WlSeatId, ZwlrVirtualPointerManagerV1Id,
            ZwlrVirtualPointerV1Id,
        },
        runner::Dispatcher,
        state::State,
        test_support::{state_for_tests, test_client_and_dispatcher},
        wayland_objects::wl_seat::WlSeat,
    };

    use super::{ZwlrVirtualPointerManagerV1, ZwlrVirtualPointerManagerV1Global};

    /// Client 2 with a `wl_seat` at 4 and a manager of `version` at 6.
    fn manager(version: u32) -> (State, Dispatcher, Client) {
        let mut state = state_for_tests();
        let mut client = Client::new_for_tests(ClientId::from_raw(2));
        let _ = client.insert_object(&mut state, WlSeat::new(WlSeatId::from(4)));
        let _ = client.insert_object(
            &mut state,
            ZwlrVirtualPointerManagerV1::new(ZwlrVirtualPointerManagerV1Id::from(6), version, true),
        );
        (state, Dispatcher::default(), client)
    }

    fn call(
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut Dispatcher,
        wire_id: u32,
        request_id: u16,
        words: &[u32],
    ) -> RequestResult {
        let object = client
            .object_id_for_wayland(wire_id)
            .unwrap_or_else(|| panic!("missing object {wire_id}"));
        let request = RawRequest {
            object_id: wire_id,
            request_id,
            arguments: Arguments::from_words(VecDeque::from(words.to_vec())),
            fds: None,
        };
        let mut client_dispatcher = client.test_dispatcher(dispatcher);
        client_dispatcher.set_requester_object_id_for_tests(wire_id.into());
        state
            .objects
            .grab(object)
            .on(client, state, request, &mut client_dispatcher)
    }

    fn closed(dispatcher: &Dispatcher, client: ClientId) -> bool {
        dispatcher.test_has_queued_action(|action: &ClientManagerAction| {
            matches!(action, ClientManagerAction::Close { id } if *id == client)
        })
    }
```
Then copy `events` and `error_code` verbatim from the `mod tests` of
`src/wayland_objects/zwp_virtual_keyboard_v1.rs` (they use only `Dispatcher`
and `IoUringAction`), and close the module.

Tests (name — assertion):
- `the_manager_binds_at_version_two_and_is_hidden_from_sandboxes` —
  `ZwlrVirtualPointerManagerV1Global.interface() == ("zwlr_virtual_pointer_manager_v1", 2)`;
  `!crate::security_context::sandbox_may_see(ZwlrVirtualPointerManagerV1::INTERFACE_NAME)`;
  with `state_for_tests()` and `test_client_and_dispatcher(1)`,
  `ZwlrVirtualPointerManagerV1Global.bind(&mut client, &mut state, NewId::from(6), 2, &mut client_dispatcher)`
  → `client.contains_object(ZwlrVirtualPointerManagerV1Id::from(6), &state)`
  (pattern of `zwp_idle_inhibit_manager_v1.rs` `the_inhibit_global_is_advertised_at_version_one`).
- `null_seat_and_output_are_accepted` — `manager(2)`, opcode 2 `[0, 0, 42]` →
  `contains_object(ZwlrVirtualPointerV1Id::from(42), …)`, `!closed(…)`.
- `create_with_output_needs_version_two` — `manager(1)`, `let _ = call(…, 6, 2, &[0, 0, 42]);`
  → `closed(…)` and `error_code == Some(wl_display::Error::InvalidMethod as u32)`.
- `an_unknown_output_disconnects` — `manager(2)`, `let _ = call(…, 6, 2, &[0, 99, 42]);`
  (it returns `Err` after the disconnect) → `closed(…)`.
- `destroying_the_manager_keeps_its_pointers` — `manager(2)`, opcode 0 `[0, 40]`,
  then manager opcode 1 `[]` → `!contains_object(ZwlrVirtualPointerManagerV1Id::from(6), …)`
  and `contains_object(ZwlrVirtualPointerV1Id::from(40), …)`.

**`src/security_context.rs`:** the extended
`hidden_globals_from_the_decision_table_are_hidden` (step 5).

**Done when:** `cargo build` with no new warnings and `cargo test` pass (known
toolbox failures only: the 10 `x11::gen::xml::tests`, maybe one
`xwayland::xwm::selection_tests`); `grep -n virtual_pointer src/wayland_objects/mod.rs`
shows only the two `pub mod` lines; `grep -n ZwlrVirtualPointer src/globals.rs`
prints nothing (not advertised yet).

**Commit** (stage only this phase's files by name; message exactly):
```
Add the wlr virtual pointer manager object

Add zwlr_virtual_pointer_manager_v1 and a placeholder virtual pointer that
only handles destroy. The global is not registered yet, so no client can
bind it and behavior is unchanged. List the manager among the globals
hidden from sandboxed clients.
```
Files: `src/wayland_objects/mod.rs`, `src/wayland_objects/zwlr_virtual_pointer_manager_v1.rs`,
`src/wayland_objects/zwlr_virtual_pointer_v1.rs`, `src/state.rs`, `src/security_context.rs`.

---

## Phase 1b — Motion, buttons, release on destroy

**Goal:** the global is advertised (hidden from sandboxes); relative and
absolute motion and buttons work and count as activity; held buttons are
released on destroy and disconnect. Axis requests are validated (spec errors)
but not delivered yet.

### Steps

1. **`src/seat.rs` — activity helper, clock, button query.**
   - After `pub(crate) fn monotonic_time_msec() -> u32 { … }` add:
     ```rust
     pub(crate) fn monotonic_time_usec() -> u64 {
         let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
         if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) } != 0 {
             return 0;
         }
         (ts.tv_sec as u64)
             .saturating_mul(1_000_000)
             .saturating_add((ts.tv_nsec as u64) / 1_000)
     }

     /// Record one real input event: a libinput event, or input from a virtual
     /// pointer. Idle time starts here. Synthetic releases (session pause, a
     /// destroyed virtual pointer) never call this.
     pub(crate) fn record_real_input(state: &mut State, dispatcher: &mut Dispatcher) {
         let now = Instant::now();
         state.seat.note_real_input(now);
         crate::wayland_objects::ext_idle_notification_v1::on_activity(state, dispatcher, now);
     }
     ```
   - In `impl SeatState`, right after `fn take_intercepted_pointer_button`, add:
     ```rust
     /// `true` while some device holds `button` down on this seat.
     pub(crate) fn pointer_button_pressed(&self, button: u32) -> bool {
         self.pressed_buttons.contains(&button)
     }
     ```
   - Doc only: change the comment of field `last_real_input` from
     `/// Last real libinput event on this seat. Absent until the first one.` to
     `/// Last real input event on this seat (libinput or a virtual pointer).`
     `/// Absent until the first one.` (keep the two following comment lines), and
     the first line of `note_real_input`'s doc from `/// Record one real libinput event.`
     to `/// Record one real input event.`

2. **`src/libinput.rs`.**
   - Delete `fn record_real_input(state: &mut State, dispatcher: &mut Dispatcher) { … }` (`:216`).
   - In the `use crate::{ … seat::{ self, PointerAxisChange, … }, … }` block add
     `record_real_input` to the `seat::{…}` list. The eight call sites
     (`:260`, `:279`, `:309`, `:329`, `:333`, `:342`, `:358`, `:380`) stay as
     they are.
   - Remove `time::Instant,` from the `use std::{ … }` block at the top (it has
     no other user in this file).

3. **Replace the whole content of `src/wayland_objects/zwlr_virtual_pointer_v1.rs`**
   (the Phase 1a placeholder) with the following. Phase 2 later replaces the
   four axis arms and the `Frame` arm:
   ```rust
   //! `zwlr_virtual_pointer_v1`.
   //!
   //! Requests enter the same seat functions as libinput pointer events, so
   //! compositor bindings, interactive grabs, drags, pointer constraints and the
   //! session-lock gate see them like a mouse. Accepted input counts as user
   //! activity. Motion and buttons apply at once; scroll is collected until
   //! `frame`. Client timestamps are replaced by the compositor clock.

   use std::collections::BTreeSet;

   use crate::{
       clients::{Client, ClientDispatcher, RawRequest},
       object::{Object, Parser, RequestResult},
       protocol_generated::{
           wl_display, wl_pointer, zwlr_virtual_pointer_v1, WaylandId, ZwlrVirtualPointerV1Id,
       },
       region::RectI,
       runner::Dispatcher,
       seat::{
           self, monotonic_time_msec, monotonic_time_usec, PointerScrollAxis, PointerScrollSource,
       },
       state::{GrabbedObject, OutputId, State},
       wayland_objects::wl_display::WlDisplay,
   };

   const AXIS_VERTICAL: u32 = wl_pointer::Axis::VerticalScroll as u32;
   const AXIS_HORIZONTAL: u32 = wl_pointer::Axis::HorizontalScroll as u32;
   const SOURCE_WHEEL: u32 = wl_pointer::AxisSource::Wheel as u32;
   const SOURCE_FINGER: u32 = wl_pointer::AxisSource::Finger as u32;
   const SOURCE_CONTINUOUS: u32 = wl_pointer::AxisSource::Continuous as u32;
   const SOURCE_WHEEL_TILT: u32 = wl_pointer::AxisSource::WheelTilt as u32;

   #[derive(Debug)]
   pub struct ZwlrVirtualPointerV1 {
       id: ZwlrVirtualPointerV1Id,
       /// Output named by `create_virtual_pointer_with_output`. Absolute motion
       /// spans it while it is in the layout, and the whole layout otherwise.
       output: Option<OutputId>,
       /// Created by a manager whose bind was refused. All input is dropped.
       inert: bool,
       /// Buttons this pointer pressed and the seat accepted.
       pressed: BTreeSet<u32>,
   }

   impl ZwlrVirtualPointerV1 {
       pub(crate) fn new(id: ZwlrVirtualPointerV1Id, output: Option<OutputId>, inert: bool) -> Self {
           Self { id, output, inert, pressed: BTreeSet::new() }
       }

       fn error(&self, client: &mut Client, dispatcher: &mut ClientDispatcher, code: u32, message: &str) {
           client.protocol_violation_disconnect(dispatcher, self.id.into(), code, message);
       }

       /// Input reaches the seat only from a live pointer while the session is
       /// active and no shutdown is under way, the same gates as the libinput
       /// event loop (`Libinput::process`, arm `Event`).
       fn accepts_input(&self, state: &State, dispatcher: &Dispatcher) -> bool {
           !self.inert && state.session_active && !dispatcher.shutdown_requested()
       }

       /// Layout rectangle that `motion_absolute` spans.
       fn absolute_rect(&self, state: &State) -> Option<RectI> {
           self.output
               .and_then(|output_id| state.output_bounds(output_id))
               .or_else(|| state.output_layout_bounds())
       }

       /// Release the buttons this pointer still holds. Not activity.
       fn release_pressed(&mut self, state: &mut State, dispatcher: &mut Dispatcher) {
           if self.pressed.is_empty() {
               return;
           }
           let buttons: Vec<u32> = std::mem::take(&mut self.pressed).into_iter().collect();
           let time = monotonic_time_msec();
           for button in buttons {
               if state.seat.pointer_button_pressed(button) {
                   seat::handle_pointer_button(state, dispatcher, button, 0, time);
               }
           }
       }
   }

   /// `(x, y)` in `0..=extent` mapped onto `rect`, kept inside `rect`, then
   /// clamped to the outputs like libinput absolute motion. `None` when an
   /// extent is zero.
   fn absolute_position(
       state: &State,
       rect: RectI,
       x: u32,
       y: u32,
       x_extent: u32,
       y_extent: u32,
   ) -> Option<(f64, f64)> {
       if x_extent == 0 || y_extent == 0 {
           return None;
       }
       let raw_x = rect.x as f64 + x as f64 / x_extent as f64 * rect.width as f64;
       let raw_y = rect.y as f64 + y as f64 / y_extent as f64 * rect.height as f64;
       // `x == x_extent` lands on the first pixel after `rect`, which can be a
       // neighbouring output. Keep the point on the last pixel of `rect`.
       let x = inside(raw_x, rect.x, rect.width);
       let y = inside(raw_y, rect.y, rect.height);
       Some(
           state
               .clamp_point_to_outputs(x, y)
               .map(|(x, y)| (x as f64, y as f64))
               .unwrap_or((x as f64, y as f64)),
       )
   }

   /// `value` rounded and clamped to `start..=start + len - 1`.
   fn inside(value: f64, start: i32, len: i32) -> i32 {
       let last = i64::from(start) + i64::from(len.max(1)) - 1;
       (value.round() as i64).clamp(i64::from(start), last) as i32
   }

   fn scroll_axis(axis: u32) -> Option<PointerScrollAxis> {
       match axis {
           AXIS_VERTICAL => Some(PointerScrollAxis::Vertical),
           AXIS_HORIZONTAL => Some(PointerScrollAxis::Horizontal),
           _ => None,
       }
   }

   fn scroll_source(source: u32) -> Option<PointerScrollSource> {
       match source {
           SOURCE_WHEEL => Some(PointerScrollSource::Wheel),
           SOURCE_FINGER => Some(PointerScrollSource::Finger),
           SOURCE_CONTINUOUS => Some(PointerScrollSource::Continuous),
           SOURCE_WHEEL_TILT => Some(PointerScrollSource::WheelTilt),
           _ => None,
       }
   }

   impl Object for ZwlrVirtualPointerV1 {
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
           use zwlr_virtual_pointer_v1::Request::*;

           match client.parse::<Self>(req, dispatcher)? {
               Motion { time: _, dx, dy } => {
                   if !self.accepts_input(state, dispatcher) {
                       return Ok(());
                   }
                   seat::record_real_input(state, dispatcher);
                   let (dx, dy) = (f64::from(dx), f64::from(dy));
                   seat::handle_pointer_motion(
                       state,
                       dispatcher,
                       dx,
                       dy,
                       dx,
                       dy,
                       monotonic_time_msec(),
                       monotonic_time_usec(),
                   );
               }
               MotionAbsolute { time: _, x, y, x_extent, y_extent } => {
                   if !self.accepts_input(state, dispatcher) {
                       return Ok(());
                   }
                   seat::record_real_input(state, dispatcher);
                   let Some(rect) = self.absolute_rect(state) else {
                       return Ok(());
                   };
                   let Some((x, y)) = absolute_position(state, rect, x, y, x_extent, y_extent)
                   else {
                       return Ok(());
                   };
                   seat::handle_pointer_motion_absolute(
                       state,
                       dispatcher,
                       x,
                       y,
                       monotonic_time_msec(),
                   );
               }
               Button { time: _, button, state: button_state } => {
                   if button_state > 1 {
                       self.error(
                           client,
                           dispatcher,
                           wl_display::Error::InvalidMethod as u32,
                           "zwlr_virtual_pointer_v1.button state must be released or pressed",
                       );
                       return Ok(());
                   }
                   let pressed = button_state == 1;
                   if !self.accepts_input(state, dispatcher) {
                       if !pressed {
                           self.pressed.remove(&button);
                       }
                       return Ok(());
                   }
                   seat::record_real_input(state, dispatcher);
                   if pressed {
                       if self.pressed.contains(&button)
                           || state.seat.pointer_button_pressed(button)
                       {
                           return Ok(());
                       }
                       self.pressed.insert(button);
                   } else if !self.pressed.remove(&button)
                       || !state.seat.pointer_button_pressed(button)
                   {
                       return Ok(());
                   }
                   seat::handle_pointer_button(
                       state,
                       dispatcher,
                       button,
                       button_state,
                       monotonic_time_msec(),
                   );
               }
               Axis { time: _, axis, value: _ } => {
                   if scroll_axis(axis).is_none() {
                       self.error(
                           client,
                           dispatcher,
                           zwlr_virtual_pointer_v1::Error::InvalidAxis as u32,
                           "zwlr_virtual_pointer_v1.axis: unknown axis",
                       );
                       return Ok(());
                   }
               }
               AxisSource { axis_source } => {
                   if scroll_source(axis_source).is_none() {
                       self.error(
                           client,
                           dispatcher,
                           zwlr_virtual_pointer_v1::Error::InvalidAxisSource as u32,
                           "zwlr_virtual_pointer_v1.axis_source: unknown axis source",
                       );
                       return Ok(());
                   }
               }
               AxisStop { time: _, axis } => {
                   if scroll_axis(axis).is_none() {
                       self.error(
                           client,
                           dispatcher,
                           zwlr_virtual_pointer_v1::Error::InvalidAxis as u32,
                           "zwlr_virtual_pointer_v1.axis_stop: unknown axis",
                       );
                       return Ok(());
                   }
               }
               AxisDiscrete { time: _, axis, value: _, discrete: _ } => {
                   if scroll_axis(axis).is_none() {
                       self.error(
                           client,
                           dispatcher,
                           zwlr_virtual_pointer_v1::Error::InvalidAxis as u32,
                           "zwlr_virtual_pointer_v1.axis_discrete: unknown axis",
                       );
                       return Ok(());
                   }
               }
               Frame => {}
               Destroy => {
                   self.release_pressed(state, dispatcher);
                   client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
               }
           }
           Ok(())
       }

       fn on_client_disconnect(
           &mut self,
           _client: &mut Client,
           state: &mut State,
           dispatcher: &mut ClientDispatcher,
       ) {
           self.release_pressed(state, dispatcher);
       }
   }
   ```
   `dispatcher` is a `&mut ClientDispatcher`; it derefs to `&mut Dispatcher` for
   the seat functions and `release_pressed`, as in `zwp_virtual_keyboard_v1.rs`.

4. **`src/globals.rs`.**
   - In the `wayland_objects::{ … }` import list add
     `zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1Global,` right
     after `zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1Global,`.
   - In `Globals::initialize`, add `ZwlrVirtualPointerManagerV1Global::new,`
     right after `ZwpVirtualKeyboardManagerV1Global::new,`.

### Tests

**In `src/wayland_objects/zwlr_virtual_pointer_v1.rs`, `#[cfg(test)] mod tests`.**

Fixture and helpers. Copy `call` and `closed` from the manager test module
(Phase 1a) and `events` and `error_code` verbatim from the `mod tests` of
`zwp_virtual_keyboard_v1.rs`:
```rust
use std::collections::VecDeque;

use crate::{
    clients::{Arguments, Client, ClientId, ClientManagerAction, RawRequest},
    io_uring::model::IoUringAction,
    object::{Object, RequestResult},
    protocol_generated::{
        wl_display, WlOutputId, WlSeatId, ZwlrVirtualPointerManagerV1Id, ZwlrVirtualPointerV1Id,
    },
    runner::Dispatcher,
    state::{OutputId, State},
    test_support::{state_for_tests, test_output_drm1_crtc},
    wayland_objects::{
        wl_output::WlOutput, wl_seat::WlSeat,
        zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
    },
};

use super::ZwlrVirtualPointerV1;

struct Fixture {
    state: State,
    dispatcher: Dispatcher,
    vp: Client,
    right: OutputId,
}

/// Left output 0..1000 x 0..500, right output 1000..1800 x 0..600.
/// `wl_output` 7 is the right output, 8 the left one. Pointer 40 is unbound,
/// 41 is bound to the right output, 43 to the left output.
fn new_fixture() -> Fixture {
    let mut state = state_for_tests();
    let left = state.insert_output(test_output_drm1_crtc(1, 0, 0, 1000, 500));
    let right = state.insert_output(test_output_drm1_crtc(2, 1000, 0, 800, 600));
    let mut vp = Client::new_for_tests(ClientId::from_raw(2));
    let _ = vp.insert_object(&mut state, WlSeat::new(WlSeatId::from(4)));
    let _ = vp.insert_object(&mut state, WlOutput::new(WlOutputId::from(7), right, 4));
    let _ = vp.insert_object(&mut state, WlOutput::new(WlOutputId::from(8), left, 4));
    let _ = vp.insert_object(
        &mut state,
        ZwlrVirtualPointerManagerV1::new(ZwlrVirtualPointerManagerV1Id::from(6), 2, true),
    );
    let mut fixture = Fixture { state, dispatcher: Dispatcher::default(), vp, right };
    call(&mut fixture.vp, &mut fixture.state, &mut fixture.dispatcher, 6, 0, &[4, 40]).unwrap();
    call(&mut fixture.vp, &mut fixture.state, &mut fixture.dispatcher, 6, 2, &[4, 7, 41])
        .unwrap();
    call(&mut fixture.vp, &mut fixture.state, &mut fixture.dispatcher, 6, 2, &[4, 8, 43])
        .unwrap();
    fixture
}

fn fixed(value: f64) -> u32 {
    (value * 256.0).round() as i32 as u32
}
```
`IoUringAction` is used by the copied `events` helper.

Tests (name — assertion):
- `relative_motion_moves_the_pointer_and_counts_as_activity` — `motion` (wire
  40, opcode 0, `[5, fixed(30.0), fixed(20.0)]`) → `state.seat.pointer_position()
  == (30.0, 20.0)` and `state.seat.last_real_input().is_some()`.
- `absolute_motion_spans_the_whole_layout` — 40 opcode 1 `[5, 900, 300, 1800, 600]`
  → position `(900.0, 300.0)`.
- `absolute_motion_with_an_output_spans_that_output` — 41 opcode 1
  `[5, 400, 300, 800, 600]` → `(1400.0, 300.0)`.
- `absolute_motion_falls_back_to_the_layout_when_the_output_is_gone` —
  `state.remove_output(fixture.right, &mut fixture.dispatcher)`, then 41 opcode 1
  `[5, 500, 250, 1000, 500]` → `(500.0, 250.0)`.
- `absolute_motion_at_the_extent_stays_on_the_bound_output` — 43 opcode 1
  `[5, 1000, 250, 1000, 500]` → `(999.0, 250.0)` (not 1000, which is the right
  output).
- `a_zero_extent_is_ignored` — 40 opcode 1 `[5, 10, 10, 0, 600]` → position still
  `(0.0, 0.0)`, `!closed(…)`.
- `destroy_releases_held_buttons` — 40 opcode 2 `[5, 0x110, 1]` →
  `state.seat.pointer_button_pressed(0x110)` and `pointer_button_count == 1`;
  40 opcode 8 `[]` → not pressed, count 0, `!fixture.vp.contains_object(ZwlrVirtualPointerV1Id::from(40), &state)`.
- `client_disconnect_releases_held_buttons` — press as above, then
  `let object_id = fixture.vp.object_id_for_wayland(40).unwrap();`,
  `fixture.state.objects.try_grab_object::<ZwlrVirtualPointerV1>(object_id).unwrap()` and
  `on_client_disconnect(&mut fixture.vp, &mut fixture.state, &mut client_dispatcher)`
  (pattern of `zwp_idle_inhibit_manager_v1.rs`
  `client_disconnect_drops_the_association_and_the_objects`) → not pressed, count 0.
- `a_button_held_by_another_device_is_not_pressed_twice` —
  `crate::seat::handle_pointer_button(&mut state, &mut dispatcher, 0x110, 1, 1)`;
  40 press 0x110 → `pointer_button_count == 1`; 40 release 0x110 → still pressed,
  count 1; hardware release → count 0.
- `a_release_without_a_press_is_dropped` — 40 opcode 2 `[5, 0x111, 0]` →
  `pointer_button_count == 0`, `!closed`.
- `an_invalid_button_state_disconnects` — 40 opcode 2 `[5, 0x110, 2]` →
  `closed(...)` and `error_code == Some(wl_display::Error::InvalidMethod as u32)`.
- `invalid_axis_and_source_use_the_spec_codes` — four fresh fixtures:
  opcode 3 `[5, 2, fixed(1.0)]` → code 0; opcode 5 `[4]` → code 1;
  opcode 6 `[5, 7]` → code 0; opcode 7 `[5, 2, fixed(15.0), 1]` → code 0;
  each `closed`.
- `an_inert_pointer_changes_nothing` — insert
  `ZwlrVirtualPointerManagerV1::new(ZwlrVirtualPointerManagerV1Id::from(9), 2, false)`
  into `fixture.vp`, call 9 opcode 0 `[0, 44]`; then 44 motion
  `[5, fixed(30.0), fixed(20.0)]` and 44 press `[5, 0x110, 1]` → position
  `(0.0, 0.0)`, `!pointer_button_pressed(0x110)`, `last_real_input().is_none()`,
  `!closed(…)`.
- `input_is_dropped_while_the_session_is_paused` — `state.session_active = false`;
  motion and a press → position `(0.0, 0.0)`, `!pointer_button_pressed(0x110)`,
  `last_real_input().is_none()`.

**Add to the manager `mod tests`** (`zwlr_virtual_pointer_manager_v1.rs`):
- `the_global_is_advertised` — `let mut globals = crate::globals::Globals::new();
  globals.initialize();` → `globals.contains_interface(ZwlrVirtualPointerManagerV1::INTERFACE_NAME)`.

**Done when:** `cargo build` with no new warnings and `cargo test` pass (known
toolbox failures only); `seat_input_handlers_do_not_record_activity` in
`src/seat.rs` still passes unchanged; `grep -n "fn record_real_input" src/libinput.rs`
prints nothing.

**Commit** (stage only this phase's files by name; message exactly):
```
Add the wlr virtual pointer for motion and buttons

Advertise zwlr_virtual_pointer_manager_v1 v2, hidden from sandboxed clients.
Motion, absolute motion and buttons enter the libinput seat path, so
bindings and grabs see them, and count as idle activity. Held buttons are
released on destroy and disconnect. Scroll requests are validated only.
```
Files: `src/wayland_objects/zwlr_virtual_pointer_v1.rs`,
`src/wayland_objects/zwlr_virtual_pointer_manager_v1.rs`, `src/seat.rs`,
`src/libinput.rs`, `src/globals.rs`.

---

## Phase 2 — Scroll frames and documentation

**Goal:** `axis`, `axis_discrete`, `axis_stop` and `axis_source` are collected
and delivered as one `PointerScrollFrame` on `frame`. ARCHITECTURE.md describes
the virtual pointer.

### Steps

1. **`src/wayland_objects/zwlr_virtual_pointer_v1.rs` — imports.** Change the
   `seat::{ … }` import to:
   ```rust
   seat::{
       self, monotonic_time_msec, monotonic_time_usec, PointerAxisChange, PointerScrollAxis,
       PointerScrollDirection, PointerScrollFrame, PointerScrollSource,
   },
   ```

2. **Add the batch types** after the `const SOURCE_WHEEL_TILT …` line:
   ```rust
   /// Scroll requests collected until `frame`.
   #[derive(Debug, Default)]
   struct PendingScroll {
       source: Option<PointerScrollSource>,
       vertical: Option<PendingAxis>,
       horizontal: Option<PendingAxis>,
   }

   #[derive(Clone, Copy, Debug, PartialEq)]
   enum PendingAxis {
       Scroll { value: f32, discrete: i32 },
       Stop,
   }

   impl PendingScroll {
       fn slot(&mut self, axis: PointerScrollAxis) -> &mut Option<PendingAxis> {
           match axis {
               PointerScrollAxis::Vertical => &mut self.vertical,
               PointerScrollAxis::Horizontal => &mut self.horizontal,
           }
       }

       /// `axis` and `axis_discrete` on the same axis add up within one frame.
       fn add(&mut self, axis: PointerScrollAxis, value: f32, discrete: i32) {
           let slot = self.slot(axis);
           *slot = Some(match *slot {
               Some(PendingAxis::Scroll { value: old_value, discrete: old_discrete }) => {
                   PendingAxis::Scroll {
                       value: old_value + value,
                       discrete: old_discrete.saturating_add(discrete),
                   }
               }
               _ => PendingAxis::Scroll { value, discrete },
           });
       }

       /// A stop is kept only when the axis has no scroll in this frame.
       fn stop(&mut self, axis: PointerScrollAxis) {
           let slot = self.slot(axis);
           if slot.is_none() {
               *slot = Some(PendingAxis::Stop);
           }
       }

       /// Empty the batch. `None` when nothing scrolls or stops.
       fn take_frame(&mut self, time: u32) -> Option<PointerScrollFrame> {
           let pending = std::mem::take(self);
           let frame = PointerScrollFrame {
               time,
               source: pending.source.unwrap_or(PointerScrollSource::Wheel),
               vertical: pending.vertical.and_then(axis_change),
               horizontal: pending.horizontal.and_then(axis_change),
           };
           (frame.vertical.is_some() || frame.horizontal.is_some()).then_some(frame)
       }
   }

   fn axis_change(axis: PendingAxis) -> Option<PointerAxisChange> {
       match axis {
           PendingAxis::Stop => Some(PointerAxisChange::Stop),
           PendingAxis::Scroll { value, discrete } => {
               if value == 0.0 && discrete == 0 {
                   return None;
               }
               let discrete = (discrete != 0).then_some(discrete);
               Some(PointerAxisChange::Scroll {
                   value,
                   discrete,
                   value120: discrete.map(|steps| steps.saturating_mul(120)),
                   relative_direction: Some(PointerScrollDirection::Identical),
               })
           }
       }
   }
   ```

3. **Struct field.** Add to `ZwlrVirtualPointerV1`, after `pressed`:
   ```rust
   /// Scroll waiting for `frame`.
   scroll: PendingScroll,
   ```
   and in `new`: `Self { id, output, inert, pressed: BTreeSet::new(), scroll: PendingScroll::default() }`.

4. **Replace the arms** `Axis`, `AxisSource`, `AxisStop`, `AxisDiscrete` and
   `Frame` in `on` with:
   ```rust
   Axis { time: _, axis, value } => {
       let Some(axis) = scroll_axis(axis) else {
           self.error(
               client,
               dispatcher,
               zwlr_virtual_pointer_v1::Error::InvalidAxis as u32,
               "zwlr_virtual_pointer_v1.axis: unknown axis",
           );
           return Ok(());
       };
       self.scroll.add(axis, value, 0);
   }
   AxisSource { axis_source } => {
       let Some(source) = scroll_source(axis_source) else {
           self.error(
               client,
               dispatcher,
               zwlr_virtual_pointer_v1::Error::InvalidAxisSource as u32,
               "zwlr_virtual_pointer_v1.axis_source: unknown axis source",
           );
           return Ok(());
       };
       self.scroll.source = Some(source);
   }
   AxisStop { time: _, axis } => {
       let Some(axis) = scroll_axis(axis) else {
           self.error(
               client,
               dispatcher,
               zwlr_virtual_pointer_v1::Error::InvalidAxis as u32,
               "zwlr_virtual_pointer_v1.axis_stop: unknown axis",
           );
           return Ok(());
       };
       self.scroll.stop(axis);
   }
   AxisDiscrete { time: _, axis, value, discrete } => {
       let Some(axis) = scroll_axis(axis) else {
           self.error(
               client,
               dispatcher,
               zwlr_virtual_pointer_v1::Error::InvalidAxis as u32,
               "zwlr_virtual_pointer_v1.axis_discrete: unknown axis",
           );
           return Ok(());
       };
       self.scroll.add(axis, value, discrete);
   }
   Frame => {
       let Some(frame) = self.scroll.take_frame(monotonic_time_msec()) else {
           return Ok(());
       };
       if !self.accepts_input(state, dispatcher) {
           return Ok(());
       }
       seat::record_real_input(state, dispatcher);
       seat::handle_pointer_scroll(state, dispatcher, frame);
   }
   ```
   The `Destroy` arm is unchanged: a pending scroll is discarded with the object.

5. **`ARCHITECTURE.md`** — insert a new section immediately before
   `## 6. Linux Graphics Stack: The Lower Half`, after every existing `## 5.x`
   section (`POINTER_WARP_PLAN.md` runs first and adds `## 5.3 Client pointer
   warps` there; this one is `5.4` whether or not 5.3 exists):
   ```markdown
   ## 5.4 Virtual pointer

   `zwlr_virtual_pointer_v1` lets wayvnc, KDE Connect and `wlrctl` drive the pointer. It is hidden from sandboxed clients, like the virtual keyboard. Unlike virtual keys, its requests enter the same seat functions as libinput (`handle_pointer_motion`, `handle_pointer_motion_absolute`, `handle_pointer_button`, `handle_pointer_scroll`), so bindings, title-bar clicks, grabs, drags, pointer constraints and the lock gate treat it as a mouse. Accepted input restarts idle timers. Nothing is delivered while the session is paused.

   Motion and buttons apply at once; scroll requests wait for `frame` and become one scroll frame. Absolute motion spans the output given to `create_virtual_pointer_with_output`, or the whole layout when there is none or it is gone. Client timestamps are replaced by the compositor clock. Each virtual pointer remembers the buttons it pressed; a press of a button the seat already holds is dropped, and destroy or disconnect releases what is still held.
   ```

### Tests (add to the `mod tests` of `zwlr_virtual_pointer_v1.rs`)

Helper: give the scroll a target and read what it received.
```rust
use crate::{
    clients::ClientAction,
    input::{
        types::{SurfaceFocusPick, SurfaceRect},
        SurfaceFocus,
    },
    protocol_generated::WlSurfaceId,
    seat::{PointerAxisChange, PointerScrollDirection, PointerScrollFrame, PointerScrollSource, SeatClientEvent},
    wayland_objects::wl_surface::WlSurface,
};

/// Client 1 gets pointer focus on a surface; scroll goes to it.
fn focus_app(fixture: &mut Fixture) {
    let mut app = Client::new_for_tests(ClientId::from_raw(1));
    let (surface, _) = app.insert_object(
        &mut fixture.state,
        WlSurface::new(WlSurfaceId::from(5), app.client_id(), 6),
    );
    fixture.state.seat.pointer_focus = Some(SurfaceFocusPick {
        target: SurfaceFocus::new(surface),
        rect: SurfaceRect { x: 0, y: 0, width: 10, height: 10 },
    });
}

fn take_scroll_frames(fixture: &mut Fixture) -> Vec<PointerScrollFrame> {
    fixture
        .dispatcher
        .test_take_actions_for::<ClientAction, ClientId>(ClientId::from_raw(1))
        .into_iter()
        .filter_map(|action| match action {
            ClientAction::SeatEvent { event: SeatClientEvent::PointerScroll(frame) } => Some(frame),
            _ => None,
        })
        .collect()
}
```
Merge these `use` items into the existing test imports (no duplicates).

Tests (name — assertion; all use `new_fixture()` + `focus_app`):
- `axis_waits_for_frame` — opcode 5 `[1]` (finger), opcode 3 `[5, 0, fixed(3.5)]`
  → `take_scroll_frames` empty; opcode 4 `[]` → exactly one frame with
  `source == PointerScrollSource::Finger`, `vertical == Some(PointerAxisChange::Scroll { value: 3.5, discrete: None, value120: None, relative_direction: Some(PointerScrollDirection::Identical) })`,
  `horizontal == None`; `last_real_input().is_some()`.
- `axis_discrete_becomes_value120` — opcode 7 `[5, 0, fixed(15.0), 1]`, opcode 4 →
  `source == Wheel`, vertical `Scroll { value: 15.0, discrete: Some(1), value120: Some(120), relative_direction: Some(Identical) }`.
- `axis_requests_in_one_frame_add_up` — opcode 3 `[5, 0, fixed(2.0)]`, opcode 3
  `[5, 0, fixed(1.5)]`, opcode 3 `[5, 1, fixed(4.0)]`, opcode 4 → vertical value
  3.5, horizontal value 4.0 (both `discrete: None`).
- `axis_stop_is_delivered` — opcode 6 `[5, 1]`, opcode 4 → `horizontal == Some(PointerAxisChange::Stop)`,
  `vertical == None`.
- `the_source_does_not_carry_to_the_next_frame` — opcode 5 `[1]`, opcode 3
  `[5, 0, fixed(1.0)]`, opcode 4, opcode 3 `[5, 0, fixed(1.0)]`, opcode 4 → two
  frames, sources `Finger` then `Wheel`.
- `a_frame_without_scroll_delivers_nothing` — opcode 4 → no frame;
  `last_real_input().is_none()`.
- `scroll_is_dropped_while_the_session_is_paused` — `state.session_active = false`;
  opcode 3 `[5, 0, fixed(1.0)]`, opcode 4 → no frame; then
  `state.session_active = true`, opcode 4 → still no frame (the batch was emptied).

**Done when:** `cargo build` with no new warnings and `cargo test` pass (known
toolbox failures only); `grep -n '^## 5.4 Virtual pointer' ARCHITECTURE.md` prints one line, and it
is the last `## 5.x` heading before `## 6.`.

**Commit** (stage only this phase's files by name; message exactly):
```
Deliver virtual pointer scroll as one frame per frame request

Collect axis, axis_discrete, axis_stop and axis_source until frame and
pass them to handle_pointer_scroll as one scroll frame, with discrete
steps as value120. Scroll now reaches the focused client and counts as
activity. Document the virtual pointer in ARCHITECTURE.md.
```
Files: `src/wayland_objects/zwlr_virtual_pointer_v1.rs`, `ARCHITECTURE.md`.

---

## Open questions (DEFAULTs taken, the user may overrule)

1. **Client timestamps** — DEFAULT: replaced by the compositor clock (one time
   base for hardware and virtual events). jay/Hyprland/wlroots pass client time
   through. Changing it is a two-line edit (use `time` in each arm).
2. **Output gone** — DEFAULT: absolute motion falls back to the whole layout
   (jay, wlroots). Alternative: drop absolute motion for a pointer whose output
   vanished.
3. **Default axis source** — DEFAULT: `Wheel` when the frame had no
   `axis_source` (wlroots/Hyprland zero value).
4. **Virtual keyboard and idle** — this plan makes virtual pointer input count
   as activity; virtual keyboard keys still do not (`zwp_virtual_keyboard_v1`
   never calls `record_real_input`). Making them consistent is a separate change.
5. **Same button from two devices** — a virtual press of a button the seat
   already holds is dropped. The reverse (hardware press while the virtual
   pointer holds it) still reaches `handle_pointer_button` twice, as two
   hardware mice already do today; per-button press counting in the seat is out
   of scope.
6. **Privilege** — DEFAULT: every non-sandboxed client may bind (same as the
   virtual keyboard). A refused client would get inert pointers since the
   protocol has no refusal error.
