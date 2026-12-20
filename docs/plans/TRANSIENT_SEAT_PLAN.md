# ext-transient-seat: implementation plan

## Goal

Implement `ext_transient_seat_manager_v1` and `ext_transient_seat_v1`
(version 1, the only version) on top of the multi-seat model. A privileged
client (wayvnc, a remote-desktop server) creates a seat per remote user, binds
that seat's `wl_seat`, and creates `zwp_virtual_keyboard_v1` /
`zwlr_virtual_pointer_v1` on it. Remote input then drives only that seat: its
own pointer and visible cursor, its own keyboard focus, its own clipboard.
Destroying the `ext_transient_seat_v1` object (or disconnecting) removes the
seat.

Spec: `/usr/share/wayland-protocols/staging/ext-transient-seat/ext-transient-seat-v1.xml`
(in a toolbox: `/run/host/usr/share/...`).

| Interface | Requests (opcode) | Events (opcode) | Errors |
|---|---|---|---|
| `ext_transient_seat_manager_v1` | `create(seat: new_id<ext_transient_seat_v1>)` (0), `destroy` (1, destructor) | none | none |
| `ext_transient_seat_v1` | `destroy` (0, destructor) | `ready(global_name: uint)` (0), `denied` (1) | none |

Spec rules this plan implements:
- `ready` is sent exactly once, right after the seat is created **and its
  `wl_seat` global is advertised**, and only if creation was allowed.
- `denied` is sent exactly once, right after the object is created, and only
  if creation was denied. The client should then destroy the object.
- Destroying the `ext_transient_seat_v1` destroys the seat. "The actual seat
  may be removed sooner, in which case the transient seat object shall become
  inert."
- Destroying the manager leaves every transient seat it created alive.
- The protocol has no error enum: nothing in this plan sends a protocol error.

This plan is part of round 3. Read `PROTOCOLS_ROUND3_PLAN.md` first: its
"Rules for the implementer" apply to every phase here (stop and report on a
mismatch, `cargo build` with no new warnings, `cargo test`, commit with the
exact message via `git commit -F <file>`, never `--no-verify`). It runs
**last in track A**, after `INPUT_TIMESTAMPS_PLAN.md`, `TEXT_INPUT_V3_PLAN.md`
and `MULTI_SEAT_PLAN.md`.

Five phases, in order, one commit each, tree green after each.
`src/main.rs` has `#![allow(dead_code)]`, so a function that a later phase
calls does not warn.

### Staging and committing (every phase)

Same rule as `MULTI_SEAT_PLAN.md`:

```sh
cargo fmt
git add -u
git add <every new file the phase creates>   # only Phase 3 creates files
git status --short | grep -v '^??'
```

The last command must list only the files the phase's **Commit** block names.
Never use `git add -A` or `git add .`; never stage the untracked junk in the
tree (`src/#...#`, `core.*`, `*.md` plans, `__pycache__`). Then write the
phase's commit message (the text of its **Message** block, nothing else) to
`/tmp/ms_commit_msg.txt` and run `git commit -F /tmp/ms_commit_msg.txt`.

Reference behavior (not code):
- jay `~/github/jay/src/ifs/wl_seat/ext_transient_seat_manager_v1.rs` and
  `ext_transient_seat_v1.rs`: the global needs the `CAP_SEAT_MANAGER` client
  capability (privileged clients only), and `create` **always sends
  `denied`**. jay has no real transient seats. This plan implements them.
- Hyprland does not implement the protocol.
- wayvnc (the main user): after `create` it does one `wl_display_roundtrip`,
  then looks up the `wl_seat` whose registry name equals `ready.global_name`.
  So the client's registry must have received `wl_registry.global` for that
  name **before** the roundtrip's `wl_callback.done`. See D3.

---

## Preconditions (check before Phase 1; if one fails, stop and report)

Phase 0 of `PROTOCOLS_ROUND3_PLAN.md` and all of `MULTI_SEAT_PLAN.md` are
committed. Run each command from the repository root. Each must print at least
one line (the last one exactly one match):

```sh
rg -n 'ext_transient_seat_manager_v1, ExtTransientSeatManagerV1' src/wayland_objects/mod.rs
rg -n 'ext_transient_seat_v1, ExtTransientSeatV1' src/wayland_objects/mod.rs
rg -n 'pub mod ext_transient_seat_manager_v1' src/protocol_generated.rs
rg -n 'pub enum SeatOrigin' src/seats.rs
rg -n 'Transient,' src/seats.rs
rg -n 'pub const TOMBSTONE' src/seats.rs
rg -n 'fn tombstone_is_pristine' src/seats.rs
rg -n 'fn format_seats_lists_each_seat_and_its_devices' src/bin/temactl.rs
rg -n 'pub\(crate\) fn create_seat' src/seats.rs
rg -n 'pub\(crate\) fn remove_seat' src/seats.rs
rg -n 'pub\(crate\) fn seat_for_device' src/seats.rs
rg -n 'pub\(crate\) fn move_input_to_seat' src/seats.rs
rg -n 'pub\(crate\) fn apply_seat_config' src/seats.rs
rg -n 'seat_rules_changed: bool' src/seats.rs
rg -n 'pub\(crate\) fn check_move_device' src/seats.rs
rg -n 'pub\(crate\) fn move_device_by_name' src/seats.rs
rg -n 'pub\(crate\) fn note_virtual_pointer' src/seats.rs
rg -n 'pub\(crate\) fn note_seat_activity' src/seats.rs
rg -n 'pub\(crate\) fn for_seat' src/wayland_objects/wl_seat.rs
rg -n 'fn new_on' src/wayland_objects/wl_seat.rs
rg -n 'pub fn is_live' src/globals.rs
rg -n 'fn test_new' src/libinput.rs
rg -n 'pub\(crate\) fn global\(' src/seat.rs
rg -n 'pub\(crate\) fn has_pointer' src/seat.rs
rg -n 'pub fn origin' src/seat.rs
rg -n 'pub struct Seat \{' src/ipc/proto.rs
rg -n 'pub\(crate\) fn seats\(' src/ipc/snapshot.rs
rg -n 'fn format_seats' src/bin/temactl.rs
rg -n 'ZwpInputTimestampsManagerV1Global::new,' src/globals.rs
rg -n 'pub fn client_allows_virtual_pointer' src/state.rs
rg -n '^## 5\.9 Seats' ARCHITECTURE.md
rg -n -U 'Self \{\s*seat0,' src/seats.rs
```

`src/` contains untracked editor junk files named `src/#...#`. They are not
part of the build; ignore them in every search result and never stage them.

### Multi-seat symbols this plan uses (as `MULTI_SEAT_PLAN.md` defines them)

- `crate::seats::{SeatId, SeatId::SEAT0, SeatId::TOMBSTONE, Seats, SeatOrigin::{Default, Config, Ipc, Transient}, CreateSeatError, validate_seat_name, create_seat, remove_seat, seat_for_device, move_input_to_seat, apply_seat_config(state, dispatcher, seat_rules_changed), check_move_device, move_device_by_name, note_virtual_pointer, note_seat_activity(state, dispatcher, seat, now)}`.
- `Seats`: private fields `others`, `retired`, `next_id`, `serial`, `purge_order`, the `#[cfg(test)]` field `tombstone_touches` (added by review fixes),
  `tombstone`, `pub(crate) device_overrides`; `Seats::new(keyboard, tombstone_keyboard)` ending in
  a struct literal that starts `Self {` then `seat0,`; methods `contains`,
  `get`, `get_mut`, `ids`, `iter`, `by_name`, `Index`/`IndexMut` (a dead id
  indexes the tombstone seat, so `state.seats[dead]` never panics), and the
  test-only `tombstone_is_pristine()`. Dead-seat paths check `contains` and
  return before writing (multi-seat D1); fallbacks use
  `unwrap_or(SeatId::TOMBSTONE)`.
- `SeatState`: `id()`, `name()`, `origin()`, `global() -> Option<GlobalName>`,
  `has_pointer()`, `pointer_position()`, `keyboard_focus()`,
  `note_real_input(Instant)`, `last_real_input()`, fields
  `virtual_pointers`, `pointer_devices`.
- `crate::wayland_objects::wl_seat::{WlSeatGlobal::for_seat(seat), WlSeat::new_on(id, seat)}`
  (`new_on` is `#[cfg(test)]`, added by multi-seat Phase 7).
- `ZwlrVirtualPointerV1::accepts_input` returns `false` when its seat is not
  live; the manager's `create_virtual_pointer(seat, id)` uses the `wl_seat`'s
  `SeatId` and calls `note_virtual_pointer`.
- `ZwpVirtualKeyboardV1` has `seat: SeatId` (`on_seat`), returns early when
  its seat is not live, and passes `self.seat` to the seat functions.
- `crate::seat::record_real_input(state, dispatcher, seat)` calls
  `note_seat_activity`.
- `crate::libinput::Input::test_new(info, pointer, keyboard, seat)`.
- `Globals::is_live` and its guard at the top of
  `Client::handle_registry_global_added` (multi-seat Phase 10), plus the
  multi-seat test `create_then_remove_in_one_turn_is_never_announced`.
- `crate::config::{SeatConfig, DeviceMatch, InputDeviceInfo}`,
  `RuntimeConfig.seats`, the `[[seat]]` validation loop in
  `RuntimeConfig::compile` (`if !seen_seats.insert(seat.name.clone()) {`).
- `crate::ipc::proto::Seat { name, focused_window, devices }`,
  `crate::ipc::snapshot::seats`, `temactl` `format_seats`,
  `ClientManagerAction::{RegistryGlobalAdded, RegistryGlobalRemoved, PurgeRetiredSeats}`.
- `ARCHITECTURE.md` `## 5.9 Seats` (multi-seat Phase 14).

---

## Design (binding; every choice is made here)

### D1. Who sees what

- `ExtTransientSeatManagerV1Global` is added **unconditionally** in
  `Globals::initialize` (no config switch), as the last entry.
- The manager is **not** added to `SANDBOX_ALLOWED_INTERFACES` in
  `src/security_context.rs`, so sandboxed (security-context) clients never
  see it, and a sandboxed client that binds it anyway is disconnected by the
  existing check in `wl_registry.bind` (`ClientClass::may_see`). Same rule as
  jay (privileged only) and as `zwlr_virtual_pointer_manager_v1` here.
- The **`wl_seat` global of a transient seat** is hidden from sandboxed
  clients too (a remote user's seat is not for sandboxed apps). A new
  `Global::sandbox_hidden()` hook (default `false`) is checked in
  `ClientClass::may_see`; `WlSeatGlobal` returns a flag fixed at creation:
  `create_seat` builds the global with `WlSeatGlobal::for_transient_seat(id)`
  for `SeatOrigin::Transient`, and `for_seat(id)` otherwise. Since the
  initial listing (`iter_for`), the broadcast (`is_hidden_from`) and `bind`
  all go through `may_see`, one hook covers all three: a sandboxed client never
  gets `wl_registry.global` for it and is disconnected if it binds it. `wl_seat`
  stays on the allow-list, so seat0 and config/IPC seats stay visible to
  sandboxed clients.
- Xwayland is not sandboxed, so it sees and may bind every `wl_seat`,
  transient ones included (multi-seat Phase 10 decision). X keyboard focus,
  X selections and the X cursor still follow seat0 only (multi-seat D10).
- `State::client_allows_transient_seat(client)` (returns `true` today, next
  to `client_allows_virtual_pointer`) is checked by `create`; `false` answers
  `denied`. It keeps the hook in one place for a later privilege model.

### D2. Naming, limits, denial

- Name: `transient-<n>`, `n` from a counter in `Seats` that starts at 1 and
  is never reused while the compositor runs (`transient-1`, `transient-2`,
  ...). The longest name, `transient-4294967295`, is 20 bytes, so it always
  passes `validate_seat_name` (1 to 32 bytes of `[A-Za-z0-9_-]`).
- The prefix `transient-` is **reserved**: `[[seat]]` tables using it are a
  config error, and IPC `move_device` refuses it. So `create_seat` never
  fails with `NameTaken` for a transient seat in practice; if it fails
  anyway, the client gets `denied`.
- Limits: **8 live transient seats per client, 32 in total**
  (`MAX_TRANSIENT_SEATS_PER_CLIENT`, `MAX_TRANSIENT_SEATS`). Why: every seat
  costs a `wl_seat` global broadcast to every client, one `wl_pointer` /
  `wl_keyboard` per binding client, an xkb state and a cursor, and every
  global event loops over all seats. wayvnc makes one seat per connected
  viewer; 8 simultaneous viewers per server is far beyond normal use, and a
  per-client cap stops one buggy client from exhausting the total.
  Retired seats do not count.
- `denied` is sent when, checked in this order:
  `!state.client_allows_transient_seat(client)`; the client already holds 8
  live transient seats; 32 live transient seats exist; `create_seat` returned
  an error. Nothing else denies: a locked session or an inactive VT is not a
  reason (a remote user must be able to reach the lock screen).
- A denied object holds no seat. Its `destroy` only deletes it.

### D3. `ready` ordering

`create_seat` queues `ClientManagerAction::RegistryGlobalAdded`; the client
manager later queues one `ClientAction::RegistryGlobalAdded` per client. If
`ready` were written directly in the request handler, the creating client
would read `ready(name)` **before** `wl_registry.global(name)`, and wayvnc's
roundtrip would end before the global arrives. Therefore:

1. Phase 2 adds `Client::announce_global_now(state, dispatcher, name)`, which
   runs the existing `handle_registry_global_added` logic for one global on
   this client right away (`is_live`, sandbox and Xwayland filters included).
2. `handle_registry_global_added` skips a registry that was already offered
   the global (`state.globals.was_offered`), so the later broadcast does not
   announce it a second time. This also fixes an existing race: a registry
   created between `insert_global` and the broadcast used to hear of the
   global twice (once in its initial listing, once from the broadcast).
   The multi-seat `is_live` guard (a global withdrawn before the broadcast is
   never announced) stays the first check and is not duplicated here.
3. The manager's `create` handler calls `create_transient_seat`, then
   `client.announce_global_now(..)`, then sends `ready`. Both go to the
   same socket in this order.

### D4. Lifetime

- `ExtTransientSeatV1 { id, seat: Option<SeatId> }`. `seat` is `Some` only
  when `ready` was sent.
- `destroy` request and `on_client_disconnect`: take `seat` and call
  `crate::seats::remove_transient_seat(state, dispatcher, seat)`, which
  forgets the owner and calls `remove_seat` (all of multi-seat D11: release,
  withdraw the global, retire, purge after queued events). It does nothing
  for a seat that is no longer a live transient seat (the inert case of the
  spec).
- On disconnect, `remove_seat` may `dispatch_to` the closing client itself
  (for example `ClientAction::FinishSeatDataControlDevices`, or seat events
  from releasing focus). That is harmless: the runner drops actions for a
  removed model (`runner.rs`: "dropping action for removed model", a
  `log::warn!`), exactly as for the seat events every disconnect already
  queues. The client's other objects (its `wl_seat`, virtual pointer) may get
  their `on_client_disconnect` before or after the transient seat object;
  either order is safe, because their handlers do nothing for a seat that is
  no longer live (`note_virtual_pointer` and `release_pressed` check
  `contains`).
- Destroying the manager deletes only the manager object.
- A virtual pointer or keyboard that another client made on a removed
  transient seat stays alive but inert. A `wl_seat` bound after removal
  sends capabilities 0 (multi-seat D6).

### D5. Never a physical device

A transient seat only ever gets input from virtual devices.
- `seat_for_device` (new device): if the wanted name (IPC override or
  `[[seat]]` rule) resolves to a `Transient` seat, it returns `SeatId::SEAT0`.
- `apply_seat_config` (startup/reload): the per-device target that resolves to
  a `Transient` seat becomes `SeatId::SEAT0`. Its stale-seat removal only
  removes `SeatOrigin::Config` seats, its create loop skips names that exist,
  and its IPC-to-Config adoption only touches `Ipc` seats, so a reload never
  creates, removes or changes a transient seat.
- `move_input_to_seat`: returns without change when the target is
  `Transient` (defense in depth; every caller is guarded above).
- `check_move_device` (IPC `move_device`): first check, error
  ``cannot move devices to `NAME`: names starting with `transient-` belong to transient seats``
  for a reserved name or a transient seat. `move_device_by_name` calls it
  first, so no `Ipc` seat and no `device_overrides` entry with a reserved name
  is ever created.
- `RuntimeConfig::compile`: a `[[seat]]` whose name starts with `transient-`
  is a config error: ``seat name `NAME` is reserved for transient seats``.

### D6. Focus, cursor, idle, lock and other interactions

- On creation (multi-seat `create_seat`): no keyboard focus, no pointer
  focus, no device, pointer at the center of seat0's current output. No
  cursor is drawn until a virtual pointer exists on the seat
  (`has_pointer()` counts `virtual_pointers`; multi-seat Phase 12 composites
  every non-seat0 seat with a pointer). This plan adds **no** focus code.
- Keyboard focus is then set by that seat's own clicks (per-seat
  click-to-focus), by a newly mapped toplevel (multi-seat D5: a seat with no
  focused window takes it), and by xdg-activation / foreign-toplevel
  `activate` naming this seat. A window focused only by a transient seat is
  still xdg-"activated".
- **Idle (user decision).** Input on a `Transient` seat also counts as
  activity on seat0: `note_seat_activity` notes it for the seat and, for a
  transient seat, for `SeatId::SEAT0` too (seat0's idle clock and seat0's
  `ext_idle_notification_v1` objects). swayidle binds seat0, so a remote user
  keeps the screen from locking or blanking. Config and IPC seats keep
  multi-seat's per-seat behavior.
- **Virtual keyboard presses count as activity** (new for every seat):
  `zwp_virtual_keyboard_v1.key` with state pressed calls
  `seat::record_real_input(state, dispatcher, self.seat)`, next to its
  existing `wake_on_input`. Today virtual keys reset no idle timer; wayvnc
  typing must, and sway does the same for virtual keyboards. Releases do not
  count, like `wake_on_input`.
- Session lock: multi-seat D5 and Phase 9b apply unchanged. The lock gate is
  global, so a locked session blocks transient-seat input to normal clients
  like any other seat. A seat created while locked starts with no focus; a
  click with its virtual pointer on the lock surface focuses it, so a remote
  user can type the password. Its pre-lock focus is `None`, so unlock leaves
  it unfocused.
- Clipboard, primary selection and data-control are per seat (multi-seat):
  a remote user's clipboard is the transient seat's, separate from seat0's.
- **`wl_seat` capabilities: a conscious spec deviation.** The spec
  (`ext-transient-seat-v1.xml`, interface description: the `wl_seat` "does
  not generate input events on its own, or have any capabilities except
  those assigned to it by other protocol extensions") implies capabilities
  0 until a virtual device exists. tema advertises pointer + keyboard on
  every seat from the start (multi-seat D6), transient seats included. Why:
  clients bind `wl_pointer`/`wl_keyboard` from the capabilities event; with
  fixed capabilities they never miss the later change, and no event is
  generated without a virtual device anyway.

### D7. IPC

`proto::Seat` gains `origin: proto::SeatOrigin` (`"default"`, `"config"`,
`"ipc"`, `"transient"`; `#[serde(default)]` so older replies without it still
parse as `"default"`). `snapshot::seats` fills it. `temactl seats` prints an
`  Origin: <origin>` line under each `Seat <name>` line.

### D8. Documentation

`ARCHITECTURE.md` gets `## 5.10 Transient seats` right after the multi-seat
section `## 5.9 Seats`, before `## 6.` (`5.7` is input timestamps, `5.8` the
capture track, `5.9` seats).

---

## Generated names (from Phase 0, verify in `src/protocol_generated.rs`)

- Modules `protocol_generated::ext_transient_seat_manager_v1` and
  `protocol_generated::ext_transient_seat_v1`.
- Id types `ExtTransientSeatManagerV1Id`, `ExtTransientSeatV1Id`.
- `impl Constants for crate::wayland_objects::ext_transient_seat_manager_v1::ExtTransientSeatManagerV1`
  with `INTERFACE_NAME = "ext_transient_seat_manager_v1"`, `INTERFACE_VERSION = 1`;
  the same for `crate::wayland_objects::ext_transient_seat_v1::ExtTransientSeatV1`.
- `ext_transient_seat_manager_v1::Request::Create { seat: ExtTransientSeatV1Id }`
  (opcode 0) and `Request::Destroy` (opcode 1).
- `ext_transient_seat_v1::Request::Destroy` (opcode 0),
  `ext_transient_seat_v1::Event::Ready { global_name: u32 }` (opcode 0),
  `ext_transient_seat_v1::Event::Denied` (opcode 1).

If a name or shape differs, stop and report.

---

## Phase 1: transient seats in `src/seats.rs`, device guards, activity

**Goal:** `create_transient_seat` / `remove_transient_seat` exist with names,
owners and limits; no physical device can reach a transient seat; config and
IPC refuse the reserved prefix; activity on a transient seat also resets
seat0's idle; virtual keyboard presses count as activity. Nothing calls the
new seat functions yet except tests.

Files: `src/seats.rs`, `src/config.rs`, `config.toml.example`,
`src/wayland_objects/zwp_virtual_keyboard_v1.rs`,
`src/wayland_objects/ext_idle_notifier_v1.rs` (tests), and
`src/wayland_objects/wl_seat.rs` only if Step 7 needs it.

### Step 1: constants and error type (`src/seats.rs`)

Add after `pub const SEAT0_NAME: &str = "seat0";`:

```rust
/// Names of ext-transient-seat seats start with this. Config and IPC may not use it.
pub const TRANSIENT_SEAT_PREFIX: &str = "transient-";

/// Live transient seats one client may hold. wayvnc makes one per viewer.
pub const MAX_TRANSIENT_SEATS_PER_CLIENT: usize = 8;

/// Live transient seats over every client. Each one is a `wl_seat` global
/// announced to every client, plus an xkb state and a cursor.
pub const MAX_TRANSIENT_SEATS: usize = 32;

/// `true` for names reserved for transient seats.
pub(crate) fn is_reserved_seat_name(name: &str) -> bool {
    name.starts_with(TRANSIENT_SEAT_PREFIX)
}

/// Why `ext_transient_seat_manager_v1.create` got `denied`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransientSeatDenied {
    /// `State::client_allows_transient_seat` refused the client.
    NotAllowed,
    /// The client already holds `MAX_TRANSIENT_SEATS_PER_CLIENT` live transient seats.
    ClientLimit,
    /// `MAX_TRANSIENT_SEATS` live transient seats exist.
    GlobalLimit,
    /// `create_seat` refused the name.
    Create(CreateSeatError),
}
```

(`CreateSeatError` is defined further down the same file by multi-seat; order
in the file does not matter to Rust.)

### Step 2: bookkeeping in `Seats`

In `pub struct Seats`, after its last field, add:

```rust
    /// Owner of every transient seat created through ext-transient-seat.
    /// Entries of seats that are no longer live are ignored and removed by
    /// `remove_transient_seat`.
    transient_owners: BTreeMap<SeatId, crate::clients::ClientId>,
    /// Number of the next transient seat name. Starts at 1, never reused.
    next_transient: u32,
```

`Seats::new` ends in exactly one struct literal that starts `Self {` followed
by `seat0,` (the precondition `rg -n -U 'Self \{\s*seat0,' src/seats.rs`
printed exactly one match). Add these two lines as the last fields of that
literal:

```rust
            transient_owners: BTreeMap::new(),
            next_transient: 1,
```

Add a new `impl Seats` block (anywhere after the struct):

```rust
impl Seats {
    fn live_transient_owners(&self) -> impl Iterator<Item = crate::clients::ClientId> + '_ {
        self.transient_owners
            .iter()
            .filter(|(seat, _)| self.contains(**seat))
            .map(|(_, owner)| *owner)
    }

    /// Live transient seats over every client.
    pub(crate) fn transient_count(&self) -> usize {
        self.live_transient_owners().count()
    }

    /// Live transient seats `client` holds.
    pub(crate) fn transient_count_for(&self, client: crate::clients::ClientId) -> usize {
        self.live_transient_owners()
            .filter(|owner| *owner == client)
            .count()
    }

    /// Client that created transient seat `seat`.
    pub(crate) fn transient_owner(&self, seat: SeatId) -> Option<crate::clients::ClientId> {
        self.transient_owners.get(&seat).copied()
    }

    fn next_transient_name(&mut self) -> String {
        let number = self.next_transient;
        self.next_transient = self.next_transient.wrapping_add(1).max(1);
        format!("{TRANSIENT_SEAT_PREFIX}{number}")
    }
}
```

### Step 3: create and remove (`src/seats.rs`)

Add next to `remove_seat`:

```rust
/// ext-transient-seat `create`: a new seat `transient-<n>` owned by `client`.
/// It has no device; virtual pointers and keyboards bound to its `wl_seat`
/// drive it.
pub(crate) fn create_transient_seat(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    client: ClientId,
) -> Result<SeatId, TransientSeatDenied> {
    if state.seats.transient_count_for(client) >= MAX_TRANSIENT_SEATS_PER_CLIENT {
        return Err(TransientSeatDenied::ClientLimit);
    }
    if state.seats.transient_count() >= MAX_TRANSIENT_SEATS {
        return Err(TransientSeatDenied::GlobalLimit);
    }
    let name = state.seats.next_transient_name();
    let seat = create_seat(state, dispatcher, &name, SeatOrigin::Transient)
        .map_err(TransientSeatDenied::Create)?;
    state.seats.transient_owners.insert(seat, client);
    Ok(seat)
}

/// ext-transient-seat `destroy` or client disconnect. Removes `seat` only when
/// it is a transient seat made by `create_transient_seat`; returns whether a
/// seat was removed.
pub(crate) fn remove_transient_seat(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: SeatId,
) -> bool {
    if state.seats.transient_owners.remove(&seat).is_none() {
        return false;
    }
    remove_seat(state, dispatcher, seat)
}
```

(`ClientId` is imported in `src/seats.rs` by multi-seat Phase 10:
`clients::{ClientAction, ClientId, ClientManagerAction}`. If it is not, add
it to that `use`.)

### Step 4: device guards (`src/seats.rs`)

1. `seat_for_device`: replace

   ```rust
       if let Some(seat) = state.seats.by_name(&name) {
           return seat;
       }
   ```
   with
   ```rust
       if let Some(seat) = state.seats.by_name(&name) {
           // A transient seat never gets a physical device.
           if state.seats[seat].origin() == SeatOrigin::Transient {
               return SeatId::SEAT0;
           }
           return seat;
       }
   ```

2. `move_input_to_seat`: replace the line
   `    if old == seat || !state.seats.contains(seat) {`
   with
   ```rust
       if old == seat
           || !state.seats.contains(seat)
           || state.seats[seat].origin() == SeatOrigin::Transient
       {
   ```
   (the body `return;` and closing `}` stay).

3. `apply_seat_config`, in the loop over `inputs`: replace

   ```rust
           let seat = match state.seats.by_name(&name) {
               Some(seat) => seat,
   ```
   with
   ```rust
           let seat = match state.seats.by_name(&name) {
               // A transient seat never gets a physical device.
               Some(seat) if state.seats[seat].origin() == SeatOrigin::Transient => SeatId::SEAT0,
               Some(seat) => seat,
   ```
   (the `None => create_seat(..)` arm stays).

4. `check_move_device`: insert as its **first** statement:
   ```rust
       if is_reserved_seat_name(seat)
           || state
               .seats
               .by_name(seat)
               .is_some_and(|id| state.seats[id].origin() == SeatOrigin::Transient)
       {
           return Err(format!(
               "cannot move devices to `{seat}`: names starting with `{TRANSIENT_SEAT_PREFIX}` belong to transient seats"
           ));
       }
   ```
   `move_device_by_name` starts with `check_move_device(state, device, seat)?;`
   before it touches `device_overrides`; if it does not, stop and report.

### Step 5: config (`src/config.rs`, `config.toml.example`)

In `RuntimeConfig::compile`, in the `[[seat]]` loop, insert right before the
line `if !seen_seats.insert(seat.name.clone()) {`:

```rust
        if crate::seats::is_reserved_seat_name(&seat.name) {
            bail!("seat name `{}` is reserved for transient seats", seat.name);
        }
```

`config.toml.example`: right after the line
`# Names: 1 to 32 characters from A-Z a-z 0-9 _ -.`
add the line
`# Names starting with "transient-" are reserved for remote-desktop seats.`
If that anchor line is missing, stop and report.

### Step 6: transient activity also resets seat0 (`src/seats.rs`)

Replace the body of `note_seat_activity` (multi-seat Phase 9a: the two
statements `note_real_input` then `on_activity`, possibly preceded by an
`if !state.seats.contains(seat) { return; }` guard) with the body below. It
starts with that dead-seat guard (multi-seat D1: a dead-seat path returns
before writing any seat state, so the tombstone stays pristine), and the
transient-to-seat0 branch comes after it:

```rust
    if !state.seats.contains(seat) {
        // A removed seat: write nothing (not even the tombstone).
        return;
    }
    state.seats[seat].note_real_input(now);
    crate::wayland_objects::ext_idle_notification_v1::on_activity(state, dispatcher, seat, now);
    // A remote user (ext-transient-seat) is a user of this session: seat0's
    // idle clients (swayidle binds seat0) must not lock or blank under them.
    if seat != SeatId::SEAT0 && state.seats[seat].origin() == SeatOrigin::Transient {
        state.seats.seat0.note_real_input(now);
        crate::wayland_objects::ext_idle_notification_v1::on_activity(
            state,
            dispatcher,
            SeatId::SEAT0,
            now,
        );
    }
```

If the body contains anything other than those two statements and that
optional guard, stop and report.

### Step 7: virtual keyboard presses are activity (`src/wayland_objects/zwp_virtual_keyboard_v1.rs`)

In the `Key` arm of `on`, the block

```rust
                if pressed {
                    crate::output_power::wake_on_input(state, dispatcher);
                }
```
becomes
```rust
                if pressed {
                    crate::output_power::wake_on_input(state, dispatcher);
                    // Typing is user activity on this seat (and on seat0 for a
                    // transient seat, see `seats::note_seat_activity`).
                    seat::record_real_input(state, dispatcher, self.seat);
                }
```

The test below inserts `WlSeat::new_on(..)` from another module. If `new_on`
is `#[cfg(test)] fn` without `pub(crate)`, make it `#[cfg(test)] pub(crate) fn`
in `src/wayland_objects/wl_seat.rs` (test-only visibility change).

### Tests

`src/seats.rs`, in `mod tests` (add any missing `use` at the top of the
module; `super::*` brings the items of this file):

```rust
    fn info(name: &str, sysname: &str) -> crate::config::InputDeviceInfo {
        crate::config::InputDeviceInfo {
            name: name.into(),
            sysname: sysname.into(),
            id_path: None,
        }
    }
```
(skip this helper if multi-seat's tests already define `info` with this
signature in the same module.)

```rust
    #[test]
    fn transient_seats_get_fresh_reserved_names() {
        let mut state = crate::test_support::state_for_tests();
        let mut d = crate::runner::Dispatcher::default();
        let client = crate::clients::ClientId::from_raw(1);
        let first = create_transient_seat(&mut state, &mut d, client).unwrap();
        let second = create_transient_seat(&mut state, &mut d, client).unwrap();
        assert_eq!(state.seats[first].name(), "transient-1");
        assert_eq!(state.seats[second].name(), "transient-2");
        assert_eq!(state.seats[first].origin(), SeatOrigin::Transient);
        assert!(state.seats[first].global().is_some());
        assert_eq!(state.seats.transient_owner(first), Some(client));
        assert!(remove_transient_seat(&mut state, &mut d, first));
        assert!(!state.seats.contains(first));
        let third = create_transient_seat(&mut state, &mut d, client).unwrap();
        assert_eq!(state.seats[third].name(), "transient-3");
    }

    #[test]
    fn transient_seats_are_capped_per_client_and_in_total() {
        let mut state = crate::test_support::state_for_tests();
        let mut d = crate::runner::Dispatcher::default();
        let first_client = crate::clients::ClientId::from_raw(1);
        for _ in 0..MAX_TRANSIENT_SEATS_PER_CLIENT {
            create_transient_seat(&mut state, &mut d, first_client).unwrap();
        }
        assert_eq!(
            create_transient_seat(&mut state, &mut d, first_client),
            Err(TransientSeatDenied::ClientLimit)
        );
        let mut raw: u64 = 2;
        while state.seats.transient_count() < MAX_TRANSIENT_SEATS {
            let client = crate::clients::ClientId::from_raw(raw);
            for _ in 0..MAX_TRANSIENT_SEATS_PER_CLIENT {
                if state.seats.transient_count() == MAX_TRANSIENT_SEATS {
                    break;
                }
                create_transient_seat(&mut state, &mut d, client).unwrap();
            }
            raw += 1;
        }
        assert_eq!(
            create_transient_seat(&mut state, &mut d, crate::clients::ClientId::from_raw(100)),
            Err(TransientSeatDenied::GlobalLimit)
        );
        let owned = state
            .seats
            .ids()
            .into_iter()
            .find(|seat| state.seats.transient_owner(*seat) == Some(first_client))
            .unwrap();
        assert!(remove_transient_seat(&mut state, &mut d, owned));
        assert!(create_transient_seat(&mut state, &mut d, first_client).is_ok());
    }

    #[test]
    fn remove_transient_seat_ignores_other_seats() {
        let mut state = crate::test_support::state_for_tests();
        let mut d = crate::runner::Dispatcher::default();
        let desk = create_seat(&mut state, &mut d, "desk", SeatOrigin::Ipc).unwrap();
        assert!(!remove_transient_seat(&mut state, &mut d, desk));
        assert!(state.seats.contains(desk));
        assert!(!remove_transient_seat(&mut state, &mut d, SeatId::SEAT0));
    }

    #[test]
    fn devices_never_go_to_a_transient_seat() {
        let mut state = crate::test_support::state_for_tests();
        let mut d = crate::runner::Dispatcher::default();
        let seat =
            create_transient_seat(&mut state, &mut d, crate::clients::ClientId::from_raw(1))
                .unwrap();
        let input = state.inputs.insert(crate::libinput::Input::test_new(
            info("Kbd", "event7"),
            true,
            true,
            SeatId::SEAT0,
        ));
        // A rule naming the transient seat cannot come from a config file
        // (compile rejects it); set it directly to test the runtime guards.
        state.config.seats = vec![crate::config::SeatConfig {
            name: "transient-1".into(),
            devices: vec![crate::config::DeviceMatch {
                name: Some("Kbd".into()),
                sysname: None,
                id_path: None,
            }],
        }];
        assert_eq!(seat_for_device(&mut state, &mut d, &info("Kbd", "event7")), SeatId::SEAT0);
        apply_seat_config(&mut state, &mut d, true);
        assert_eq!(state.inputs.try_get(input).unwrap().seat(), SeatId::SEAT0);
        move_input_to_seat(&mut state, &mut d, input, seat);
        assert_eq!(state.inputs.try_get(input).unwrap().seat(), SeatId::SEAT0);
        assert_eq!(state.seats[seat].pointer_devices, 0);
        assert!(state.seats.contains(seat));
        assert_eq!(state.seats[seat].origin(), SeatOrigin::Transient);
        state.config.seats = vec![];
        apply_seat_config(&mut state, &mut d, true);
        assert!(state.seats.contains(seat), "a reload leaves transient seats alone");
    }

    #[test]
    fn move_device_to_a_transient_seat_is_refused() {
        let mut state = crate::test_support::state_for_tests();
        let mut d = crate::runner::Dispatcher::default();
        create_transient_seat(&mut state, &mut d, crate::clients::ClientId::from_raw(1)).unwrap();
        state.inputs.insert(crate::libinput::Input::test_new(
            info("Mouse", "event3"),
            true,
            false,
            SeatId::SEAT0,
        ));
        let error = check_move_device(&state, "event3", "transient-1").unwrap_err();
        assert!(error.contains("transient seats"), "{error}");
        let error = move_device_by_name(&mut state, &mut d, "event3", "transient-9").unwrap_err();
        assert!(error.contains("transient seats"), "{error}");
        assert!(state.seats.by_name("transient-9").is_none());
        assert!(state.seats.device_overrides.is_empty());
    }

    #[test]
    fn transient_activity_also_counts_for_seat0() {
        let mut state = crate::test_support::state_for_tests();
        let mut d = crate::runner::Dispatcher::default();
        let long_ago = std::time::Instant::now() - std::time::Duration::from_secs(60);
        state.seats.seat0.note_real_input(long_ago);
        let desk = create_seat(&mut state, &mut d, "desk", SeatOrigin::Config).unwrap();
        let now = std::time::Instant::now();
        note_seat_activity(&mut state, &mut d, desk, now);
        assert_eq!(state.seats.seat0.last_real_input(), Some(long_ago));
        let transient =
            create_transient_seat(&mut state, &mut d, crate::clients::ClientId::from_raw(1))
                .unwrap();
        note_seat_activity(&mut state, &mut d, transient, now);
        assert_eq!(state.seats[transient].last_real_input(), Some(now));
        assert_eq!(state.seats.seat0.last_real_input(), Some(now));

        // A removed transient seat no longer counts and writes nothing.
        assert!(remove_transient_seat(&mut state, &mut d, transient));
        state.seats.purge_retired();
        let later = now + std::time::Duration::from_secs(1);
        note_seat_activity(&mut state, &mut d, transient, later);
        assert_eq!(state.seats.seat0.last_real_input(), Some(now));
        assert!(state.seats.tombstone_is_pristine());
    }
```

`src/wayland_objects/ext_idle_notifier_v1.rs` tests (reuse the file's
`new_fixture`, `get_idle`, `notices`; the fixture's `wl_seat` 3 is seat0):

```rust
    #[test]
    fn activity_on_a_transient_seat_resumes_a_seat0_notification() {
        let mut fixture = new_fixture(2);
        // A zero timeout idles at once and idles again right after a resume.
        get_idle(&mut fixture, 7, 0);
        assert_eq!(notices(&fixture), vec![IdleNotice::Idled]);

        let desk = crate::seats::create_seat(
            &mut fixture.state,
            &mut fixture.dispatcher,
            "desk",
            crate::seats::SeatOrigin::Config,
        )
        .unwrap();
        crate::seats::note_seat_activity(
            &mut fixture.state,
            &mut fixture.dispatcher,
            desk,
            std::time::Instant::now(),
        );
        assert_eq!(notices(&fixture), vec![IdleNotice::Idled]);

        let transient = crate::seats::create_transient_seat(
            &mut fixture.state,
            &mut fixture.dispatcher,
            ClientId::from_raw(9),
        )
        .unwrap();
        crate::seats::note_seat_activity(
            &mut fixture.state,
            &mut fixture.dispatcher,
            transient,
            std::time::Instant::now(),
        );
        assert_eq!(
            notices(&fixture),
            vec![IdleNotice::Idled, IdleNotice::Resumed, IdleNotice::Idled]
        );
    }
```

`src/wayland_objects/zwp_virtual_keyboard_v1.rs` tests (reuse the file's
`new_fixture`, `call`, `text_fd`, `KEYMAP`; add `use crate::seats::SeatId;`
or write the paths in full):

```rust
    #[test]
    fn a_virtual_key_on_a_transient_seat_is_activity_on_seat0_too() {
        let mut fixture = new_fixture();
        let transient = crate::seats::create_transient_seat(
            &mut fixture.state,
            &mut fixture.dispatcher,
            fixture.vk.client_id(),
        )
        .unwrap();
        // wl_seat 41 is the transient seat; virtual keyboard 42 on it.
        let _ = fixture.vk.insert_object(
            &mut fixture.state,
            WlSeat::new_on(WlSeatId::from(41), transient),
        );
        call(&mut fixture.vk, &mut fixture.state, &mut fixture.dispatcher, 6, 0, &[41, 42], None)
            .unwrap();
        let (fd, size) = text_fd(KEYMAP);
        call(
            &mut fixture.vk,
            &mut fixture.state,
            &mut fixture.dispatcher,
            42,
            0,
            &[wl_keyboard::KeymapFormat::XkbV1 as u32, size],
            Some(fd),
        )
        .unwrap();
        let long_ago = std::time::Instant::now() - std::time::Duration::from_secs(60);
        fixture.state.seats.seat0.note_real_input(long_ago);
        // key(time 10, key 1, pressed)
        call(&mut fixture.vk, &mut fixture.state, &mut fixture.dispatcher, 42, 1, &[10, 1, 1], None)
            .unwrap();
        assert!(fixture.state.seats[transient].last_real_input().is_some());
        assert!(fixture.state.seats.seat0.last_real_input() > Some(long_ago));
    }

    #[test]
    fn a_virtual_key_release_is_not_activity() {
        let mut fixture = new_fixture();
        send_keymap(&mut fixture, KEYMAP);
        call(&mut fixture.vk, &mut fixture.state, &mut fixture.dispatcher, 40, 1, &[10, 1, 1], None)
            .unwrap();
        let long_ago = std::time::Instant::now() - std::time::Duration::from_secs(60);
        fixture.state.seats.seat0.note_real_input(long_ago);
        call(&mut fixture.vk, &mut fixture.state, &mut fixture.dispatcher, 40, 1, &[11, 1, 0], None)
            .unwrap();
        assert_eq!(fixture.state.seats.seat0.last_real_input(), Some(long_ago));
    }
```

`src/config.rs` tests (next to `rejects_duplicate_compiled_bindings`):

```rust
    #[test]
    fn seat_rules_reject_reserved_transient_names() {
        let xkb = Xkb::new();
        let parsed: ConfigFile = toml::from_str(
            r#"
            [[seat]]
            name = "transient-1"
            devices = [{ sysname = "event7" }]
            "#,
        )
        .unwrap();

        let error = RuntimeConfig::compile(PathBuf::from("config.toml"), parsed, &xkb).unwrap_err();
        assert!(error.to_string().contains("reserved for transient seats"), "{error}");
    }
```

If `SeatConfig` / `DeviceMatch` have fields other than the ones used above,
stop and report.

**Done when:** `cargo build` (no new warnings) and `cargo test` pass.

**Commit:** run the staging block. `git status --short | grep -v '^??'` must
list exactly: `src/seats.rs`, `src/config.rs`, `config.toml.example`,
`src/wayland_objects/zwp_virtual_keyboard_v1.rs`,
`src/wayland_objects/ext_idle_notifier_v1.rs`, and
`src/wayland_objects/wl_seat.rs` only if Step 7 changed it. Message:
```
Add transient seats to the seat container

create_transient_seat makes a seat named transient-<n>, owned by a
client, at most 8 per client and 32 in total. remove_transient_seat
removes only such seats. Physical devices never go to a transient
seat, and config tables and IPC move_device refuse the reserved
transient- prefix. Activity on a transient seat also resets seat0's
idle, and virtual keyboard presses now count as activity.
```

---

## Phase 2: registry: early announcement, sandbox-hidden transient seats

**Goal:** `Client::announce_global_now` sends one global to this client's
registries immediately, no registry is ever told about the same global twice
(D3), and the `wl_seat` global of a transient seat is invisible to sandboxed
clients (D1).

Files: `src/clients.rs`, `src/globals.rs`, `src/wayland_objects/wl_seat.rs`,
`src/seats.rs`, `src/wayland_objects/wl_registry.rs`.

### Step 1: no duplicate announcements (`src/clients.rs`)

In `fn handle_registry_global_added`, keep the multi-seat `is_live` guard
where it is (first statement after `let global_name = ...;`), and replace

```rust
        for registry in registries {
            registry
                .rref(state)
                .send_global(dispatcher, name, interface.clone(), version);
```
with
```rust
        for registry in registries {
            // A registry hears of a global once: its initial listing or
            // `announce_global_now` may already have sent it.
            if state.globals.was_offered(global_name, registry) {
                continue;
            }
            registry
                .rref(state)
                .send_global(dispatcher, name, interface.clone(), version);
```

### Step 2: `announce_global_now` (`src/clients.rs`)

Add right after `handle_registry_global_added`, in the same `impl Client`:

```rust
    /// Announce global `name` to this client's registries now, instead of
    /// waiting for the `ClientAction::RegistryGlobalAdded` broadcast (which
    /// then skips these registries). Used when the next event names the
    /// global, like `ext_transient_seat_v1.ready`.
    pub(crate) fn announce_global_now(
        &self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        name: crate::globals::GlobalName,
    ) {
        let Some((interface, version)) = state
            .globals
            .iter()
            .find(|(global_name, _)| *global_name == name)
            .map(|(_, global)| {
                let (interface, version) = crate::globals::Global::interface(&**global);
                (interface.to_string(), version)
            })
        else {
            return;
        };
        self.handle_registry_global_added(state, dispatcher, name.as_u32(), interface, version);
    }
```

### Step 3: the `sandbox_hidden` hook (`src/globals.rs`)

In `pub trait Global`, right after `fn xwayland_only(&self) -> bool { false }`,
add:

```rust
    /// Sandboxed (security-context) clients may not see or bind this global,
    /// whatever its interface. The `wl_seat` of a transient seat uses it.
    fn sandbox_hidden(&self) -> bool {
        false
    }
```

In `impl ClientClass`, `may_see` becomes:

```rust
    pub fn may_see(self, global: &dyn Global) -> bool {
        (self.xwayland || !global.xwayland_only())
            && (!self.sandboxed
                || (!global.sandbox_hidden()
                    && crate::security_context::sandbox_may_see(global.interface().0)))
    }
```

### Step 4: `WlSeatGlobal` knows it is transient (`src/wayland_objects/wl_seat.rs`, `src/seats.rs`)

`wl_seat.rs`:
- `pub struct WlSeatGlobal { seat: SeatId }` gets a second field:
  ```rust
  /// Hidden from sandboxed clients: the wl_seat of a transient seat.
  sandbox_hidden: bool,
  ```
- Every `WlSeatGlobal` struct literal (in `new` and `for_seat`; the compiler
  reports any other with `E0063`) gets `sandbox_hidden: false`.
- Add next to `for_seat`:
  ```rust
  /// The wl_seat global of an ext-transient-seat seat. Sandboxed clients
  /// never see it; Xwayland and other clients do.
  pub(crate) fn for_transient_seat(seat: SeatId) -> Box<dyn Global> {
      Box::new(Self { seat, sandbox_hidden: true })
  }
  ```
- In `impl Global for WlSeatGlobal`, add:
  ```rust
  fn sandbox_hidden(&self) -> bool {
      self.sandbox_hidden
  }
  ```

`seats.rs`, in `create_seat`, replace the line
`    let global = crate::wayland_objects::wl_seat::WlSeatGlobal::for_seat(id);`
with
```rust
    let global = if origin == SeatOrigin::Transient {
        crate::wayland_objects::wl_seat::WlSeatGlobal::for_transient_seat(id)
    } else {
        crate::wayland_objects::wl_seat::WlSeatGlobal::for_seat(id)
    };
```

### Tests (`src/wayland_objects/wl_registry.rs`, `mod tests`)

The case "created and removed before the broadcast is never announced" is
already covered by multi-seat's `create_then_remove_in_one_turn_is_never_announced`
(`src/clients.rs` tests) and `a_vanished_global_is_never_announced`
(`src/wayland_objects/wl_registry.rs`, renamed by multi-seat Phase 10). Do not
touch either; both must keep passing. Add the helper next to `sent`:

```rust
    fn sent_count(dispatcher: &Dispatcher, text: &str) -> usize {
        let mut count = 0;
        dispatcher.test_for_each_queued_action::<IoUringAction>(|action| {
            if let IoUringAction::Sendmsg { buffer, .. } = action {
                count += buffer
                    .windows(text.len())
                    .filter(|window| *window == text.as_bytes())
                    .count();
            }
        });
        count
    }
```

and the tests (`UnlistedGlobal` has interface `"test-global"`):

```rust
    #[test]
    fn a_global_announced_early_is_not_announced_again() {
        let mut state = state_for_tests();
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let mut dispatcher = Dispatcher::default();
        registry(&mut client, &mut state, &mut dispatcher);
        let name = state.insert_global(Box::new(UnlistedGlobal));
        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            client.announce_global_now(&mut state, &mut client_dispatcher, name);
        }
        assert_eq!(sent_count(&dispatcher, "test-global"), 1);
        assert!(offered(&client, &state, name));

        client
            .process(
                &mut state,
                ClientAction::RegistryGlobalAdded {
                    name: name.as_u32(),
                    interface: "test-global".to_string(),
                    version: 1,
                },
                &mut dispatcher,
            )
            .unwrap();
        assert_eq!(sent_count(&dispatcher, "test-global"), 1);
    }

    #[test]
    fn a_registry_that_listed_a_global_is_not_told_again() {
        let mut state = state_for_tests();
        let name = state.insert_global(Box::new(UnlistedGlobal));
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let mut dispatcher = Dispatcher::default();
        registry(&mut client, &mut state, &mut dispatcher);
        assert_eq!(sent_count(&dispatcher, "test-global"), 1);

        client
            .process(
                &mut state,
                ClientAction::RegistryGlobalAdded {
                    name: name.as_u32(),
                    interface: "test-global".to_string(),
                    version: 1,
                },
                &mut dispatcher,
            )
            .unwrap();
        assert_eq!(sent_count(&dispatcher, "test-global"), 1);
    }

    #[test]
    fn a_transient_wl_seat_is_hidden_from_sandboxed_clients_only() {
        let mut state = state_for_tests();
        let mut d = Dispatcher::default();
        let desk =
            crate::seats::create_seat(&mut state, &mut d, "desk", crate::seats::SeatOrigin::Config)
                .unwrap();
        let transient =
            crate::seats::create_transient_seat(&mut state, &mut d, ClientId::from_raw(9))
                .unwrap();
        let desk_name = state.seats[desk].global().unwrap();
        let transient_name = state.seats[transient].global().unwrap();

        let mut sandboxed = sandboxed_client(1);
        let mut normal = Client::new_for_tests(ClientId::from_raw(2));
        let mut xwayland = Client::new_xwayland_for_tests(ClientId::from_raw(3));
        let mut sandboxed_dispatcher = Dispatcher::default();
        let mut normal_dispatcher = Dispatcher::default();
        let mut xwayland_dispatcher = Dispatcher::default();
        let registry_id = registry(&mut sandboxed, &mut state, &mut sandboxed_dispatcher);
        registry(&mut normal, &mut state, &mut normal_dispatcher);
        registry(&mut xwayland, &mut state, &mut xwayland_dispatcher);

        assert!(offered(&sandboxed, &state, desk_name));
        assert!(!offered(&sandboxed, &state, transient_name));
        assert!(offered(&normal, &state, transient_name));
        assert!(offered(&xwayland, &state, transient_name));

        let mut bind = request(u32::from(registry_id), 0);
        bind.uint(transient_name.as_u32());
        bind.string("wl_seat");
        bind.uint(1);
        bind.id(9u32);
        dispatch_request(&mut sandboxed, &mut state, &mut sandboxed_dispatcher, registry_id, bind);
        assert!(sandboxed_dispatcher.test_has_queued_action(|action: &ClientManagerAction| {
            matches!(action, ClientManagerAction::Close { id } if *id == sandboxed.client_id())
        }));
    }

    #[test]
    fn a_transient_wl_seat_added_later_is_not_sent_to_a_sandboxed_client() {
        let mut state = state_for_tests();
        let mut sandboxed = sandboxed_client(1);
        let mut normal = Client::new_for_tests(ClientId::from_raw(2));
        let mut sandboxed_dispatcher = Dispatcher::default();
        let mut normal_dispatcher = Dispatcher::default();
        registry(&mut sandboxed, &mut state, &mut sandboxed_dispatcher);
        registry(&mut normal, &mut state, &mut normal_dispatcher);
        let mut d = Dispatcher::default();
        let transient =
            crate::seats::create_transient_seat(&mut state, &mut d, ClientId::from_raw(9))
                .unwrap();
        let name = state.seats[transient].global().unwrap();
        let action = || ClientAction::RegistryGlobalAdded {
            name: name.as_u32(),
            interface: "wl_seat".to_string(),
            version: 1,
        };
        sandboxed
            .process(&mut state, action(), &mut sandboxed_dispatcher)
            .unwrap();
        normal
            .process(&mut state, action(), &mut normal_dispatcher)
            .unwrap();

        assert!(!offered(&sandboxed, &state, name));
        assert!(offered(&normal, &state, name));
    }
```

Every existing registry test must keep passing unchanged. If one fails
because it expected a second announcement, stop and report.

**Done when:** build and tests pass.

**Commit:** run the staging block. `git status --short | grep -v '^??'` must
list exactly: `src/clients.rs`, `src/globals.rs`,
`src/wayland_objects/wl_seat.rs`, `src/seats.rs`,
`src/wayland_objects/wl_registry.rs`. Message:
```
Announce a global once and hide transient wl_seats from sandboxes

A registry that already got a global, from its initial listing or from
the new Client::announce_global_now, skips the later broadcast. This
removes duplicate wl_registry.global events for registries created
while a global was being added, and lets a request handler announce a
new global to its own client before an event that names it. A new
Global::sandbox_hidden hook hides the wl_seat of transient seats from
sandboxed clients; Xwayland and other clients still see it.
```

---

## Phase 3: the protocol objects and the global

**Goal:** non-sandboxed clients see `ext_transient_seat_manager_v1` v1;
`create` makes a transient seat and sends `ready` after the client's registry
got the `wl_seat` global, or sends `denied`; `destroy` and disconnect remove
the seat; sandboxed clients never see the manager.

Files: `src/wayland_objects/ext_transient_seat_manager_v1.rs` (new),
`src/wayland_objects/ext_transient_seat_v1.rs` (new),
`src/wayland_objects/mod.rs`, `src/globals.rs`, `src/security_context.rs`,
`src/state.rs`, `src/wayland_objects/wl_registry.rs`.

### Step 1: `src/wayland_objects/mod.rs`

- Add `pub mod ext_transient_seat_manager_v1;` and
  `pub mod ext_transient_seat_v1;` right after `pub mod ext_session_lock_v1;`
  (in that order).
- Delete the two stub lines `{ ext_transient_seat_manager_v1, ExtTransientSeatManagerV1 },`
  and `{ ext_transient_seat_v1, ExtTransientSeatV1 },` from `fake_obj! { … }`.
  Touch no other stub.

### Step 2: `src/state.rs`

Right after `pub fn client_allows_virtual_pointer(..) { true }` add:

```rust
    /// `ext_transient_seat_manager_v1` is advertised to every client that is
    /// not sandboxed. The check stays in one place so a later privilege model
    /// can answer `create` with `denied`.
    pub fn client_allows_transient_seat(&self, _client: &crate::clients::Client) -> bool {
        true
    }
```

### Step 3: new file `src/wayland_objects/ext_transient_seat_v1.rs`

```rust
//! `ext_transient_seat_v1`: the handle of one transient seat. `ready` names
//! the seat's `wl_seat` global; `denied` leaves the object inert. Destroying
//! it, or disconnecting, removes the seat (`seats::remove_transient_seat`).

use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest},
    object::{Object, Parser, RequestResult},
    protocol_generated::{ext_transient_seat_v1, ExtTransientSeatV1Id, WaylandId},
    runner::Dispatcher,
    seats::SeatId,
    state::{GrabbedObject, State},
    wayland_objects::wl_display::WlDisplay,
};

#[derive(Debug)]
pub struct ExtTransientSeatV1 {
    id: ExtTransientSeatV1Id,
    /// The seat announced by `ready`. `None` after `denied`, and after the
    /// seat was removed by this object.
    seat: Option<SeatId>,
}

impl ExtTransientSeatV1 {
    pub(crate) fn new(id: ExtTransientSeatV1Id, seat: Option<SeatId>) -> Self {
        Self { id, seat }
    }

    pub(crate) fn seat(&self) -> Option<SeatId> {
        self.seat
    }

    pub(crate) fn send_ready(&self, global_name: u32, dispatcher: &mut ClientDispatcher) {
        self.send_event(ext_transient_seat_v1::Event::Ready { global_name }, dispatcher);
    }

    pub(crate) fn send_denied(&self, dispatcher: &mut ClientDispatcher) {
        self.send_event(ext_transient_seat_v1::Event::Denied, dispatcher);
    }

    /// Remove the seat, once. A seat that is already gone leaves this object inert.
    fn release(&mut self, state: &mut State, dispatcher: &mut Dispatcher) {
        if let Some(seat) = self.seat.take() {
            crate::seats::remove_transient_seat(state, dispatcher, seat);
        }
    }
}

impl Object for ExtTransientSeatV1 {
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
            ext_transient_seat_v1::Request::Destroy => {
                self.release(state, dispatcher);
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
        self.release(state, dispatcher);
    }
}
```

### Step 4: new file `src/wayland_objects/ext_transient_seat_manager_v1.rs`

```rust
//! `ext_transient_seat_manager_v1`: remote-desktop servers (wayvnc) create a
//! seat per remote user and drive it with virtual pointers and keyboards bound
//! to its `wl_seat`. Hidden from sandboxed clients, like the seat's `wl_seat`.
//! [`State::client_allows_transient_seat`] is the gate. Limits and naming:
//! `seats::create_transient_seat`.

use crate::{
    clients::{Client, ClientDispatcher, RawRequest},
    globals::Global,
    object::{Object, Parser, RequestResult},
    protocol_generated::{
        ext_transient_seat_manager_v1, Constants, ExtTransientSeatManagerV1Id, NewId, WaylandId,
    },
    seats::TransientSeatDenied,
    state::{GrabbedObject, State},
    wayland_objects::{ext_transient_seat_v1::ExtTransientSeatV1, wl_display::WlDisplay},
};

#[derive(Debug)]
pub struct ExtTransientSeatManagerV1Global;

impl ExtTransientSeatManagerV1Global {
    pub fn new() -> Box<dyn Global> {
        Box::new(Self)
    }
}

impl Global for ExtTransientSeatManagerV1Global {
    fn interface(&self) -> (&'static str, u32) {
        (
            ExtTransientSeatManagerV1::INTERFACE_NAME,
            ExtTransientSeatManagerV1::INTERFACE_VERSION,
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
            ExtTransientSeatManagerV1::new(ExtTransientSeatManagerV1Id::from(id)),
        );
    }
}

#[derive(Debug)]
pub struct ExtTransientSeatManagerV1 {
    id: ExtTransientSeatManagerV1Id,
}

impl ExtTransientSeatManagerV1 {
    pub(crate) fn new(id: ExtTransientSeatManagerV1Id) -> Self {
        Self { id }
    }
}

impl Object for ExtTransientSeatManagerV1 {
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
        use ext_transient_seat_manager_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Create { seat: id } => {
                let result = if state.client_allows_transient_seat(client) {
                    crate::seats::create_transient_seat(state, dispatcher, client.client_id())
                } else {
                    Err(TransientSeatDenied::NotAllowed)
                };
                match result {
                    Ok(seat) => {
                        let global = state.seats[seat]
                            .global()
                            .expect("create_seat advertises a wl_seat global");
                        // The client's registries hear of the wl_seat before
                        // `ready`, so a roundtrip after `create` finds it.
                        client.announce_global_now(state, dispatcher, global);
                        let (_, object) =
                            client.insert_object(state, ExtTransientSeatV1::new(id, Some(seat)));
                        object.send_ready(global.as_u32(), dispatcher);
                    }
                    Err(reason) => {
                        log::info!("ext_transient_seat_manager_v1.create denied: {reason:?}");
                        let (_, object) =
                            client.insert_object(state, ExtTransientSeatV1::new(id, None));
                        object.send_denied(dispatcher);
                    }
                }
            }
            Destroy => {
                // Transient seats made by this manager stay (spec).
                client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
            }
        }
        Ok(())
    }
}
```

### Step 5: `src/globals.rs`

- In the `use crate::{ … wayland_objects::{ … } }` list add
  `ext_transient_seat_manager_v1::ExtTransientSeatManagerV1Global,` right
  after `ext_session_lock_manager_v1::ExtSessionLockManagerV1Global,`.
- In `Globals::initialize` add `ExtTransientSeatManagerV1Global::new,` as the
  **last** entry of the array, right after `ZwpInputTimestampsManagerV1Global::new,`
  (appending keeps every existing global's wire name unchanged).

### Step 6: `src/security_context.rs`

Do **not** touch `SANDBOX_ALLOWED_INTERFACES`. In the test
`hidden_globals_from_the_decision_table_are_hidden`, add
`"ext_transient_seat_manager_v1",` right after
`"zwlr_virtual_pointer_manager_v1",`.

### Tests

#### `src/wayland_objects/wl_registry.rs` `mod tests`

```rust
    #[test]
    fn a_sandboxed_client_never_sees_the_transient_seat_manager() {
        let mut state = state_for_tests();
        let name = state
            .globals
            .name_for_interface("ext_transient_seat_manager_v1")
            .unwrap();
        let mut sandboxed = sandboxed_client(1);
        let mut normal = Client::new_for_tests(ClientId::from_raw(2));
        let mut sandboxed_dispatcher = Dispatcher::default();
        let mut normal_dispatcher = Dispatcher::default();
        let registry_id = registry(&mut sandboxed, &mut state, &mut sandboxed_dispatcher);
        registry(&mut normal, &mut state, &mut normal_dispatcher);

        assert!(!sent(&sandboxed_dispatcher, "ext_transient_seat_manager_v1"));
        assert!(!offered(&sandboxed, &state, name));
        assert!(sent(&normal_dispatcher, "ext_transient_seat_manager_v1"));

        let mut bind = request(u32::from(registry_id), 0);
        bind.uint(name.as_u32());
        bind.string("ext_transient_seat_manager_v1");
        bind.uint(1);
        bind.id(9u32);
        dispatch_request(&mut sandboxed, &mut state, &mut sandboxed_dispatcher, registry_id, bind);
        assert!(sandboxed_dispatcher.test_has_queued_action(|action: &ClientManagerAction| {
            matches!(action, ClientManagerAction::Close { id } if *id == sandboxed.client_id())
        }));
    }
```

#### `src/wayland_objects/ext_transient_seat_manager_v1.rs` `mod tests`

Append to the new file:

```rust
#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use crate::{
        clients::{Arguments, Client, ClientAction, ClientId, ClientManagerAction, RawRequest},
        globals::{Global, Globals},
        io_uring::model::IoUringAction,
        object::{Object, RequestResult},
        protocol_generated::{
            ExtTransientSeatManagerV1Id, ExtTransientSeatV1Id, WlRegistryId, WlSeatId,
            ZwlrVirtualPointerManagerV1Id,
        },
        runner::{Dispatcher, Model},
        seats::{SeatId, SeatOrigin, MAX_TRANSIENT_SEATS_PER_CLIENT},
        state::State,
        test_support::{state_for_tests, test_output_drm1_crtc},
        wayland_objects::{
            wl_registry::WlRegistry, wl_seat::WlSeat,
            zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
        },
    };

    use super::{ExtTransientSeatManagerV1, ExtTransientSeatManagerV1Global};

    struct Fixture {
        state: State,
        dispatcher: Dispatcher,
        client: Client,
    }

    /// One 1000x500 output at the origin. Client 1 has `wl_registry` 2 and
    /// the manager 6.
    fn new_fixture() -> Fixture {
        let mut state = state_for_tests();
        let _ = state.insert_output(test_output_drm1_crtc(1, 0, 0, 1000, 500));
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let _ = client.insert_object(&mut state, WlRegistry::new(WlRegistryId::from(2)));
        let _ = client.insert_object(
            &mut state,
            ExtTransientSeatManagerV1::new(ExtTransientSeatManagerV1Id::from(6)),
        );
        Fixture { state, dispatcher: Dispatcher::default(), client }
    }

    fn send(f: &mut Fixture, wire_id: u32, request_id: u16, words: &[u32]) -> RequestResult {
        let object = f
            .client
            .object_id_for_wayland(wire_id)
            .unwrap_or_else(|| panic!("missing object {wire_id}"));
        let request = RawRequest {
            object_id: wire_id,
            request_id,
            arguments: Arguments::from_words(VecDeque::from(words.to_vec())),
            fds: None,
        };
        let mut client_dispatcher = f.client.test_dispatcher(&mut f.dispatcher);
        client_dispatcher.set_requester_object_id_for_tests(wire_id.into());
        f.state
            .objects
            .grab(object)
            .on(&mut f.client, &mut f.state, request, &mut client_dispatcher)
    }

    fn fixed(value: f64) -> u32 {
        (value * 256.0).round() as i32 as u32
    }

    /// Every message written to the client, in order: (object, opcode, argument words).
    fn messages(dispatcher: &Dispatcher) -> Vec<(u32, u16, Vec<u32>)> {
        let mut out = Vec::new();
        dispatcher.test_for_each_queued_action::<IoUringAction>(|action| {
            if let IoUringAction::Sendmsg { buffer, .. } = action {
                let word = |at: usize| u32::from_ne_bytes(buffer[at..at + 4].try_into().unwrap());
                let mut offset = 0;
                while offset + 8 <= buffer.len() {
                    let object = word(offset);
                    let header = word(offset + 4);
                    let size = (header >> 16) as usize;
                    let opcode = (header & 0xffff) as u16;
                    if size < 8 || offset + size > buffer.len() {
                        break;
                    }
                    let args = (offset + 8..offset + size).step_by(4).map(|at| word(at)).collect();
                    out.push((object, opcode, args));
                    offset += size;
                }
            }
        });
        out
    }

    fn ready_name(dispatcher: &Dispatcher, object: u32) -> Option<u32> {
        messages(dispatcher)
            .into_iter()
            .find(|(target, opcode, _)| *target == object && *opcode == 0)
            .map(|(_, _, args)| args[0])
    }

    fn denied(dispatcher: &Dispatcher, object: u32) -> bool {
        messages(dispatcher)
            .iter()
            .any(|(target, opcode, args)| *target == object && *opcode == 1 && args.is_empty())
    }

    /// `create` with new id `id`; the seat whose `wl_seat` global `ready` named.
    fn create(f: &mut Fixture, id: u32) -> SeatId {
        send(f, 6, 0, &[id]).unwrap();
        let global = ready_name(&f.dispatcher, id).expect("ready");
        f.state
            .seats
            .ids()
            .into_iter()
            .find(|seat| f.state.seats[*seat].global().map(|name| name.as_u32()) == Some(global))
            .expect("a seat with that wl_seat global")
    }

    /// `wl_seat` 20 on `seat`, virtual pointer manager 21, virtual pointer 22.
    fn add_virtual_pointer(f: &mut Fixture, seat: SeatId) {
        let _ = f
            .client
            .insert_object(&mut f.state, WlSeat::new_on(WlSeatId::from(20), seat));
        let _ = f.client.insert_object(
            &mut f.state,
            ZwlrVirtualPointerManagerV1::new(ZwlrVirtualPointerManagerV1Id::from(21), 2, true),
        );
        // create_virtual_pointer(seat 20, id 22)
        send(f, 21, 0, &[20, 22]).unwrap();
    }

    #[test]
    fn the_manager_global_is_advertised_at_version_one() {
        let mut globals = Globals::new();
        globals.initialize();
        assert!(globals.contains_interface("ext_transient_seat_manager_v1"));
        assert_eq!(
            ExtTransientSeatManagerV1Global.interface(),
            ("ext_transient_seat_manager_v1", 1)
        );
    }

    #[test]
    fn create_sends_ready_with_a_live_wl_seat_global_name() {
        let mut f = new_fixture();
        let seat = create(&mut f, 7);
        let global = ready_name(&f.dispatcher, 7).unwrap();
        assert!(f.state.seats.contains(seat));
        assert_eq!(f.state.seats[seat].name(), "transient-1");
        assert_eq!(f.state.seats[seat].origin(), SeatOrigin::Transient);
        assert!(f
            .state
            .globals
            .iter()
            .any(|(name, g)| name.as_u32() == global && g.interface().0 == "wl_seat"));
        // No device, no focus, no cursor yet; the pointer waits at the
        // center of seat0's output.
        assert!(f.state.seats[seat].keyboard_focus().is_none());
        assert!(!f.state.seats[seat].has_pointer());
        assert_eq!(f.state.seats[seat].pointer_position(), (500.0, 250.0));
        // The client's registry hears of the wl_seat before `ready`.
        let messages = messages(&f.dispatcher);
        let announced = messages
            .iter()
            .position(|(object, opcode, args)| {
                *object == 2 && *opcode == 0 && args.first() == Some(&global)
            })
            .expect("wl_registry.global for the new wl_seat");
        let ready = messages
            .iter()
            .position(|(object, opcode, _)| *object == 7 && *opcode == 0)
            .unwrap();
        assert!(announced < ready);
        assert!(!denied(&f.dispatcher, 7));
        // Every other client hears of it through the broadcast.
        assert!(f.dispatcher.test_has_queued_action(|action: &ClientManagerAction| {
            matches!(action, ClientManagerAction::RegistryGlobalAdded { name, .. } if *name == global)
        }));
    }

    #[test]
    fn destroy_withdraws_the_global_and_retires_the_seat() {
        let mut f = new_fixture();
        let seat = create(&mut f, 7);
        let global = ready_name(&f.dispatcher, 7).unwrap();
        send(&mut f, 7, 0, &[]).unwrap();
        assert!(!f.state.seats.contains(seat));
        assert!(f.state.seats.get(seat).is_some(), "retired until queued events are written");
        assert!(!f.state.globals.iter().any(|(name, _)| name.as_u32() == global));
        assert!(f.dispatcher.test_has_queued_action(|action: &ClientManagerAction| {
            matches!(action, ClientManagerAction::RegistryGlobalRemoved { name } if *name == global)
        }));
        assert!(f.dispatcher.test_has_queued_action(|action: &ClientManagerAction| {
            matches!(action, ClientManagerAction::PurgeRetiredSeats)
        }));
        assert!(!f
            .client
            .contains_object(ExtTransientSeatV1Id::from(7), &f.state));
        assert_eq!(f.state.seats.transient_count(), 0);
        assert!(f.state.seats.tombstone_is_pristine());
    }

    #[test]
    fn a_virtual_pointer_on_a_removed_transient_seat_is_inert() {
        let mut f = new_fixture();
        let seat = create(&mut f, 7);
        add_virtual_pointer(&mut f, seat);
        send(&mut f, 7, 0, &[]).unwrap();
        f.state.seats.purge_retired();
        let seat0_before = f.state.seats.seat0.pointer_position();
        // motion(time 5, dx 30, dy 20) and button(time 6, BTN_LEFT, pressed)
        send(&mut f, 22, 0, &[5, fixed(30.0), fixed(20.0)]).unwrap();
        send(&mut f, 22, 2, &[6, 0x110, 1]).unwrap();
        assert_eq!(f.state.seats.seat0.pointer_position(), seat0_before);
        assert!(!f.state.seats.seat0.pointer_button_pressed(0x110));
        // Destroying it afterwards is fine too.
        send(&mut f, 22, 8, &[]).unwrap();
        assert!(f.state.seats.tombstone_is_pristine());
    }

    #[test]
    fn client_disconnect_removes_the_seat() {
        let mut f = new_fixture();
        let seat = create(&mut f, 7);
        // The client also holds the seat's wl_seat and a virtual pointer on it;
        // their disconnect handlers run in any order around the removal.
        add_virtual_pointer(&mut f, seat);
        assert_eq!(f.state.seats[seat].virtual_pointers, 1);
        f.client
            .process(&mut f.state, ClientAction::Close, &mut f.dispatcher)
            .unwrap();
        assert!(!f.state.seats.contains(seat));
        assert_eq!(f.state.seats.transient_count(), 0);
        assert_eq!(f.state.seats.seat0.virtual_pointers, 0);
        assert!(f.state.seats.tombstone_is_pristine());
    }

    #[test]
    fn create_past_the_per_client_limit_is_denied() {
        let mut f = new_fixture();
        for id in 7..7 + MAX_TRANSIENT_SEATS_PER_CLIENT as u32 {
            create(&mut f, id);
        }
        send(&mut f, 6, 0, &[30]).unwrap();
        assert!(denied(&f.dispatcher, 30));
        assert!(ready_name(&f.dispatcher, 30).is_none());
        assert_eq!(f.state.seats.transient_count(), MAX_TRANSIENT_SEATS_PER_CLIENT);
        assert!(f
            .client
            .contains_object(ExtTransientSeatV1Id::from(30), &f.state));
        // Destroying the denied object removes nothing.
        send(&mut f, 30, 0, &[]).unwrap();
        assert!(!f
            .client
            .contains_object(ExtTransientSeatV1Id::from(30), &f.state));
        assert_eq!(f.state.seats.transient_count(), MAX_TRANSIENT_SEATS_PER_CLIENT);
    }

    #[test]
    fn destroying_the_manager_keeps_transient_seats() {
        let mut f = new_fixture();
        let seat = create(&mut f, 7);
        send(&mut f, 6, 1, &[]).unwrap();
        assert!(!f
            .client
            .contains_object(ExtTransientSeatManagerV1Id::from(6), &f.state));
        assert!(f.state.seats.contains(seat));
        assert!(f
            .client
            .contains_object(ExtTransientSeatV1Id::from(7), &f.state));
    }

    #[test]
    fn a_virtual_pointer_on_a_transient_seat_moves_that_seat_only() {
        let mut f = new_fixture();
        let seat = create(&mut f, 7);
        let seat0_before = f.state.seats.seat0.pointer_position();
        add_virtual_pointer(&mut f, seat);
        assert!(f.state.seats[seat].has_pointer(), "its cursor is drawn");
        // motion(time 5, dx 30, dy 20): accepts_input passes, the seat is live.
        send(&mut f, 22, 0, &[5, fixed(30.0), fixed(20.0)]).unwrap();
        assert_eq!(f.state.seats[seat].pointer_position(), (530.0, 270.0));
        assert_eq!(f.state.seats.seat0.pointer_position(), seat0_before);
        // Pointer motion on the transient seat is activity on seat0 too (D6).
        assert!(f.state.seats.seat0.last_real_input().is_some());
    }
}
```

`ZwlrVirtualPointerManagerV1::new(id, version, allowed)`
(`src/wayland_objects/zwlr_virtual_pointer_manager_v1.rs:71`),
`create_virtual_pointer` = opcode 0 `(seat, id)` and `motion` = opcode 0
`(time, dx, dy)` are the forms the existing `zwlr_virtual_pointer_v1.rs`
fixture uses. Remove any import the compiler reports as unused in this test
module (the "no new warnings" rule applies to `cargo test` builds too).

**Done when:** build and tests pass; `rg -n 'ext_transient_seat' src/wayland_objects/mod.rs`
prints exactly the two `pub mod` lines and no `{ ext_transient_seat…` stub
line remains; `rg -n 'ext_transient_seat' src/security_context.rs` prints
only the test-list line.

**Commit:** run the staging block, with
`git add src/wayland_objects/ext_transient_seat_manager_v1.rs src/wayland_objects/ext_transient_seat_v1.rs`
for the two new files. `git status --short | grep -v '^??'` must list
exactly: the two new files, `src/wayland_objects/mod.rs`, `src/globals.rs`,
`src/security_context.rs`, `src/state.rs`,
`src/wayland_objects/wl_registry.rs`. Message:
```
Implement ext-transient-seat

ext_transient_seat_manager_v1.create makes a transient seat, announces
its wl_seat to the client's registries and then sends ready with that
global name, or sends denied past 8 seats per client or 32 in total.
Destroying the transient seat object or disconnecting removes the
seat; destroying the manager does not. The manager is hidden from
sandboxed clients, and State::client_allows_transient_seat gates it.
```

---

## Phase 4: seat origin over IPC and temactl

**Goal:** `{"request":"seats"}` reports each seat's origin;
`temactl seats` prints it.

Files: `src/ipc/proto.rs`, `src/ipc/snapshot.rs`, `src/ipc/connection.rs`,
`src/bin/temactl.rs`.

### Step 1: `src/ipc/proto.rs`

Add right before the `#[derive(...)]` line of `pub struct Seat`:

```rust
/// Who made a seat.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeatOrigin {
    /// seat0.
    #[default]
    Default,
    /// A `[[seat]]` config table.
    Config,
    /// IPC `move_device` named an unknown seat.
    Ipc,
    /// ext-transient-seat (remote desktop).
    Transient,
}

impl SeatOrigin {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Config => "config",
            Self::Ipc => "ipc",
            Self::Transient => "transient",
        }
    }
}
```

In `pub struct Seat`, add right after `pub name: String,`:

```rust
    /// Absent in replies of compositors older than this field: `default`.
    #[serde(default)]
    pub origin: SeatOrigin,
```

Then find every `Seat` struct literal that now lacks the field:

```sh
rg -n '\bSeat \{' src/ipc src/bin | rg -v 'pub struct Seat \{'
```

Expected sites before this phase's new tests (from multi-seat Phase 13):
- `src/ipc/snapshot.rs`, in `pub(crate) fn seats`: `.map(|seat| proto::Seat {` (Step 2).
- `src/bin/temactl.rs`, in the test module: the two `proto::Seat {` literals
  of `format_seats_lists_each_seat_and_its_devices` (Step 3 rewrites that
  test).

`cargo build --tests` reports any other literal with `E0063`; give it
`origin: proto::SeatOrigin::Default` (or `SeatOrigin::Default` inside
`proto.rs`). If such a literal is outside `src/ipc/` and `src/bin/temactl.rs`,
stop and report.

### Step 2: `src/ipc/snapshot.rs`

In `pub(crate) fn seats`, in the `proto::Seat { … }` literal, add after the
`name:` line:

```rust
              origin: match state.seats[seat].origin() {
                  crate::seats::SeatOrigin::Default => proto::SeatOrigin::Default,
                  crate::seats::SeatOrigin::Config => proto::SeatOrigin::Config,
                  crate::seats::SeatOrigin::Ipc => proto::SeatOrigin::Ipc,
                  crate::seats::SeatOrigin::Transient => proto::SeatOrigin::Transient,
              },
```

### Step 3: `src/bin/temactl.rs`

In `format_seats`, replace the following. In the file, rustfmt splits `seat.focused_window` and `.map_or(...)` across two lines, and the indentation differs. Match it by content, not character for character.

```rust
          let mut block = format!(
              "Seat {}\n  Focused window: {}\n",
              seat.name,
              seat.focused_window.map_or("none".to_string(), |id| id.to_string())
          );
```
with
```rust
          let mut block = format!(
              "Seat {}\n  Origin: {}\n  Focused window: {}\n",
              seat.name,
              seat.origin.as_str(),
              seat.focused_window.map_or("none".to_string(), |id| id.to_string())
          );
```

Replace the whole body of the multi-seat test
`format_seats_lists_each_seat_and_its_devices` (temactl test module; its
`#[test]` line and name stay) with the body below. It gives the two existing
seats an origin (`default` for seat0, `config` for seat1), adds a third,
device-less transient seat, and expects an `Origin:` line in every block:

```rust
        let seats = vec![
            proto::Seat {
                name: "seat0".into(),
                origin: proto::SeatOrigin::Default,
                focused_window: Some(42),
                devices: vec![proto::InputDevice {
                    name: "Mouse".into(),
                    sysname: "event3".into(),
                    id_path: Some("pci-0000:00:14.0-usb-0:3:1.0".into()),
                    pointer: true,
                    keyboard: false,
                }],
            },
            proto::Seat {
                name: "seat1".into(),
                origin: proto::SeatOrigin::Config,
                focused_window: None,
                devices: vec![proto::InputDevice {
                    name: "Kbd".into(),
                    sysname: "event7".into(),
                    id_path: None,
                    pointer: false,
                    keyboard: true,
                }],
            },
            proto::Seat {
                name: "transient-1".into(),
                origin: proto::SeatOrigin::Transient,
                focused_window: None,
                devices: Vec::new(),
            },
        ];
        let expected = "\
Seat seat0
  Origin: default
  Focused window: 42
  Device event3 (Mouse) [pointer] id_path=pci-0000:00:14.0-usb-0:3:1.0

Seat seat1
  Origin: config
  Focused window: none
  Device event7 (Kbd) [keyboard]

Seat transient-1
  Origin: transient
  Focused window: none
";
        assert_eq!(format_seats(&seats), expected);
```

If the test's current input or expected text differs from the multi-seat
Phase 13 text (seat0 Mouse/event3 with that `id_path`, seat1 Kbd/event7),
stop and report.

### Tests

`src/ipc/proto.rs` tests (next to the `assert_json` cases):

```rust
    #[test]
    fn seat_origin_is_reported_and_defaults_to_default() {
        let seat = Seat {
            name: "transient-1".into(),
            origin: SeatOrigin::Transient,
            focused_window: None,
            devices: Vec::new(),
        };
        let json = serde_json::to_value(&seat).unwrap();
        assert_eq!(json["origin"], "transient");
        assert_eq!(serde_json::from_value::<Seat>(json).unwrap(), seat);
        let old: Seat =
            serde_json::from_str(r#"{"name":"seat0","focused_window":null,"devices":[]}"#).unwrap();
        assert_eq!(old.origin, SeatOrigin::Default);
    }
```
(If `Seat` has fields other than `name`, `origin`, `focused_window`,
`devices`, stop and report.)

`src/ipc/connection.rs` tests:

```rust
    #[test]
    fn seats_report_a_transient_seat_and_its_origin() {
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        crate::seats::create_transient_seat(
            &mut state,
            &mut dispatcher,
            crate::clients::ClientId::from_raw(1),
        )
        .unwrap();
        let reply = handle_line(&state, r#"{"request":"seats"}"#);
        let reply = text(&reply);
        assert!(reply.contains(r#""name":"seat0","origin":"default""#), "{reply}");
        assert!(reply.contains(r#""name":"transient-1","origin":"transient""#), "{reply}");
    }
```

`src/bin/temactl.rs`: no new test; Step 3 rewrites
`format_seats_lists_each_seat_and_its_devices`.

**Done when:** build and tests pass.

**Commit:** run the staging block. `git status --short | grep -v '^??'` must
list exactly: `src/ipc/proto.rs`, `src/ipc/snapshot.rs`,
`src/ipc/connection.rs`, `src/bin/temactl.rs`. Message:
```
Report each seat's origin over IPC

The seats reply carries origin (default, config, ipc or transient), and
temactl seats prints it. Replies without the field read as default.
```

---

## Phase 5: documentation

**Goal:** `ARCHITECTURE.md` describes transient seats.

Files: `ARCHITECTURE.md`.

Add this section right before the line that starts `## 6.` (that is, after
the multi-seat section `## 5.9 Seats` and anything that follows it inside
section 5). If `## 5.10` already exists, stop and report.

```markdown
## 5.10 Transient seats

`ext_transient_seat_manager_v1` lets a remote-desktop server such as wayvnc
give each remote user a seat of their own. The manager and the `wl_seat` of
every transient seat are hidden from sandboxed clients (`Global::sandbox_hidden`);
Xwayland and other clients see them. `create` calls
`seats::create_transient_seat`, which makes a seat named `transient-<n>` (`n`
is never reused) with origin `Transient`. The `transient-` prefix is reserved:
`[[seat]]` tables and IPC `move_device` reject it. A client may hold 8 live
transient seats, and all clients together 32. Past either limit, when
`State::client_allows_transient_seat` refuses, or when `create_seat` fails,
the object gets `denied` and stays inert.

The client's own registries receive the new `wl_seat` global
(`Client::announce_global_now`) before `ready(global_name)`, so a roundtrip
after `create` finds it. Every other client gets the global from the normal
broadcast. A registry never hears of the same global twice.

A transient seat starts with no device and no focus. Its pointer starts at the
center of seat0's output. tema advertises pointer and keyboard capabilities
from the start, although the spec says only virtual devices add them. The
client binds the new `wl_seat` and creates `zwp_virtual_keyboard_v1` and
`zwlr_virtual_pointer_v1` on it. Their input then reaches that seat only. The
seat's cursor is drawn while it has a virtual pointer, and its keyboard focus
follows its own clicks. Input on it also counts as activity on seat0, so
idle clients bound to seat0 (swayidle) do not lock or blank under a remote
user. Focus, the lock gate, clipboard and bindings follow the rules of 5.9;
X focus stays seat0's. libinput devices never join a transient seat:
`seat_for_device`, `apply_seat_config` and `move_input_to_seat` skip it, and
a config reload leaves it alone.

Destroying the `ext_transient_seat_v1`, or the client disconnecting, calls
`remove_seat`. Destroying the manager keeps its seats. A virtual device left
on a removed seat goes inert. IPC `seats` shows `"origin":"transient"`.
```

**Done when:** `cargo build` and `cargo test` still pass (no code changed).

**Commit:** run the staging block. `git status --short | grep -v '^??'` must
list exactly `ARCHITECTURE.md`. Message:
```
Document transient seats

Add section 5.10 to ARCHITECTURE.md: visibility, naming and limits, the
ready ordering, how virtual devices drive a transient seat, idle, and
its removal.
```

---

## Manual check (optional, after Phase 5)

1. `wayvnc` (built with transient-seat support), connect two viewers: two
   cursors move independently; `temactl seats` lists `transient-1` and
   `transient-2` with origin `transient`.
2. Click a window from one viewer and type: only that window gets the keys;
   seat0's focus does not change.
3. Leave the local keyboard alone and keep typing over VNC past swayidle's
   timeout: the session does not lock.
4. Disconnect a viewer: its seat disappears from `temactl seats`, and its
   cursor is gone.
5. `temactl move-device event3 transient-1` fails with the reserved-name
   error.

---

## Open questions (defaults chosen; change them only with the user)

1. **Limits: 8 per client, 32 in total.** Default as written. Alternative:
   no per-client limit (only a total), which lets one client starve others.
2. **`wl_seat` capabilities of a transient seat: a conscious deviation from
   the spec.** The spec's interface description says the transient
   `wl_seat` has no capabilities "except those assigned to it by other
   protocol extensions". tema advertises pointer + keyboard from the start
   (multi-seat D6). Default: keep (no event is generated without a virtual
   device; fixed capabilities avoid capability-change churn). Alternative:
   capabilities follow the attached virtual pointers and keyboards, with
   `capabilities` events on change.
3. **Focus at creation is empty.** Default as written: the remote user clicks
   to focus. Alternative: start with seat0's keyboard focus.
4. **Xwayland and transient seats.** Xwayland may bind a transient `wl_seat`
   (it is not sandboxed), but X keyboard focus, X selections and the X cursor
   follow seat0 only (multi-seat D10). A remote user typing into an X11 window
   through a transient seat gets no X keyboard focus. Default: accept for now.
5. **Virtual keyboard presses now reset idle on every seat** (needed for
   U1; matches sway). `wtype` and on-screen keyboards therefore also count as
   activity. Default: keep.
