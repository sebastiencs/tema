# Multi-seat (jay model): implementation plan

## Goal

Turn the single `SeatState` (`state.seat`) into a set of seats, like jay:

- Each seat has its own `wl_seat` global, pointer position, cursor, keyboard
  (xkb state, pressed keys, modifiers), keyboard focus, pointer focus, focus
  history, grabs (popup, interactive move/resize, drag-and-drop, toplevel
  drag), pointer lock/confine, gestures, input method, text inputs, clipboard,
  primary selection and data-control devices.
- Devices are assigned to seats by `[[seat]]` tables in `config.toml` and by an
  IPC command. Unmatched devices go to `seat0`. A config reload re-applies the
  rules.
- One shared tiling tree. Focus and workspace bindings act on the seat whose
  device triggered them. A window is xdg-"activated" while any seat focuses
  it. Focus borders and opacity follow `seat0`.
- Every seat with a pointer shows a cursor. `seat0` keeps the hardware cursor
  plane. Other seats' cursors are composited into the frame (GLES and Vulkan,
  through the shared scene items).
- tema's X window manager follows seat0; Xwayland itself may bind every
  seat (D10).
- A public seat API (`create_seat`, `remove_seat`, lookups) that
  `TRANSIENT_SEAT_PLAN.md` builds on.

This plan is part of round 3. Read `PROTOCOLS_ROUND3_PLAN.md` first: its
"Rules for the implementer" apply to every phase here (stop and report on a
mismatch, `cargo build` with no new warnings, `cargo test`, `cargo fmt`,
commit with the exact message, stage files by name, never `--no-verify`).

Reference behavior (not code):
- jay `~/github/jay/src/ifs/wl_seat.rs` (`WlSeatGlobal`: one per seat, own
  keyboard state, own cursor, own selection and primary selection,
  `kb_owner.rs`, `pointer_owner.rs`), `src/state.rs` `create_seat`,
  `src/config/handler.rs` (`handle_set_seat`: a device moves between seats;
  seats are created by name and never destroyed), `src/tree/` (focus is per
  seat, a node is "activated" while any seat focuses it).
- Hyprland is single-seat. It is only a reference for per-protocol details.

---

## Dependencies (facts from the two earlier plans)

This plan runs third in track A, after `INPUT_TIMESTAMPS_PLAN.md` and
`TEXT_INPUT_V3_PLAN.md` (both read in full when this plan was reconciled).
What they leave in the tree, and how this plan handles it:

**From `INPUT_TIMESTAMPS_PLAN.md`:**
- `seat::InputTime` (`src/seat.rs`, microseconds on CLOCK_MONOTONIC,
  `from_usec`, `from_msec`, `from_msec_and_usec`, `now()`, `msec()`).
  `SeatClientEvent::{PointerMotion, PointerWarp, PointerButton, KeyboardKey}`
  and `PointerScrollFrame::time` carry an `InputTime`. Nothing here changes
  times; the seat is added next to them.
- New entry points with full time, next to the old `u32` ones (which became
  one-line wrappers): `seat::handle_pointer_button_at`,
  `seat::handle_pointer_motion_absolute_at`, `seat::handle_keyboard_key_at`,
  `seat::refresh_pointer_focus_at`, and `crate::input::focus::refresh_pointer_focus_at`
  (re-exported from `crate::input`). **Both the `_at` function and its `u32`
  wrapper take the seat** (Phase 4 converts both; libinput calls the `_at`
  ones, Phase 11 gives them the device's seat).
- `seat::monotonic_time_msec()` now returns `InputTime::now().msec()`. The
  private `monotonic_time_msec` copies in `src/input/focus.rs`,
  `src/input/pointer_lock.rs` and `src/input/pointer_confine.rs` are gone;
  compositor-made input events use `InputTime::now()` (this plan's snippets
  do the same).
- `InputTimestampsRegistry` (`src/input/timestamps.rs`) is the field
  `SeatState::input_timestamps`, keyed by `Resolved<WlKeyboardId>` /
  `Resolved<WlPointerId>`. Phase 1's rename moves it to seat0; Phase 3 makes
  it per seat: the senders `send_keyboard_timestamps` /
  `send_pointer_timestamps` get the seat, the manager registers on the seat
  of the `wl_keyboard` / `wl_pointer`, and `ZwpInputTimestampsV1::unregister`
  removes from every seat. Timestamps are written in
  `Client::handle_seat_event`, which Phase 3 makes per seat.
- `ARCHITECTURE.md` gains `## 5.7` (timestamps); the capture track adds
  `## 5.8`. This plan's section is `## 5.9` (Phase 14).

**From `TEXT_INPUT_V3_PLAN.md`:**
- `ime::commit_kind(was_enabled, enabled, enable_requested)` (3 arguments;
  `ZwpTextInputV3::disable_requested` is gone), `TextInputCommitKind::Reset`
  handling, `ImeState::note_commit` keeps one enabled text input per seat
  (per `ImeState`, so per seat after Phase 7 with no extra step),
  `ZwpTextInputV3::reset_for_leave` / `discard_pending`,
  `ZwpInputMethodV2::{activation_serial, activation_pending}` and
  `note_activation_change` / `reset_pending_text`. None of these read the
  seat directly; they move with their objects.
- `zwp_text_input_v3.rs` `unregister` now also calls
  `ime::reposition_popups(state, dispatcher)`. Phase 7 keeps
  `reposition_popups(state, dispatcher)` as an "every seat" wrapper, so that
  call needs no change.
- `wl_surface.rs` `apply_update` gained a popup-reposition trigger that reads
  `state.seat.ime` and `state.seat.keyboard_focus()`. Phase 7 Step 3b makes it
  check every seat.
- `ImeState` stays a field of `SeatState` (`seat.ime`).

Both plans keep `crate::seat::dispatch_client_event(dispatcher, client_id, event)`
and `ClientAction::SeatEvent { event }`; their new tests construct
`ClientAction::SeatEvent { event }` values, which Phase 3 fixes like the
others.

Line numbers below were taken at commit `0e9c9eb`, before both plans. Search
for the named symbol; never trust a line number alone. Every dry run quoted
in this plan was done at `0e9c9eb`; the two earlier plans add a few more
call sites of the same shapes, which the recipes handle the same way.

---

## Design (binding; every choice is made here)

### D1. Ids and containers (`src/seats.rs`, new module)

```rust
/// Stable seat id. Never reused while the compositor runs. `SEAT0` always exists.
pub struct SeatId(u32);           // Copy, Eq, Ord, Hash, Debug
SeatId::SEAT0                      // id 0, name "seat0"

pub struct Seats {
    pub seat0: SeatState,          // always present, never removed
    others: BTreeMap<SeatId, SeatState>,
    retired: BTreeMap<SeatId, SeatState>,
    next_id: u32,                  // starts at 1
    serial: Rc<Cell<u32>>,         // one serial counter shared by every seat
}
```

- `state.seat: SeatState` becomes `state.seats: Seats`.
- `seat0` is a plain field so that the first mechanical rename
  (`state.seat` -> `state.seats.seat0`) keeps every disjoint field borrow
  that compiles today.
- Per-seat code uses `state.seats[seat]` (`Index`/`IndexMut`). Indexing an
  id that is neither live nor retired returns an inert tombstone seat
  (`SeatId::TOMBSTONE`) instead of panicking. Code that receives a `SeatId`
  from a client object still checks `state.seats.contains(seat)` and returns
  before writing anything, so the tombstone is never modified.
- `retired` keeps a removed seat's state until the client events queued
  before its removal are written (see D11).
- Serials stay display-global: all seats draw from one counter, so a serial
  never means two things. Validation (`client_serials`, implicit grab serial,
  last keyboard trigger, last pointer enter) stays per seat.

### D2. Public seat API (TRANSIENT_SEAT_PLAN builds on this)

All in `src/seats.rs`:

```rust
pub enum SeatOrigin { Default, Config, Ipc, Transient }
pub enum CreateSeatError { InvalidName, NameTaken }

// Lifecycle
pub(crate) fn create_seat(state: &mut State, dispatcher: &mut Dispatcher,
                          name: &str, origin: SeatOrigin) -> Result<SeatId, CreateSeatError>;
pub(crate) fn remove_seat(state: &mut State, dispatcher: &mut Dispatcher, seat: SeatId) -> bool;
pub(crate) fn validate_seat_name(name: &str) -> bool;

// Lookups
impl Seats {
    pub fn contains(&self, id: SeatId) -> bool;              // live seats only
    pub fn get(&self, id: SeatId) -> Option<&SeatState>;      // live or retired
    pub fn get_mut(&mut self, id: SeatId) -> Option<&mut SeatState>;
    pub fn ids(&self) -> Vec<SeatId>;                         // live, seat0 first, then by id
    pub fn by_name(&self, name: &str) -> Option<SeatId>;      // live only
    pub fn len(&self) -> usize;                               // live count
}
impl Index<SeatId> for Seats / IndexMut<SeatId>               // live or retired, else the inert tombstone

pub(crate) fn seat_of_wl_seat(state: &State, seat: Resolved<WlSeatId>) -> Option<SeatId>;
pub(crate) fn seat_of_wl_pointer(state: &State, pointer: Resolved<WlPointerId>) -> Option<SeatId>;
pub(crate) fn seat_of_wl_keyboard(state: &State, keyboard: Resolved<WlKeyboardId>) -> Option<SeatId>;

// Accessors on SeatState
impl SeatState {
    pub fn id(&self) -> SeatId;
    pub fn name(&self) -> &str;
    pub fn origin(&self) -> SeatOrigin;
    pub(crate) fn global(&self) -> Option<GlobalName>;
    pub(crate) fn has_pointer(&self) -> bool;   // a pointer device or a virtual pointer is attached
}

// Devices (Phase 11)
pub(crate) fn move_input_to_seat(state: &mut State, dispatcher: &mut Dispatcher,
                                 input: InputId, seat: SeatId);
// Virtual pointers and activity (Phase 9a/9b)
pub(crate) fn note_virtual_pointer(state: &mut State, dispatcher: &mut Dispatcher,
                                   seat: SeatId, added: bool);
pub(crate) fn note_seat_activity(state: &mut State, dispatcher: &mut Dispatcher,
                                 seat: SeatId, now: Instant);   // TRANSIENT_SEAT_PLAN extends it
```

`create_seat` advertises a new `wl_seat` global and returns its id.
`remove_seat` (never on `seat0`): moves its libinput devices to `seat0`,
releases held keys and buttons, ends focus, popup grab, interactive grab,
drag-and-drop, toplevel drag, pointer lock/confine and gestures, cancels its
clipboard and primary selection, finishes its data-control devices, makes
every per-seat protocol object inert, damages its cursor, withdraws its
`wl_seat` global and frees its cursor and state (after queued events).

### D3. Keyboard, keymap, repeat

- `KeyboardState` (xkb state, pressed keys, modifiers) moves into
  `SeatState` (`seat.keyboard`). Each seat has its own modifiers and pressed
  keys.
- Every seat uses the global keymap (`state.xkb`). There is no per-seat
  keymap; a client keymap from a virtual keyboard stays per client as today
  (`client_keymaps` is per seat already because it is a `SeatState` field).
- Key repeat stays client-side (`wl_keyboard.repeat_info` with today's
  constant). Nothing is repeated by the compositor, per seat or otherwise.

### D4. Bindings

- Key, mouse and gesture bindings are looked up with the triggering seat's
  modifiers (`state.config.binding_for_key(&state.seats[seat].keyboard, key)`).
- `config::execute_action(state, dispatcher, seat, action)` acts on that
  seat: `close`, `toggle-floating`, `toggle-fullscreen`, `move-to-workspace`
  use that seat's focused window; `focus-next`/`focus-previous` change that
  seat's focus; `workspace-next`/`workspace-previous`/`workspace N` switch
  the workspace on that seat's current output and then refocus that seat;
  `toggle-shortcuts-inhibit` uses that seat's focus. `spawn`, `quit`,
  `reload-config`, `power-off-outputs`, `power-on-outputs` are global.
- The VT-switch keys work from any seat.

### D5. Focus model

- Per seat: `keyboard_focus`, `pointer_focus`, focus history (MRU), popup
  grab, interactive grab.
- "Current output" of a seat: `State::active_output_id_for_seat(seat)` (the
  output under that seat's pointer, else under its keyboard focus, else the
  stored fallback). `State::active_output_id()` stays and means seat0.
- `State::focused_root_surface()` and `State::focused_window()` keep meaning
  seat0 (borders, opacity, IPC default). New:
  `focused_root_surface_for_seat(seat)`, `focused_window_for_seat(seat)`,
  `window_focused_by_any_seat(window)`.
- xdg `activated` (configure) and the foreign-toplevel / capture "activated"
  flag: true while any live seat's keyboard focus root is that window.
- Global events (surface destroyed, window unmapped, client disconnect,
  workspace switch published, layer-surface commit/destroy, session
  lock/unlock, session pause) refresh every seat, in `ids()` order.
- A newly mapped toplevel takes the focus of every seat that
  `should_focus_new_toplevel_on_map(state, seat, root)` accepts: no popup
  grab on that seat, and that seat's focused window is on the new window's
  workspace or the seat has no focused window. A window that becomes
  fullscreen takes seat0's focus exactly as today (no workspace check for
  seat0), and the focus of every other seat that has no popup grab and whose
  focused window is on that workspace or that has no focused window.
- `xdg_activation_v1.activate` focuses for the seat recorded in the token
  (`set_serial`'s seat); a token whose seat is gone is ignored. `zwlr_foreign_toplevel_handle_v1.
  activate(seat)` focuses for that seat.
- An exclusive layer surface takes keyboard focus on every seat (each seat's
  normalization picks it). Session lock: every seat's keyboard focus goes to
  the lock surfaces; on unlock seat0's pre-lock focus comes from
  `SessionLock` (as today) and every other seat's from
  `SeatState::pre_lock_keyboard_focus`.

### D6. Per-protocol decisions

| Protocol | Seat |
|---|---|
| `wl_seat` | one global per seat. Name = seat name (`seat0` for the default seat; today's name `my_seat` changes to `seat0`). Capabilities: pointer and keyboard on every seat, as today. A `wl_seat` bound after its seat is gone sends capabilities 0 and no name, and creates inert children. |
| `wl_pointer`, `wl_keyboard`, `wl_touch` | the seat of their `wl_seat`. `wl_touch` stays inert. |
| `wl_data_device` (`get_data_device(seat)`) | that seat: selection, drag-and-drop. |
| `zwp_primary_selection_device_v1` | that seat's primary selection. |
| `zwlr_data_control_device_v1`, `ext_data_control_device_v1` | that seat's clipboard and primary selection. Finished when the seat is removed. |
| Xwayland selections and focus | `seat0` only. |
| `xdg_popup.grab(seat, serial)` | grab on that seat. Popup destroy removes it from whichever seat holds it. |
| `xdg_toplevel.move/resize(seat, serial)` | serial validated on that seat; the grab runs on that seat. `show_window_menu` stays ignored. |
| `xdg_toplevel_drag_v1` | rides on the drag of the seat that started it. |
| `xdg_activation_token_v1.set_serial(serial, seat)` | serial validated on that seat; the token remembers the `SeatId`. |
| `zwlr_foreign_toplevel_handle_v1.activate(seat)` | focus for that seat. |
| `zwp_relative_pointer_v1`, pointer gestures, `wp_cursor_shape_device_v1`, `wp_pointer_warp_v1`, pointer constraints | the seat of the `wl_pointer` they were created from. A constraint only activates on its pointer's seat. One constraint per surface stays (see "Decisions taken with the coordinator"). |
| `zwp_keyboard_shortcuts_inhibitor_v1` | stores the seat. Bindings of a seat are inhibited only by an inhibitor of that seat on that seat's focused surface. One inhibitor per surface stays. |
| `ext_idle_notifier_v1` (`get_idle_notification(seat)`, `get_input_idle_notification(seat)`) | per seat: only activity on that seat resets it. A notification whose seat is gone never fires again. Output wake-on-input reacts to every seat. |
| `zwp_idle_inhibit_manager_v1` | global, unchanged. |
| `zwp_text_input_manager_v3.get_text_input(seat)` | the text input belongs to that seat and follows that seat's keyboard focus. |
| `zwp_input_method_manager_v2.get_input_method(seat)` | one input method per seat. Its keyboard grab and popups belong to that seat. |
| `zwp_virtual_keyboard_manager_v1.create_virtual_keyboard(seat)` | keys go to that seat. |
| `zwlr_virtual_pointer_manager_v1.create_virtual_pointer(seat?)` | that seat, or `seat0` when the seat argument is null. The seat's `has_pointer()` counts it while it lives. |
| `ext_session_lock_v1` | all seats. |
| `zwlr_layer_surface_v1` keyboard interactivity | `exclusive` takes every seat's focus; `on_demand` is focused by the seat that clicks it. |
| `ext_image_copy_capture_manager_v1.create_pointer_cursor_session(pointer)` | that pointer's seat cursor. `capture::cursor_snapshot_for_seat(state, seat, scale)` replaces the single-seat `cursor_snapshot(state, scale)`. Painted cursors in toplevel / output captures and wlr-screencopy `overlay_cursor` use `seat0`. |

### D7. Device assignment and config syntax

```toml
# Devices are matched in file order: the first [[seat]] with a matching rule wins.
# Devices that match no rule go to seat0.
[[seat]]
name = "seat1"
devices = [
  { name = "Logitech USB Receiver" },              # libinput device name
  { sysname = "event7" },                          # kernel node under /dev/input
  { id_path = "pci-0000:00:14.0-usb-0:3:1.0" },    # udev ID_PATH
  { name = "AT Translated Set 2 keyboard", id_path = "platform-i8042-serio-0" },
]
```

- `name`: 1 to 32 characters from `[A-Za-z0-9_-]`, unique among `[[seat]]`
  tables. `seat0` is allowed; it creates nothing and sends matching devices to
  `seat0` explicitly (useful before a broader rule).
- Each `devices` entry needs at least one of `name`, `sysname`, `id_path`. A
  device matches when every key given equals the device's value exactly
  (case-sensitive, no globs). A device without `ID_PATH` never matches an
  entry that names `id_path`.
- A seat named in config exists while it is named in config, even with no
  device (jay keeps configured seats). Removing it from the config and
  reloading removes it (its devices go back through the rules).
- Startup and every reload re-apply the rules to every device, except that
  an IPC move is remembered per (sysname, name) across device re-open and
  reloads; a change to `[[seat]]` clears it and the rules win.
- IPC `move_device` moves one device to a seat by name; an unknown seat name
  creates that seat (origin `Ipc`). IPC-created seats live until the
  compositor exits (they are not in config, so a reload does not remove them;
  see "Decisions taken with the coordinator").

### D8. Cursors

- `seat0`: unchanged (hardware cursor plane, software fallback).
- Every other live seat whose `has_pointer()` is true: its cursor (named or
  surface) is collected as `SceneItem`s and appended as overlay items after
  the IME popups and drag icons, on every output it intersects. Both renderers
  draw scene items, so GLES and Vulkan need no change.
- Drag-and-drop icons are drawn for every seat with an active drag.
- The cursor theme and size apply to every seat (`apply_general_settings`).
- Non-seat0 cursors are part of the composited frame, so they also appear in
  output captures. They are not drawn on the protected lock-blank frame.

### D9. IPC

- `{"request":"seats"}` -> `{"ok":{"seats":[{"name","focused_window","devices":[{"name","sysname","id_path","pointer","keyboard"}]}]}}`.
- `{"request":"move_device","device":"event7","seat":"seat1"}` -> `{"ok":"done"}`.
  `device` matches a sysname first; when no sysname matches, every device
  whose libinput name equals it. No match is an error.
- `{"request":"focused_window"}` stays seat0; `{"request":"focused_window","seat":"seat1"}`
  reports that seat (unknown seat is an error). The `focused_window`
  subscription topic stays seat0.
- `temactl seats [-j]`, `temactl move-device DEVICE SEAT`,
  `temactl focused-window [-j] [--seat NAME]`.

### D10. Xwayland

Xwayland follows seat0: X keyboard focus, X selections, the X cursor and X
focus-in requests read and write `state.seats.seat0`. Only seat0's focus
change dispatches `XwaylandAction::KeyboardFocus`.

Decided with the user: the extra `wl_seat` globals are **not** hidden from
Xwayland (same as jay). Xwayland may bind every seat and gets that seat's
`wl_pointer` / `wl_keyboard` enter, motion, button and key events like any
client, so an X11 window under another seat's pointer, or focused by another
seat, receives that seat's input through Xwayland's input devices. What
stays seat0-only is what tema's X window manager drives: X keyboard focus
(`SetInputFocus`, `_NET_ACTIVE_WINDOW`), X clipboard and primary selection,
and the X root cursor. So an X11 app typed into from seat1 may not show
itself as focused or active, and copy/paste between X11 and Wayland apps
only works through seat0's clipboard. (TRANSIENT_SEAT_PLAN hides transient
`wl_seat` globals from sandboxed clients through its own `Global` hook; this
plan adds no such hook.)

### D11. Removal and retired seats

`remove_seat` releases everything while the seat is still live (so the leave,
release and cancelled events are queued with the seat's resources), then
moves the `SeatState` into `Seats::retired` and queues
`ClientManagerAction::PurgeRetiredSeats`. The runner queue is FIFO, so every
`ClientAction::SeatEvent { seat, .. }` queued before that action is written
with the retired seat's resource lists. `PurgeRetiredSeats` drops the retired
states. `SeatState.retiring` is set during the release so that focus
normalization returns `None` and pointer refresh does nothing for that seat.

---

## Measured scale (commit 0e9c9eb)

Re-measure before Phase 1 (the two earlier plans add about 50 uses, mostly
in tests, so expect roughly 1390; the exact number does not matter, every
check in this plan is "0 left" or "compiles"):

```sh
SRC=$(git ls-files -- 'src/*.rs' | grep -v '^src/protocol_generated.rs$')
perl -0777 -ne '$c += () = /\bstate\s*\.seat\b/g; END { print "$c\n" }' $SRC
```

At `0e9c9eb`, `state.seat` occurred **1339 times in 72 files**: 1193 on one line
(`state.seat.foo`) and 146 split by rustfmt across lines
(`state` / `.seat` / `.foo()`), measured with
`perl -0777 -ne '$c += () = /\bstate\s*\.seat\b/g; END { print "$c\n" }' $SRC`.
About 475 are in production functions; the rest are tests. Tests keep using
`state.seats.seat0` forever (they test seat0), so only production code is
converted after Phase 1. Because rustfmt splits chains, every search and
replacement in this plan uses patterns that allow whitespace and newlines
around the dots (`state\s*\.\s*seats\s*\.\s*seat0`); a plain
`rg 'state.seats.seat0'` misses the split ones.

| File | lines with `state.seat` | production functions touching it |
|---|---|---|
| src/seat.rs | 296 | 24 free functions (103 sites); tests 193 |
| src/input/focus.rs | 67 | 14 (47) |
| src/clients.rs | 59 | 15 (52) |
| src/input/pointer_lock.rs | 60 | 6 (14) |
| src/input/pointer_confine.rs | 47 | 9 (21) |
| src/wayland_objects/zwlr_virtual_pointer_v1.rs | 45 | 2 (3) |
| src/input/grab.rs | 40 | 15 (38) |
| src/wayland_objects/zwlr_data_control_device_v1.rs | 39 | 4 (8) |
| src/wayland_objects/xdg_toplevel_drag_v1.rs | 37 | 1 (1) |
| src/input/pointer_warp.rs | 30 | 1 (7) |
| src/xwayland/xwm/focus_tests.rs | 28 | tests only |
| src/wayland_objects/wl_surface.rs | 25 | 3 (3) |
| src/input/gesture.rs | 23 | 6 (14) |
| src/wayland_objects/wl_data_device.rs | 23 | 3 (8) |
| src/xwayland/xwm/selection_tests.rs | 21 | tests only |
| src/wayland_objects/zwp_primary_selection_device_v1.rs | 21 | 3 (7) |
| src/input/ime.rs | 20 | 14 (21) |
| src/drm.rs | 20 | 7 (15) |
| src/wayland_objects/wl_data_offer.rs | 20 | 3 (6) |
| src/input/toplevel_drag.rs | 16 | 9 (16) |
| src/xwayland/selection_source.rs | 12 | tests only |
| src/tiling.rs | 11 | 2 (2) |
| src/wayland_objects/ext_session_lock_manager_v1.rs | 11 | tests only |
| src/wayland_objects/zwp_input_method_v2.rs | 11 | 3 (7) |
| src/wayland_objects/zwp_text_input_v3.rs | 11 | 2 (3) |
| others (49 files) | 1 to 10 each | see each phase |

`rg -o '\bstate\.keyboard\b' src | wc -l`: 38 occurrences in 8 files
(seat.rs 24 lines, zwp_virtual_keyboard_v1.rs 4, input/focus.rs 3, dbus.rs 2,
udev.rs 2, ime.rs 1, output_power.rs 1, ext_session_lock_manager_v1.rs 1).
`self.seat` in `src/state.rs`: 6 sites (lines 2757, 3575, 3975, 4930, 4937,
one of them split across lines).

Call sites of the most used seat functions (production + tests):
`set_keyboard_focus` 96, `handle_keyboard_key` 71, `handle_pointer_button`
61, `handle_pointer_motion` 34, `set_keyboard_focus_from_surface` 23,
`abort_pointer_interactive_grab` 15, `refresh_pointer_focus` 14,
`complete_drag_drop` 13, `record_real_input` 13, `cancel_active_drag` 12.
These counts are why call sites are rewritten with the scripted recipes
below instead of by hand.

---

## Mechanical recipes (used by several phases)

Run every command from the repository root. Shell variables do not
survive between separate command invocations: **every shell snippet in this
plan that uses `$SRC` must start with the `SRC=...` line below, in the same
invocation** (the snippets that define it already do; where prose says
"run `... $SRC`", run the `SRC=` line first in that same shell). `SRC` means:

```sh
SRC=$(git ls-files -- 'src/*.rs' | grep -v '^src/protocol_generated.rs$')
```

### R1a: add `crate::seats::SeatId::SEAT0` as the third argument

For functions whose first two parameters are `state` and `dispatcher`; the
seat goes right after `dispatcher`. `NAMES` is a `|`-separated list.

```sh
perl -0777 -pi -e 's/(?<![.\w])(?<!fn )\b(NAMES)\(\s*([^,()]+?)\s*,\s*([^,()]+?)\s*([,)])(?!\s*(?:[\w.]*\.)?seat(?:_id)?\b|\s*crate::seats::|\s*SeatId::)/$1($2, $3, crate::seats::SeatId::SEAT0$4/g' FILES
```

### R1b: add `crate::seats::SeatId::SEAT0` as the second argument

For functions with no dispatcher (or whose first parameter is the
dispatcher, like `dispatch_client_event`); the seat goes right after the
first parameter.

```sh
perl -0777 -pi -e 's/(?<![.\w])(?<!fn )\b(NAMES)\(\s*([^,()]+?)\s*([,)])(?!\s*(?:[\w.]*\.)?seat(?:_id)?\b|\s*crate::seats::|\s*SeatId::)/$1($2, crate::seats::SeatId::SEAT0$3/g' FILES
```

Both recipes skip definitions (`fn name(`), method calls (`.name(`), and
calls that already pass a seat at that position (the lookahead
`(?!\s*(?:[\w.]*\.)?seat(?:_id)?\b|\s*crate::seats::|\s*SeatId::)` after the
last captured `,`/`)`), so running a recipe twice, or after a hand edit that
already passes `seat`, `self.seat`, `x.seat()`, `seat_id` or a `SeatId`
constant, changes nothing. A
call whose first or second argument contains a comma or parenthesis (for
example `&mut client.test_dispatcher(&mut d)`) is not rewritten; `cargo
build` then reports `E0061` at it, and you insert
`crate::seats::SeatId::SEAT0` at the same position by hand. After R1a/R1b run
`cargo fmt`.

### The helper script `ms_tool.py`

R2, R3 and the "Done when" checks use a helper script whose full source is
the appendix at the end of this plan. Before Phase 3 (and again whenever
`/tmp/tema_ms_tool.py` is missing, for example after a reboot), write it
outside the repository, so it is never staged:

```sh
python3 - <<'EOF'
import pathlib, re
plan = pathlib.Path("MULTI_SEAT_PLAN.md").read_text()
appendix = plan[plan.index("## Appendix: `ms_tool.py`"):]
code = re.search(r"```python\n(.*?)```", appendix, re.S).group(1)
pathlib.Path("/tmp/tema_ms_tool.py").write_text(code)
EOF
python3 /tmp/tema_ms_tool.py list src/seat.rs >/dev/null && echo ok
```

(run from the repository root; it copies the appendix code block byte for
byte). Run it with `python3 /tmp/tema_ms_tool.py ...` from the repository
root. It only edits the files you name. Commands:

- `python3 /tmp/tema_ms_tool.py convert [--after PARAM] FILE FN [FN ...]`:
  R2 on the named non-test functions of `FILE`. `--after PARAM` puts the
  seat right after the parameter named `PARAM` instead of the default
  position (used where a recipe inserts the seat elsewhere, for example
  `--after state` in Phase 3 step 5b).
- `python3 /tmp/tema_ms_tool.py r3 FILE [FILE ...]`: R3 on every non-test function
  of those files that has a `seat: SeatId` parameter.
- `python3 /tmp/tema_ms_tool.py list FILE [FILE ...]`: non-test functions that still
  read `state.seats.seat0` (also when split across lines), with counts.

The script stops with a message (and changes nothing in that file) when a
function name is missing, ambiguous, or has a local named `seat`. Follow the
message; if it says something else, stop and report.

### R2: convert a function body

For each function a phase lists as converted:
1. If the body declares a local named `seat` (`let seat = &mut state.seats.seat0;`
   and similar), rename that local and its uses to `seat_state` by hand
   first.
2. Run `python3 /tmp/tema_ms_tool.py convert FILE FN ...`. It adds
   `seat: crate::seats::SeatId` right after the `dispatcher` parameter (or
   right after `state` when there is no dispatcher; a phase that wants
   another position says so and you move it by hand), replaces
   `state.seats.seat0` (also split across lines) with `state.seats[seat]`
   inside that body, and replaces `crate::seats::SeatId::SEAT0` with `seat`
   inside that body.
3. A function whose state parameter is not named `state` (for example
   `self` in a `State` method) is converted by hand with the same rules.

### R3: use the seat that is in scope

After R1a/R1b, run `python3 /tmp/tema_ms_tool.py r3 $SRC`: inside every non-test
function that has a `seat: SeatId` parameter (converted in this phase or an
earlier one), `crate::seats::SeatId::SEAT0` becomes `seat`. Calls outside such
functions keep `SEAT0` unless the phase's caller table says otherwise.

Convention that makes R3 safe: code that means seat0 on purpose (snippets in
this plan, Xwayland, borders) writes `SeatId::SEAT0` with a
`use crate::seats::SeatId;` import, never the fully qualified
`crate::seats::SeatId::SEAT0`. Only the recipes write the fully qualified
form, as a placeholder.

Imports: whenever a snippet in this plan writes `SeatId`, `SeatOrigin` or
`SeatState` unqualified, add the matching `use crate::seats::SeatId;` (or
`crate::seats::SeatOrigin`, `crate::seat::SeatState`) to that file if it
is missing; the compiler reports a missing one as `E0433`/`E0412`. Never
import a name twice (`E0252`). The `use` lines added to `src/seats.rs`
across the plan, in order: Phase 1 (`std::{cell::Cell, collections::BTreeMap,
ops::{Index, IndexMut}, rc::Rc}`, `crate::seat::SeatState`); Phase 3
(`clients::Resolved`, `protocol_generated::{WlKeyboardId, WlPointerId, WlSeatId}`,
`state::State`); Phase 5 (`clients::ClientId`,
`protocol_generated::{WlDataOfferId, XdgToplevelDragV1Id}`, `state::ObjectId`);
Phase 7 (the four input-method ids); Phase 9a (`runner::Dispatcher`);
Phase 10 (`std::collections::BTreeSet`, `clients::{ClientAction, ClientManagerAction}`,
`drm::request_outputs_for_points`, `globals::Global`); Phase 11
(`config::InputDeviceInfo`, `state::InputId`). Merge them into the existing
`use crate::{...}` block if you prefer; just never repeat a name.

### R4: borrow errors after R2

`state.seats[seat]` borrows all of `state.seats`, where `state.seats.seat0`
only borrowed one field. If `cargo build` reports `E0499` or `E0502` on a
statement that uses `state.seats[seat]` twice, hoist the inner read into a
`let` on the line before and use the local. Example:

```rust
// before (fails)
state.seats[seat].set_active_drag_phase(state.seats[seat].next_phase());
// after
let phase = state.seats[seat].next_phase();
state.seats[seat].set_active_drag_phase(phase);
```

If an error cannot be fixed this way, stop and report.

### Order inside every phase

1. Every `python3 /tmp/tema_ms_tool.py convert ...` command of the phase.
2. The call-site recipes (R1a/R1b `perl` commands), `cargo fmt`, then
   `python3 /tmp/tema_ms_tool.py r3 $SRC`.
3. Every hand edit and code snippet of the phase, in the order the phase
   lists them (snippets are written with the final signatures, so they go
   after the recipes). Exception: a phase that says "do this first" (for
   example Phase 4's State queries) means before step 1.
4. `cargo fmt`, `cargo build`, fix the `E0061` sites the phase predicts,
   then the tests.

`list` and `r3` over all of `$SRC` take about 50 seconds; give those
commands a timeout of at least 120 s.

### Staging and committing (every phase)

```sh
cargo fmt
git add -u
git add <every new file the phase creates>   # only Phase 1 creates one: src/seats.rs
git status --short | grep -v '^??'
```

The last command must list only files this phase changed. Never use
`git add -A` or `git add .`; never stage the untracked junk in the tree
(`src/#...#`, `core.*`, `*.md` plans, `__pycache__`). Then write the phase's
commit message to `/tmp/ms_commit_msg.txt` and run
`git commit -F /tmp/ms_commit_msg.txt`.

### R5: loop over every seat

Where a phase says "all seats", write exactly:

```rust
for seat in state.seats.ids() {
    <call>(state, dispatcher, seat, <other arguments>);
}
```

`ids()` returns an owned `Vec`, so the loop body may borrow `state`
mutably.

---
## Phase 1: `SeatId`, `Seats`, and the `state.seats.seat0` rename

**Goal:** `State` holds `seats: Seats` with only `seat0`. Every former
`state.seat` reads `state.seats.seat0`. Serials come from one shared counter.
No behavior change.

### Steps

1. Create `src/seats.rs`:

```rust
//! Seat ids and the seat container. `seat0` always exists; other seats are
//! created by config, IPC or ext-transient-seat (see `MULTI_SEAT_PLAN.md`).

use std::{
    cell::Cell,
    collections::BTreeMap,
    ops::{Index, IndexMut},
    rc::Rc,
};

use crate::seat::SeatState;

/// Name of the default seat. Devices no `[[seat]]` rule matches go here.
pub const SEAT0_NAME: &str = "seat0";

/// Stable id of one seat. Ids are never reused while the compositor runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SeatId(u32);

impl SeatId {
    pub const SEAT0: SeatId = SeatId(0);
    /// Never live. `Seats` indexes it (and any other dead id) to an inert
    /// seat, so a request on an object of a removed seat cannot panic.
    pub const TOMBSTONE: SeatId = SeatId(u32::MAX);

    pub fn as_u32(self) -> u32 {
        self.0
    }
}

pub struct Seats {
    /// The default seat. Never removed. A plain field so that code which only
    /// ever means seat0 (Xwayland, borders) can borrow it like any field.
    pub seat0: SeatState,
    others: BTreeMap<SeatId, SeatState>,
    /// Removed seats whose queued client events are not written yet.
    retired: BTreeMap<SeatId, SeatState>,
    next_id: u32,
    /// One serial counter for every seat: a serial never means two things.
    serial: Rc<Cell<u32>>,
    /// What `seats[id]` returns for an id that is neither live nor retired.
    /// Never in `ids()`, never registered on purpose; whatever code writes
    /// into it is ignored (no event is ever sent from it).
    tombstone: SeatState,
}

impl Seats {
    pub(crate) fn new() -> Self {
        let serial = Rc::new(Cell::new(1));
        let seat0 = SeatState::new(SeatId::SEAT0, SEAT0_NAME.to_string(), Rc::clone(&serial));
        let tombstone =
            SeatState::new(SeatId::TOMBSTONE, "(removed seat)".to_string(), Rc::clone(&serial));
        Self {
            seat0,
            others: BTreeMap::new(),
            retired: BTreeMap::new(),
            next_id: 1,
            serial,
            tombstone,
        }
    }

    /// A serial that belongs to no seat (configure serials of lock surfaces
    /// and similar). Same counter as every seat.
    pub(crate) fn next_serial(&self) -> u32 {
        let serial = self.serial.get();
        self.serial.set(serial.wrapping_add(1).max(1));
        serial
    }

    /// Live seats without allocating: seat0 first, then by id.
    pub fn iter(&self) -> impl Iterator<Item = (SeatId, &SeatState)> + '_ {
        std::iter::once((SeatId::SEAT0, &self.seat0))
            .chain(self.others.iter().map(|(id, seat)| (*id, seat)))
    }

    /// Live seats only.
    pub fn contains(&self, id: SeatId) -> bool {
        id == SeatId::SEAT0 || self.others.contains_key(&id)
    }

    /// Live or retired.
    pub fn get(&self, id: SeatId) -> Option<&SeatState> {
        if id == SeatId::SEAT0 {
            return Some(&self.seat0);
        }
        self.others.get(&id).or_else(|| self.retired.get(&id))
    }

    /// Live or retired.
    pub fn get_mut(&mut self, id: SeatId) -> Option<&mut SeatState> {
        if id == SeatId::SEAT0 {
            return Some(&mut self.seat0);
        }
        if let Some(seat) = self.others.get_mut(&id) {
            return Some(seat);
        }
        self.retired.get_mut(&id)
    }

    /// Live seats: seat0 first, then by id.
    pub fn ids(&self) -> Vec<SeatId> {
        std::iter::once(SeatId::SEAT0).chain(self.others.keys().copied()).collect()
    }

    pub fn by_name(&self, name: &str) -> Option<SeatId> {
        if self.seat0.name() == name {
            return Some(SeatId::SEAT0);
        }
        self.others
            .iter()
            .find(|(_, seat)| seat.name() == name)
            .map(|(id, _)| *id)
    }

    /// Number of live seats.
    pub fn len(&self) -> usize {
        1 + self.others.len()
    }

    pub(crate) fn serial_counter(&self) -> Rc<Cell<u32>> {
        Rc::clone(&self.serial)
    }

    /// The tombstone was never written. Tests of dead-seat paths assert it.
    #[cfg(test)]
    pub(crate) fn tombstone_is_pristine(&self) -> bool {
        let seat = &self.tombstone;
        seat.keyboard_focus().is_none()
            && seat.pointer_focus.is_none()
            && seat.pointer_position() == (0.0, 0.0)
            && seat.selection_source().is_none()
            && seat.primary_selection_source().is_none()
            && seat.active_drag().is_none()
            && seat.popup_grab_client().is_none()
            && seat.pointer_interactive_grab.is_none()
    }
}

/// Live or retired seat; any other id gives the inert tombstone seat
/// (never panics).
impl Index<SeatId> for Seats {
    type Output = SeatState;

    fn index(&self, id: SeatId) -> &SeatState {
        match self.get(id) {
            Some(seat) => seat,
            None => {
                log::trace!("seat {id:?} is gone; using the inert tombstone seat");
                &self.tombstone
            }
        }
    }
}

impl IndexMut<SeatId> for Seats {
    fn index_mut(&mut self, id: SeatId) -> &mut SeatState {
        if id == SeatId::SEAT0 {
            return &mut self.seat0;
        }
        if self.others.contains_key(&id) {
            return self.others.get_mut(&id).expect("checked");
        }
        if self.retired.contains_key(&id) {
            return self.retired.get_mut(&id).expect("checked");
        }
        log::trace!("seat {id:?} is gone; using the inert tombstone seat");
        &mut self.tombstone
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seat0_is_live_named_and_indexable() {
        let seats = Seats::new();
        assert!(seats.contains(SeatId::SEAT0));
        assert_eq!(seats.ids(), vec![SeatId::SEAT0]);
        assert_eq!(seats.len(), 1);
        assert_eq!(seats[SeatId::SEAT0].name(), SEAT0_NAME);
        assert_eq!(seats[SeatId::SEAT0].id(), SeatId::SEAT0);
        assert_eq!(seats.by_name("seat0"), Some(SeatId::SEAT0));
        assert_eq!(seats.by_name("seat1"), None);
        assert!(!seats.contains(SeatId(7)));
        assert!(seats.get(SeatId(7)).is_none());
        assert_eq!(seats.iter().map(|(id, _)| id).collect::<Vec<_>>(), vec![SeatId::SEAT0]);
    }

    #[test]
    fn a_dead_id_indexes_the_tombstone_instead_of_panicking() {
        let seats = Seats::new();
        assert_eq!(seats[SeatId(7)].id(), SeatId::TOMBSTONE);
        assert!(seats.tombstone_is_pristine());
        assert!(!seats.contains(SeatId::TOMBSTONE));
        assert_eq!(seats.ids(), vec![SeatId::SEAT0]);
    }

    #[test]
    fn the_seat_less_serial_uses_the_shared_counter() {
        let mut seats = Seats::new();
        let a = seats.seat0.next_serial();
        let b = seats.next_serial();
        let c = seats.seat0.next_serial();
        assert!(a < b && b < c, "{a} {b} {c}");
    }

    #[test]
    fn seats_sharing_the_counter_never_repeat_a_serial() {
        let mut seats = Seats::new();
        let mut other = SeatState::new(SeatId(1), "other".to_string(), seats.serial_counter());
        let a = seats.seat0.next_serial();
        let b = other.next_serial();
        let c = seats.seat0.next_serial();
        assert!(a < b && b < c, "{a} {b} {c}");
    }
}
```

`src/main.rs` starts with `#![allow(dead_code)]`, so items that a later
phase uses (`next_id`, `retired`, `by_name`, ...) do not warn now.

This phase was dry-run on a copy of commit `0e9c9eb`: after steps 1 to 6,
`cargo check --tests` reports only one warning, the unused
`seat::SeatState` import in `src/state.rs` (step 5 removes it).

2. `src/main.rs`: add `mod seats;` on the line after `mod seat;` (line 206).

3. `src/seat.rs`, struct `SeatState` (line 352):
   - Replace the field `current_serial: u32,` with:
     ```rust
     id: crate::seats::SeatId,
     name: String,
     /// Shared with every other seat, see `Seats::serial_counter`.
     serial: Rc<std::cell::Cell<u32>>,
     ```
   - Replace the line `impl Default for SeatState {` with `impl SeatState {`
     and the line `    fn default() -> Self {` with
     `    pub(crate) fn new(id: crate::seats::SeatId, name: String, serial: Rc<std::cell::Cell<u32>>) -> Self {`.
   - In that struct literal replace `current_serial: 1,` with
     `id, name, serial,` (three fields).
   - Right after that `impl` block add:
     ```rust
     #[cfg(test)]
     impl Default for SeatState {
         fn default() -> Self {
             Self::new(
                 crate::seats::SeatId::SEAT0,
                 crate::seats::SEAT0_NAME.to_string(),
                 Rc::new(std::cell::Cell::new(1)),
             )
         }
     }
     ```
   - In `impl SeatState` (the block that starts at line 498), replace
     `next_serial` with:
     ```rust
     pub(crate) fn next_serial(&mut self) -> u32 {
         let serial = self.serial.get();
         self.serial.set(serial.wrapping_add(1).max(1));
         serial
     }

     /// Next serial `next_serial` would return. For logs only.
     pub(crate) fn current_serial(&self) -> u32 {
         self.serial.get()
     }

     pub fn id(&self) -> crate::seats::SeatId {
         self.id
     }

     pub fn name(&self) -> &str {
         &self.name
     }
     ```

4. Mechanical rename (measured: 1339 occurrences in 72 files, 146 of them
   split across lines by rustfmt, which is why this is a multi-line `perl`
   and not `sed`):
   ```sh
   SRC=$(git ls-files -- 'src/*.rs' | grep -v '^src/protocol_generated.rs$')
   perl -0777 -pi -e 's/\bstate(\s*)\.seat\b/state$1.seats.seat0/g' $SRC
   perl -0777 -pi -e 's/\bself(\s*)\.seat\b/self$1.seats.seat0/g' src/state.rs
   ```
   The second command changes exactly 6 sites, all in `State` methods (lines
   2757, 3575, 3975, 4930, 4937 and one split chain). Other files have
   unrelated `self.seat` fields (for example `xdg_activation_token_v1.rs`);
   do not touch them.

5. `src/state.rs`:
   - Field (line 1259): `pub seat: SeatState,` becomes
     `pub seats: crate::seats::Seats,`.
   - Initializer (line 1412): `seat: SeatState::default(),` becomes
     `seats: crate::seats::Seats::new(),`.
   - Remove `seat::SeatState,` from the `use crate::{...}` list (line 28) if
     it is now unused (the compiler warns).

6b. Two serials belong to no seat: in `src/clients.rs` (`Client::process`,
   the arm that configures a lock surface after an output change, around line
   3969) and in `src/wayland_objects/ext_session_lock_v1.rs`
   (`create_lock_surface`, around line 333), the renamed
   `state.seats.seat0.next_serial()` becomes `state.seats.next_serial()`.

6. `src/seat.rs` `handle_keyboard_key` logs `state.seats.seat0.current_serial`
   (a field read, line 2105). Change it to
   `state.seats.seat0.current_serial()`.

7. `cargo fmt`, `cargo build`. Any other error: stop and report.

### Tests

The four tests in `src/seats.rs` above. All existing tests must pass
unchanged.

**Done when** (first run `SRC=$(git ls-files -- 'src/*.rs' | grep -v '^src/protocol_generated.rs$')` and `cargo fmt`): `perl -0777 -ne '$c += () = /\bstate\s*\.seat\b/g; END { print "$c\n" }' $SRC`
prints `0`; `rg -n 'current_serial' src/seat.rs` shows only the new method and
the log line; `cargo build` (no new warnings) and `cargo test` pass.

**Commit:**
```
Hold seats in a Seats container with seat0

Add src/seats.rs with SeatId and Seats. State.seat becomes
State.seats; every state.seat use is renamed to state.seats.seat0
(1339 sites). Seats draw serials from one shared counter. No behavior
change.
```

---

## Phase 2: keyboard state per seat

**Goal:** each `SeatState` owns its `KeyboardState`. `State.keyboard` is
gone. No behavior change.

### Steps

1. `src/seat.rs`, struct `SeatState`: add the field
   ```rust
   /// xkb state, pressed keys and modifiers of this seat. Keymap: `State::xkb`.
   pub(crate) keyboard: crate::xkb::KeyboardState,
   ```
   `SeatState::new` gains a fourth parameter `keyboard: crate::xkb::KeyboardState`
   and puts `keyboard,` in the struct literal. The `#[cfg(test)] impl Default`
   passes `crate::xkb::Xkb::new().create_keyboard_state()`.

2. `src/seats.rs`: `Seats::new()` becomes
   `Seats::new(keyboard: crate::xkb::KeyboardState, tombstone_keyboard: crate::xkb::KeyboardState)`
   and passes `keyboard` to seat0's `SeatState::new` and `tombstone_keyboard`
   to the tombstone's. Inside the tombstone's constructor call in `new`,
   the third argument stays `Rc::clone(&serial)`. In every test of
   `src/seats.rs`, `Seats::new()` becomes
   `Seats::new(crate::xkb::Xkb::new().create_keyboard_state(), crate::xkb::Xkb::new().create_keyboard_state())`,
   and the `SeatState::new(SeatId(1), "other".to_string(), seats.serial_counter())`
   call gets a fourth argument `crate::xkb::Xkb::new().create_keyboard_state()`.

3. `src/state.rs`: remove the field `pub keyboard: KeyboardState,` (line 1260)
   and its initializer `keyboard,` (line 1413). `State::new` keeps its
   `keyboard: KeyboardState` parameter and builds
   `seats: crate::seats::Seats::new(keyboard, xkb.create_keyboard_state()),`
   (write that field before the `xkb` field moves into the struct literal,
   or bind `let tombstone_keyboard = xkb.create_keyboard_state();` at the top
   of `State::new`). Remove `KeyboardState` from
   the `xkb::{...}` import if it becomes unused.

4. Mechanical rename (38 occurrences in 8 files):
   ```sh
   SRC=$(git ls-files -- 'src/*.rs' | grep -v '^src/protocol_generated.rs$')
   perl -0777 -pi -e 's/\bstate(\s*)\.keyboard\b/state$1.seats.seat0.keyboard/g' $SRC
   ```

5. `cargo fmt`, `cargo build`, `cargo test`.

**Done when** (first run `SRC=$(git ls-files -- 'src/*.rs' | grep -v '^src/protocol_generated.rs$')` and `cargo fmt`): `perl -0777 -ne '$c += () = /\bstate\s*\.keyboard\b/g; END { print "$c\n" }' $SRC`
prints `0`; build and tests pass.

**Commit:**
```
Move the xkb keyboard state into each seat

SeatState owns its KeyboardState (pressed keys and modifiers).
State.keyboard is removed and its uses read state.seats.seat0.keyboard.
Every seat uses the global keymap.
```

---

## Phase 3: seat identity on wl_seat objects and seat events

**Goal:** `wl_seat`, `wl_pointer` and `wl_keyboard` objects know their
`SeatId`. Seat events and drag events carry the seat, and the client writes
them with that seat's resources. Client disconnect cleans every seat. Still
only seat0 exists, so behavior is unchanged except the `wl_seat.name`
(`seat0` instead of `my_seat`).

### Steps

0. Write `/tmp/tema_ms_tool.py` from the appendix with the command in "The
   helper script" (first use of the tool in this plan).

1. `src/seats.rs`: add the lookups.
   ```rust
   use crate::{
       clients::Resolved,
       protocol_generated::{WlKeyboardId, WlPointerId, WlSeatId},
       state::State,
   };

   /// Seat of a `wl_seat` resource, when that seat is still live.
   pub(crate) fn seat_of_wl_seat(state: &State, seat: Resolved<WlSeatId>) -> Option<SeatId> {
       let id = seat.try_ref(state)?.seat();
       state.seats.contains(id).then_some(id)
   }

   /// Seat of a `wl_pointer` resource, when that seat is still live.
   pub(crate) fn seat_of_wl_pointer(state: &State, pointer: Resolved<WlPointerId>) -> Option<SeatId> {
       let id = pointer.try_ref(state)?.seat();
       state.seats.contains(id).then_some(id)
   }

   /// Seat of a `wl_keyboard` resource, when that seat is still live.
   pub(crate) fn seat_of_wl_keyboard(
       state: &State,
       keyboard: Resolved<WlKeyboardId>,
   ) -> Option<SeatId> {
       let id = keyboard.try_ref(state)?.seat();
       state.seats.contains(id).then_some(id)
   }
   ```
   `try_ref` returns `None` while the object is grabbed (inside its own
   request handler); there, use the object's own `seat` field instead.

2. `src/wayland_objects/wl_seat.rs`:
   - `pub struct WlSeatGlobal { seat: SeatId }`. `WlSeatGlobal::new()` keeps
     its signature and returns `Box::new(Self { seat: SeatId::SEAT0 })` (it is
     still listed in `Globals::initialize`, so seat0's global is advertised
     at startup exactly as today). Add
     `pub(crate) fn for_seat(seat: SeatId) -> Box<dyn Global> { Box::new(Self { seat }) }`.
     Remove the `// TODO: WlSeatGlobal should be added dynamically` comment in
     `src/globals.rs`.
   - `bind`: build `WlSeat { id, version, seat: self.seat }`. If
     `state.seats.contains(self.seat)`, send capabilities as today and, for
     `version >= NAME_SINCE`, the name `state.seats[self.seat].name()`. If the
     seat is gone, send `capabilities` with `0` and no name.
   - `pub struct WlSeat { id, version, seat: SeatId }`. `WlSeat::new(id)`
     (used by tests) sets `seat: SeatId::SEAT0`. Add
     `pub(crate) fn seat(&self) -> SeatId { self.seat }`.
   - `send_capabilities(&self, capabilities: u32, dispatcher)` takes the
     value; `send_name(&self, name: &str, dispatcher)` takes the name (no more
     `"my_seat"`).
   - `GetPointer`: `WlPointer::new(id, self.version).on_seat(self.seat)`;
     register with `if let Some(seat) = state.seats.get_mut(self.seat) { seat.register_pointer(pointer) }`
     only when `state.seats.contains(self.seat)`.
   - `GetKeyboard`: `WlKeyboard::new(id).on_seat(self.seat)`. If the seat is
     live, read the keymap with `state.seats[self.seat].client_keymap(..)`,
     remember it and register on that seat (today's code with
     `state.seats.seat0` replaced by `state.seats[self.seat]`). If the seat is
     gone, send the global keymap (`state.xkb.keymap_blob()`) and do not
     register.
   - `finish_data_control_devices` / `finish_ext_data_control_devices`: keep
     `state.seats.seat0` for now (Phase 8 converts them).

3. `src/wayland_objects/wl_pointer.rs`: add the field `seat: SeatId` to
   `WlPointer`; `new` sets `SeatId::SEAT0`; add
   ```rust
   pub(crate) fn on_seat(mut self, seat: SeatId) -> Self {
       self.seat = seat;
       self
   }

   pub(crate) fn seat(&self) -> SeatId {
       self.seat
   }
   ```
   In `on`: `SetCursor` and `Release` use `state.seats[self.seat]` in place of
   `state.seats.seat0`, guarded by `if !state.seats.contains(self.seat) { return Ok(()) }`
   at the top of `SetCursor` (a released or removed seat ignores
   `set_cursor`). In `Release`, unregister only when the seat is live
   (`if state.seats.contains(self.seat) { state.seats[self.seat].unregister_pointer(pointer); }`),
   then call `capture::pointer_released` as today.

4. `src/wayland_objects/wl_keyboard.rs`: same field, `new` default,
   `on_seat` and `seat()` as `WlPointer`. `Release` unregisters with
   `if state.seats.contains(self.seat) { state.seats[self.seat].unregister_keyboard(keyboard); }`.

5. Seat events carry the seat.
   - `src/clients.rs` `enum ClientAction`: `SeatEvent { event: SeatClientEvent }`
     becomes `SeatEvent { seat: crate::seats::SeatId, event: SeatClientEvent }`.
   - Patterns (about 55 lines at `0e9c9eb`, more after the timestamps plan;
     the count does not matter):
     ```sh
     SRC=$(git ls-files -- 'src/*.rs' | grep -v '^src/protocol_generated.rs$')
     sed -i -E 's/ClientAction::SeatEvent \{/ClientAction::SeatEvent { seat: _,/g' $SRC
     ```
     Then fix every construction by hand: the compiler reports each one as
     "in expressions, `_` can only be used on the left-hand side of an
     assignment". `src/seat.rs` `dispatch_client_event` writes
     `ClientAction::SeatEvent { seat, event }`; every other one is a test and
     writes `seat: crate::seats::SeatId::SEAT0`. At `0e9c9eb` there were five
     (`dispatch_client_event`, `src/clients.rs` line 6448,
     `zwp_pointer_gestures_v1.rs` `fn send`, two in `zwp_relative_pointer_v1.rs`);
     the timestamps plan's tests add more of the same shape. Fix them all the
     same way, whatever the count.
     The match arm in `Client::process` (line 3780, unqualified
     `SeatEvent { event } =>`) becomes `SeatEvent { seat, event } =>` and calls
     `self.handle_seat_event(state, &mut dispatcher, seat, event)`.
   - `src/seat.rs`:
     ```rust
     pub(crate) fn dispatch_client_event(
         dispatcher: &mut Dispatcher,
         seat: crate::seats::SeatId,
         client_id: ClientId,
         event: SeatClientEvent,
     ) {
         dispatcher.dispatch_to(client_id, ClientAction::SeatEvent { seat, event });
     }
     ```
     Callers (45 sites at `0e9c9eb`): apply **R1b** with
     `NAMES=dispatch_client_event` to `$SRC` (define `SRC=` first, in the same
     shell).
   - `src/clients.rs` `handle_seat_event`: run
     `python3 /tmp/tema_ms_tool.py convert src/clients.rs handle_seat_event` (it
     becomes `(&mut self, state, dispatcher, seat, event)` and its 27 seat
     reads use `state.seats[seat]`), then add the first statement
     `if state.seats.get(seat).is_none() { return; }`.
     This step and R1b were dry-run at `0e9c9eb`: after them and the five
     constructions above, `cargo check --tests` is clean.

5b. Input timestamps per seat (`src/input/timestamps.rs` and the two
   timestamps object files):
   ```sh
   SRC=$(git ls-files -- 'src/*.rs' | grep -v '^src/protocol_generated.rs$')
   python3 /tmp/tema_ms_tool.py convert --after state src/input/timestamps.rs send_keyboard_timestamps send_pointer_timestamps
   perl -0777 -pi -e 's/(?<![.\w])(?<!fn )\b(send_keyboard_timestamps|send_pointer_timestamps)\(\s*([^,()]+?)\s*([,)])(?!\s*(?:[\w.]*\.)?seat(?:_id)?\b|\s*crate::seats::|\s*SeatId::)/$1($2, crate::seats::SeatId::SEAT0$3/g' $SRC
   cargo fmt
   python3 /tmp/tema_ms_tool.py r3 $SRC
   ```
   The senders become `(state, seat, keyboard|pointer, time, dispatcher)` and
   read `state.seats[seat].input_timestamps`; their only callers are in
   `handle_seat_event`, which has `seat` (R3). The manager
   (`zwp_input_timestamps_manager_v1.rs`) registers on the resource's seat:
   `state.seats.seat0.input_timestamps.add_keyboard(keyboard, stamps);` becomes
   `if let Some(seat) = crate::seats::seat_of_wl_keyboard(state, keyboard) { state.seats[seat].input_timestamps.add_keyboard(keyboard, stamps); }`
   and the pointer line the same with `seat_of_wl_pointer` / `add_pointer`
   (a resource of a removed seat gets an object that never fires).
   (`--after state` puts the seat second, matching the R1b recipe; without
   it `convert` would put it after `dispatcher`, which is last here.)
   `ZwpInputTimestampsV1::unregister` (`zwp_input_timestamps_v1.rs`) removes
   from every seat. Replace the whole function with:
   ```rust
   fn unregister(&self, state: &mut State) {
       for seat in state.seats.ids() {
           let registry = &mut state.seats[seat].input_timestamps;
           match self.target {
               TimestampsTarget::Keyboard(keyboard) => {
                   registry.remove_keyboard(keyboard, self.id)
               }
               TimestampsTarget::Pointer(pointer) => registry.remove_pointer(pointer, self.id),
               TimestampsTarget::Touch => {}
           }
       }
   }
   ```
   Timestamps tests keep using seat0.

6. Drag events carry the seat. In `ClientAction`:
   `DataDeviceDragEnter { seat: crate::seats::SeatId, serial, surface, x, y, source }`,
   `DataDeviceDragLeave { seat: crate::seats::SeatId }` (was a unit variant),
   `DataDeviceDragMotion { seat: crate::seats::SeatId, time, x, y }`,
   `DataDeviceDragDrop { seat: crate::seats::SeatId }` (was a unit variant).
   - Constructions (find them with `rg -n 'DataDeviceDrag(Enter|Leave|Motion|Drop)' src`):
     every construction in `src/seat.rs` and `src/input/focus.rs` adds
     `seat: crate::seats::SeatId::SEAT0` (Phases 4 and 5 replace it).
   - Patterns: `ClientAction::DataDeviceDragLeave` in a `matches!` (for
     example `src/wayland_objects/wl_data_source.rs` line 477) becomes
     `ClientAction::DataDeviceDragLeave { .. }`; same for `DragDrop`.
   - Handlers in `Client::process` pass `seat` to
     `handle_data_device_drag_enter/leave/motion/drop`. Convert those four
     with `python3 /tmp/tema_ms_tool.py convert src/clients.rs handle_data_device_drag_enter handle_data_device_drag_leave handle_data_device_drag_motion handle_data_device_drag_drop`
     and add `if state.seats.get(seat).is_none() { return; }` as the first
     statement of each.

7. Client disconnect cleans every seat, in two passes: first every seat
   forgets the client, then the seats are repaired (so a repair on seat A
   never sees resources of the gone client still registered on seat B). In
   `Client::process`, the block that starts
   `let seat_removal = state.seats.seat0.remove_client(self.id);` (line 4228)
   up to and including the `focus_after_client_disconnect` call becomes:
   ```rust
   let removals: Vec<(crate::seats::SeatId, crate::seat::SeatClientRemovalResult)> = state
       .seats
       .ids()
       .into_iter()
       .map(|seat| (seat, state.seats[seat].remove_client(self.id)))
       .collect();
   let mut cursor_changed = false;
   let mut interactive_grab_cleared = false;
   for (seat, seat_removal) in removals {
       cursor_changed |= seat_removal.cursor_changed;
       interactive_grab_cleared |= seat_removal.interactive_grab_cleared;
       if seat_removal.selection_cleared {
           state.seats[seat].publish_clipboard_selection(&mut dispatcher, Some(self.id));
       }
       if seat_removal.primary_selection_cleared {
           state.seats[seat].publish_primary_selection(&mut dispatcher, Some(self.id));
       }
       if seat_removal.interactive_grab_cleared {
           crate::seat::recover_pointer_after_interactive_grab_loss(state, &mut dispatcher, 0);
       }
       if state.seats[seat]
           .active_drag()
           .is_some_and(|drag| drag.phase == crate::state::DragPhase::Cancelled)
       {
           crate::seat::cancel_active_drag(state, &mut dispatcher, None);
       }
       if seat_removal.keyboard_focus_cleared {
           crate::seat::focus_after_client_disconnect(state, &mut dispatcher);
       }
   }
   ```
   and the later `if seat_removal.cursor_changed || seat_removal.interactive_grab_cleared || had_client_objects`
   becomes `if cursor_changed || interactive_grab_cleared || had_client_objects`.
   (`SeatClientRemovalResult` is `pub(crate)` and `Copy` in `src/seat.rs`.)
   The three `crate::seat::` calls inside the loop get `seat` in Phases 4
   and 5 (their caller tables list this site).

8. `cargo fmt`, `cargo build`, `cargo test`.

### Tests

In `src/wayland_objects/wl_seat.rs` `mod tests`:

- `bind_sends_the_seat_name`: bind `WlSeatGlobal::new()` on a test client
  with version `wl_seat::NAME_SINCE`, exactly like
  `bind_sends_no_blur_capability_when_blur_is_disabled` in
  `src/wayland_objects/ext_background_effect_manager_v1.rs` (lines 236-248:
  `test_client_and_dispatcher`, `client.test_dispatcher`, then
  `global.bind(&mut client, &mut state, NewId::from(6), version, &mut client_dispatcher)`).
  Read the sent events with `crate::capture::test_sent_opcodes` or the
  `IoUringAction::Sendmsg` buffers as that file's `capability_flags` helper
  does, and assert one `name` event (opcode 1) whose string is `"seat0"`.
- `get_pointer_records_the_seat`: insert `WlSeat::new(WlSeatId::from(3))`,
  send `get_pointer` (request 0, new id 8) as the existing
  `get_touch_creates_an_object_the_client_can_release` test does, then
  assert `crate::seats::seat_of_wl_pointer(&state, pointer) == Some(SeatId::SEAT0)`
  and that `state.seats.seat0.pointer_resources(client_id)` contains it.

In `src/clients.rs` tests, the existing seat-event test keeps passing with
`seat: SeatId::SEAT0`. Add `a_seat_event_for_an_unknown_seat_is_dropped`:
process `ClientAction::SeatEvent { seat: <an id that is not live>, event: SeatClientEvent::PointerFrame }`
and assert no event was written:
`!dispatcher.test_has_queued_action::<crate::io_uring::model::IoUringAction>(|action| matches!(action, crate::io_uring::model::IoUringAction::Sendmsg { .. }))`. Build the unknown id in the
test with a `#[cfg(test)] pub(crate) fn from_raw(raw: u32) -> SeatId` that
you add to `impl SeatId` in `src/seats.rs`.

**Done when** (first run `SRC=$(git ls-files -- 'src/*.rs' | grep -v '^src/protocol_generated.rs$')` and `cargo fmt`): build and tests pass; `rg 'my_seat' src` prints nothing.

**Commit:**
```
Give wl_seat objects and seat events a seat id

WlSeatGlobal, WlSeat, WlPointer and WlKeyboard carry their SeatId.
ClientAction::SeatEvent and the drag events name their seat, and the
client writes them with that seat's resources. Client disconnect
cleans every seat. wl_seat.name is now the seat name, seat0.
```

---
## Phase 4: core input and focus per seat

**Goal:** the libinput-style entry points (`handle_pointer_*`,
`handle_keyboard_key`), pointer focus, keyboard focus, focus restore,
popup-grab focus and the pick helpers take a `SeatId`. Global events refresh
every seat. `activated` is true while any seat focuses a window. Xwayland only
hears about seat0's focus. Production callers that are not converted yet
pass `SeatId::SEAT0`; later phases replace those.

Files: `src/seats.rs`, `src/seat.rs`, `src/input/focus.rs`,
`src/input/pick.rs`, `src/input/interaction.rs`, `src/state.rs`,
`src/clients.rs`, `src/capture.rs`, `src/wayland_objects/wl_surface.rs`,
`src/wayland_objects/zwlr_layer_surface_v1.rs`,
`src/wayland_objects/ext_workspace_manager_v1.rs`,
`src/wayland_objects/xdg_surface.rs`,
`src/wayland_objects/zwlr_foreign_toplevel_handle_v1.rs`,
`src/output_management.rs`, `src/dbus.rs`, plus every test file the
recipes touch.

### Step 1: test helper for a second seat

`src/seats.rs`, in `impl Seats`:

```rust
/// A second live seat without a `wl_seat` global, for unit tests.
#[cfg(test)]
pub(crate) fn insert_test_seat(&mut self, name: &str) -> SeatId {
    let id = SeatId(self.next_id);
    self.next_id += 1;
    let seat = SeatState::new(
        id,
        name.to_string(),
        Rc::clone(&self.serial),
        crate::xkb::Xkb::new().create_keyboard_state(),
    );
    self.others.insert(id, seat);
    id
}
```

Add to `SeatState` (`src/seat.rs`), next to `id()`:

```rust
/// Set while `remove_seat` releases this seat: focus normalization yields
/// `None` and pointer focus refresh does nothing.
pub(crate) retiring: bool,
```
(initialized `retiring: false` in `SeatState::new`), and in `impl SeatState`:

```rust
pub(crate) fn popup_grab_contains_popup(&self, popup: Resolved<XdgPopupId>) -> bool {
    self.popup_grab
        .as_ref()
        .is_some_and(|grab| grab.popup_stack.iter().any(|(entry, _)| *entry == popup))
}
```

### Step 2: convert the functions (R2)

Do Step 5 (State focus queries) first: converted code calls
`active_output_id_for_seat`. Add `use crate::seats::SeatId;` to
`src/seat.rs`, `src/input/focus.rs` and `src/state.rs` (the snippets in
this phase write `SeatId`).

In `handle_pointer_motion`, rename the local first (R2 step 1):
`let seat = &mut state.seats.seat0;` becomes
`let seat_state = &mut state.seats.seat0;` and the two following lines use
`seat_state.pointer_pos`. Then run:

```sh
python3 /tmp/tema_ms_tool.py convert src/seat.rs handle_pointer_motion handle_pointer_button handle_pointer_button_at handle_pointer_scroll handle_pointer_motion_absolute handle_pointer_motion_absolute_at handle_keyboard_key handle_keyboard_key_at refresh_pointer_focus_at clear_pointer_focus ensure_client_keymap record_real_input update_idle_pointer_cursor refresh_pointer_focus send_relative_pointer_motion clamp_pointer_to_outputs after_pointer_warp visible_cursor_owner_client visible_dnd_icon_owner_client refresh_visible_cursor_surface_outputs refresh_visible_dnd_icon_surface_outputs resend_keyboard_modifiers begin_popup_grab request_popup_grab set_keyboard_focus_from_surface refresh_keyboard_focus refresh_keyboard_focus_with_snapshot refresh_scene_focus focus_after_client_disconnect refresh_active_drag_focus begin_pointer_binding begin_decoration_pointer_action decoration_hover_cursor_icon_names
python3 /tmp/tema_ms_tool.py convert src/input/focus.rs refresh_pointer_focus_at set_keyboard_focus set_keyboard_focus_with_snapshot set_keyboard_focus_from_surface refresh_keyboard_focus refresh_keyboard_focus_with_snapshot refresh_scene_focus refresh_pointer_focus_only focus_fullscreen_window restore_keyboard_focus_after_unlock keep_or_restore_keyboard_focus focus_after_client_disconnect finish_released_keyboard focus_after_focused_window_close mru_focus_candidate_for_workspace pointer_focus_candidate_for_workspace refresh_active_drag_focus maybe_dismiss_popup_grab_on_button refresh_pointer_focus refresh_drag_focus popup_keyboard_focus normalize_keyboard_focus normalize_keyboard_focus_with_snapshot lock_keyboard_focus
python3 /tmp/tema_ms_tool.py convert src/input/pick.rs scene_pick_for_pointer surface_focus_pick_at surface_focus_pick_at_excluding
python3 /tmp/tema_ms_tool.py convert src/input/interaction.rs begin_pointer_binding apply_pointer_press_keyboard_focus press_keeps_keyboard_focus keyboard_focus_root_has_xwayland_role begin_decoration_pointer_action decoration_hover_cursor_icon_names
python3 /tmp/tema_ms_tool.py convert src/wayland_objects/wl_surface.rs should_focus_new_toplevel_on_map
```

The `u32` wrappers (`handle_pointer_button`, `handle_pointer_motion_absolute`,
`handle_keyboard_key`, both `refresh_pointer_focus`) read no seat; they get
the parameter so that, after Step 3 and R3, they forward it to their `_at`
function.

Then, by hand: in `keep_or_restore_keyboard_focus` and
`focus_after_client_disconnect` (`src/input/focus.rs`), replace
`state.active_output_id()` with `state.active_output_id_for_seat(seat)`; in
`should_focus_new_toplevel_on_map`, replace `state.focused_root_surface()`
with `state.focused_root_surface_for_seat(seat)`; in `focus_after_focused_window_close`,
change the parameter `close: ClosedWindowFocus` to `close: &ClosedWindowFocus`.

The resulting signatures are listed below for reference. "(new)" marks a
signature that is not the plain R2 rule.

`src/seat.rs`:
- `handle_pointer_motion(state, dispatcher, seat, dx, dy, dx_unaccel, dy_unaccel, time, time_usec)`
  (its local `let seat = &mut state.seats.seat0;` becomes
  `let seat_state = &mut state.seats[seat];`, R2 step 3)
- `handle_pointer_button(state, dispatcher, seat, button, button_state, time)`
- `handle_pointer_scroll(state, dispatcher, seat, frame)`
- `handle_pointer_motion_absolute(state, dispatcher, seat, x, y, time)`
- `handle_keyboard_key(state, dispatcher, seat, key, key_state, time)`
- `clear_pointer_focus(state, dispatcher, seat)`
- `ensure_client_keymap(state, dispatcher, seat, focus, keymap, keys, modifiers)`
- `record_real_input(state, dispatcher, seat)`
- `update_idle_pointer_cursor(state, dispatcher, seat)`
- `refresh_pointer_focus(state, dispatcher, seat, time, send_motion)` (the
  `crate::seat` wrapper)
- `send_relative_pointer_motion(state, dispatcher, seat, dx, dy, dx_unaccel, dy_unaccel, time_usec)`
- `clamp_pointer_to_outputs(state, seat)`
- `after_pointer_warp(state, dispatcher, seat, old_pointer_pos)`
- `visible_cursor_owner_client(state, seat)` (the one in `src/seat.rs`)
- `visible_dnd_icon_owner_client(state, seat)`
- `refresh_visible_cursor_surface_outputs(state, dispatcher, seat)` (the
  one in `src/seat.rs`)
- `refresh_visible_dnd_icon_surface_outputs(state, dispatcher, seat)`
- `resend_keyboard_modifiers(state, dispatcher, seat)`
- `begin_popup_grab(state, dispatcher, seat, client_id, popup, popup_surface)`
- `request_popup_grab(state, dispatcher, seat, client_id, parent_surface, serial, popup, popup_surface)`
- the thin wrappers `set_keyboard_focus_from_surface`,
  `refresh_keyboard_focus`, `refresh_keyboard_focus_with_snapshot`,
  `refresh_scene_focus`, `focus_after_client_disconnect`,
  `refresh_active_drag_focus`, `begin_pointer_binding`,
  `begin_decoration_pointer_action` (seat after dispatcher) and
  `decoration_hover_cursor_icon_names(state, seat)`; each forwards `seat`
  to the `crate::input` function of the same name.

`src/input/focus.rs`:
- `set_keyboard_focus(state, dispatcher, seat, new_focus)`
- `set_keyboard_focus_with_snapshot(state, dispatcher, seat, new_focus, snapshot)`
- `set_keyboard_focus_from_surface(state, dispatcher, seat, new_focus)`
- `refresh_keyboard_focus(state, dispatcher, seat)`
- `refresh_keyboard_focus_with_snapshot(state, dispatcher, seat, snapshot)`
- `refresh_scene_focus(state, dispatcher, seat)`
- `refresh_pointer_focus_only(state, dispatcher, seat)`
- `focus_fullscreen_window(state, dispatcher, seat, window)`
- `restore_keyboard_focus_after_unlock(state, dispatcher, seat, saved)`
- `keep_or_restore_keyboard_focus(state, dispatcher, seat)`
- `focus_after_client_disconnect(state, dispatcher, seat)`
- `finish_released_keyboard(state, dispatcher, seat, released)`
- `focus_after_focused_window_close(state, dispatcher, seat, close: &ClosedWindowFocus)` (new: by reference)
- `mru_focus_candidate_for_workspace(state, seat, workspace_id, excluding)`
- `pointer_focus_candidate_for_workspace(state, seat, workspace_id, excluding)`
- `refresh_active_drag_focus(state, dispatcher, seat, time)`
- `maybe_dismiss_popup_grab_on_button(state, dispatcher, seat, button_state, time)`
- `refresh_pointer_focus(state, dispatcher, seat, time, send_motion)`
- `refresh_drag_focus(state, dispatcher, seat, time, send_motion)`
- `popup_keyboard_focus(state, seat)`
- `normalize_keyboard_focus(state, seat, requested_focus)`
- `normalize_keyboard_focus_with_snapshot(state, seat, requested_focus, snapshot)`
- `lock_keyboard_focus(state, seat, requested_focus)` (it reads the seat's
  focus to pick a lock surface)

`src/input/pick.rs`:
- `scene_pick_for_pointer(state, seat)`
- `surface_focus_pick_at(state, seat, pointer_pos)`
- `surface_focus_pick_at_excluding(state, seat, pointer_pos, excluded)`

`src/input/interaction.rs`:
- `begin_pointer_binding(state, dispatcher, seat, action)`
- `apply_pointer_press_keyboard_focus(state, dispatcher, seat, pointer_focus)`
- `press_keeps_keyboard_focus(state, seat, root)`
- `keyboard_focus_root_has_xwayland_role(state, seat)`
- `begin_decoration_pointer_action(state, dispatcher, seat)`
- `decoration_hover_cursor_icon_names(state, seat)`

`src/wayland_objects/wl_surface.rs`:
- `should_focus_new_toplevel_on_map(state, seat, root_surface)`; in its body,
  `state.focused_root_surface()` becomes
  `state.focused_root_surface_for_seat(seat)` (Step 5 adds it).

### Step 3: call sites (R1a, R1b, R3)

```sh
SRC=$(git ls-files -- 'src/*.rs' | grep -v '^src/protocol_generated.rs$')
# R1a: (state, dispatcher, ...) functions
perl -0777 -pi -e 's/(?<![.\w])(?<!fn )\b(handle_pointer_motion|handle_pointer_button|handle_pointer_button_at|handle_pointer_scroll|handle_pointer_motion_absolute|handle_pointer_motion_absolute_at|handle_keyboard_key|handle_keyboard_key_at|refresh_pointer_focus_at|clear_pointer_focus|ensure_client_keymap|record_real_input|update_idle_pointer_cursor|refresh_pointer_focus|send_relative_pointer_motion|after_pointer_warp|refresh_visible_dnd_icon_surface_outputs|resend_keyboard_modifiers|begin_popup_grab|request_popup_grab|set_keyboard_focus_from_surface|refresh_keyboard_focus|refresh_keyboard_focus_with_snapshot|refresh_scene_focus|focus_after_client_disconnect|refresh_active_drag_focus|begin_decoration_pointer_action|begin_pointer_binding|set_keyboard_focus|set_keyboard_focus_with_snapshot|refresh_pointer_focus_only|focus_fullscreen_window|restore_keyboard_focus_after_unlock|keep_or_restore_keyboard_focus|finish_released_keyboard|focus_after_focused_window_close|maybe_dismiss_popup_grab_on_button|refresh_drag_focus|apply_pointer_press_keyboard_focus)\(\s*([^,()]+?)\s*,\s*([^,()]+?)\s*([,)])(?!\s*(?:[\w.]*\.)?seat(?:_id)?\b|\s*crate::seats::|\s*SeatId::)/$1($2, $3, crate::seats::SeatId::SEAT0$4/g' $SRC
# R1a, seat.rs only (grab.rs has a private function with the same name)
perl -0777 -pi -e 's/(?<![.\w])(?<!fn )\b(refresh_visible_cursor_surface_outputs)\(\s*([^,()]+?)\s*,\s*([^,()]+?)\s*([,)])(?!\s*(?:[\w.]*\.)?seat(?:_id)?\b|\s*crate::seats::|\s*SeatId::)/$1($2, $3, crate::seats::SeatId::SEAT0$4/g' src/seat.rs
# R1b: (state, ...) functions
perl -0777 -pi -e 's/(?<![.\w])(?<!fn )\b(clamp_pointer_to_outputs|visible_dnd_icon_owner_client|popup_keyboard_focus|normalize_keyboard_focus|normalize_keyboard_focus_with_snapshot|mru_focus_candidate_for_workspace|pointer_focus_candidate_for_workspace|scene_pick_for_pointer|surface_focus_pick_at|surface_focus_pick_at_excluding|keyboard_focus_root_has_xwayland_role|press_keeps_keyboard_focus|decoration_hover_cursor_icon_names|should_focus_new_toplevel_on_map|lock_keyboard_focus)\(\s*([^,()]+?)\s*([,)])(?!\s*(?:[\w.]*\.)?seat(?:_id)?\b|\s*crate::seats::|\s*SeatId::)/$1($2, crate::seats::SeatId::SEAT0$3/g' $SRC
# R1b, seat.rs only
perl -0777 -pi -e 's/(?<![.\w])(?<!fn )\b(visible_cursor_owner_client)\(\s*([^,()]+?)\s*([,)])(?!\s*(?:[\w.]*\.)?seat(?:_id)?\b|\s*crate::seats::|\s*SeatId::)/$1($2, crate::seats::SeatId::SEAT0$3/g' src/seat.rs
cargo fmt
```

Then run R3 (`python3 /tmp/tema_ms_tool.py r3 $SRC`); it also turns the
`seat: crate::seats::SeatId::SEAT0` of the `ClientAction::DataDeviceDrag*`
constructions inside converted functions (for example in
`refresh_drag_focus`) into `seat`.

Dry run at `0e9c9eb` (before the timestamps plan added the `_at` functions;
Phases 1 to 3 applied): after Step 2 and Step 3,
`cargo check --tests` reported exactly one error, `E0061` in
`src/wayland_objects/xdg_activation_v1.rs` (a test calling
`set_keyboard_focus_from_surface` with `&mut client.test_dispatcher(&mut dispatcher)`
as second argument); inserting `crate::seats::SeatId::SEAT0,` as the third
argument fixed it. No borrow error appeared. If you see different errors,
fix the `E0061` ones the same way; stop and report anything else.

### Step 4: functions that act on every seat

For `gate_for_session_lock` and `quiesce_for_session_pause`: first rename
the existing function (`fn gate_for_session_lock(` becomes
`pub(crate) fn release_seat_input(`, `pub fn quiesce_for_session_pause(`
becomes `fn quiesce_seat_for_session_pause(`), run
`python3 /tmp/tema_ms_tool.py convert src/seat.rs release_seat_input quiesce_seat_for_session_pause`,
then add the two new wrappers below under the old names (keep the doc
comments). Do this before Step 3, so the recipes add the seat inside the
renamed bodies and R3 turns it into `seat`.

The resulting code in `src/seat.rs` and `src/input/focus.rs`:

```rust
/// Release stuck keys, buttons, focus, and grabs of every seat before a device pause.
pub fn gate_for_session_lock(state: &mut State, dispatcher: &mut Dispatcher) {
    for seat in state.seats.ids() {
        release_seat_input(state, dispatcher, seat);
    }
}

/// Release one seat's keys, buttons, focus and grabs. Also used by `remove_seat`.
pub(crate) fn release_seat_input(state: &mut State, dispatcher: &mut Dispatcher, seat: SeatId) {
    // the former body of gate_for_session_lock, with R2 and R3 applied
}

pub fn quiesce_for_session_pause(state: &mut State, dispatcher: &mut Dispatcher) {
    for seat in state.seats.ids() {
        quiesce_seat_for_session_pause(state, dispatcher, seat);
    }
}

fn quiesce_seat_for_session_pause(state: &mut State, dispatcher: &mut Dispatcher, seat: SeatId) {
    // the former body of quiesce_for_session_pause, with R2 and R3 applied
}
```

In those two bodies the timestamps plan already releases keys and buttons
with `handle_keyboard_key_at(.., now)` / `handle_pointer_button_at(.., now)`;
after Step 3 and R3 those calls pass `seat`. In both bodies, the line
`let keys = state.seats.seat0.keyboard.pressed_keys().to_u32s();` becomes
`let keys = state.seats[seat].keyboard.pressed_keys().to_u32s();` (R2 does
it).

`remove_popup_grab` (in `src/seat.rs`) keeps its signature. A seat is
refocused only when it held the grab on this popup, or when its keyboard
focus is on the popup's own surface (a popup can be focused by a click
without a grab). It becomes:

```rust
pub fn remove_popup_grab(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    popup: Resolved<XdgPopupId>,
    fallback_focus: Option<SurfaceFocus>,
) {
    // The popup object still exists in both callers (DestroyPopup checks
    // `popup.exists`, dismiss_popup_ids checks it too).
    let popup_surface = popup
        .try_ref(state)
        .and_then(|popup| popup.xdg_surface().try_ref(state))
        .map(|xdg_surface| xdg_surface.wl_surface());
    for seat in state.seats.ids() {
        let held_grab = state.seats[seat].popup_grab_contains_popup(popup);
        let focused_popup = popup_surface.is_some_and(|surface| {
            state.seats[seat]
                .keyboard_focus()
                .is_some_and(|focus| focus.surface == surface)
        });
        if !held_grab && !focused_popup {
            continue;
        }
        state.seats[seat].remove_popup_grab(popup);
        if let Some(focus) = popup_keyboard_focus(state, seat) {
            set_keyboard_focus(state, dispatcher, seat, Some(focus));
        } else if state.seats[seat].popup_grab.is_none() {
            let fallback = fallback_focus
                .or_else(|| state.seats[seat].pointer_focus.map(|focus| focus.target));
            set_keyboard_focus(state, dispatcher, seat, fallback);
        }
        crate::input::pointer_lock::recheck_pointer_capture(state, dispatcher);
    }
}
```

If any other existing popup test fails after this change, stop and report.
(`xdg_surface()` and `wl_surface()` are the accessors `dismiss_popup_ids`
in `src/clients.rs` already uses.) This changes one seat0 behavior on
purpose: destroying a popup that seat0 neither grabbed nor focused no longer
moves seat0's focus to the popup's parent. The existing test
`removing_last_popup_grab_restores_parent_focus` (`src/seat.rs`, around line
7601) still passes: seat0 held that grab. `recheck_pointer_capture` gets a
seat in Phase 6; its caller table there makes this call pass the loop's
`seat`.

`src/input/focus.rs`, closed-window focus:

```rust
/// The workspace window that owns the keyboard of one or more seats,
/// captured before it is unmapped.
#[derive(Clone, Debug)]
pub(crate) struct ClosedWindowFocus {
    pub closed: Resolved<WlSurfaceId>,
    pub workspace_id: crate::state::WorkspaceId,
    /// Seats whose keyboard focus root is `closed`. Never empty.
    pub seats: Vec<SeatId>,
}

pub(crate) fn focused_window_close(
    state: &State,
    surface: Resolved<WlSurfaceId>,
) -> Option<ClosedWindowFocus> {
    if state.session_lock.input_gated() {
        return None;
    }
    if !state.is_managed_window(surface) {
        return None;
    }
    let seats: Vec<SeatId> = state
        .seats
        .ids()
        .into_iter()
        .filter(|seat| {
            state.seats[*seat]
                .keyboard_focus()
                .and_then(|focus| state.root_surface_for_surface(focus.surface))
                == Some(surface)
        })
        .collect();
    if seats.is_empty() {
        return None;
    }
    let workspace_id = state.root_surface_workspace(surface)?;
    Some(ClosedWindowFocus { closed: surface, workspace_id, seats })
}

pub(crate) fn refocus_after_surface_destroy(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    closed_window: Option<ClosedWindowFocus>,
    released_keyboard: Vec<(SeatId, SurfaceFocus)>,
) {
    for seat in state.seats.ids() {
        refresh_pointer_focus_at(state, dispatcher, seat, InputTime::now(), false);
        let released = released_keyboard
            .iter()
            .find(|(released_seat, _)| *released_seat == seat)
            .map(|(_, focus)| *focus);
        match closed_window.as_ref().filter(|close| close.seats.contains(&seat)) {
            Some(close) => focus_after_focused_window_close(state, dispatcher, seat, close),
            None => {
                let keyboard_surface_gone = state.seats[seat]
                    .keyboard_focus()
                    .is_some_and(|focus| !focus.surface.exists(state));
                if released.is_some() || keyboard_surface_gone {
                    refresh_keyboard_focus(state, dispatcher, seat);
                }
            }
        }
        finish_released_keyboard(state, dispatcher, seat, released);
    }
}

/// Write pointer and keyboard leave for `surface` on every seat while its id
/// is still live, then clear those focuses. Returns the keyboard focuses
/// that were cleared, per seat.
pub(crate) fn leave_destroyed_surface_focus(
    state: &mut State,
    dispatcher: &mut ClientDispatcher,
    surface: Resolved<WlSurfaceId>,
) -> Vec<(SeatId, SurfaceFocus)> {
    let mut released = Vec::new();
    for seat in state.seats.ids() {
        if state.seats[seat]
            .pointer_focus
            .is_some_and(|focus| focus.target.surface == surface)
        {
            // Phase 6 gives this call the seat.
            crate::input::gesture::cancel_pointer_gesture(
                state,
                dispatcher,
                crate::seat::monotonic_time_msec(),
            );
            let serial = state.seats[seat].next_serial();
            let client_id = surface.client_id();
            for pointer in state.seats[seat].pointer_resources(client_id) {
                if !pointer.exists(state) {
                    continue;
                }
                state.seats[seat].record_client_serial(client_id, serial);
                let pointer = pointer.ref_mut(state);
                pointer.send_leave(serial, surface, dispatcher);
                pointer.send_frame(dispatcher);
            }
            state.seats[seat].pointer_focus = None;
            state.seats[seat].clear_pointer_enter();
        }

        let old_keyboard = state.seats[seat]
            .keyboard_focus
            .filter(|focus| focus.surface == surface);
        if let Some(old_keyboard) = old_keyboard {
            let serial = state.seats[seat].next_serial();
            let client_id = surface.client_id();
            for keyboard in state.seats[seat].keyboard_resources(client_id) {
                if !keyboard.exists(state) {
                    continue;
                }
                state.seats[seat].record_client_serial(client_id, serial);
                keyboard
                    .ref_mut(state)
                    .send_leave(serial, surface, dispatcher);
            }
            state.seats[seat].keyboard_focus = None;
            released.push((seat, old_keyboard));
        }
    }
    released
}

pub(crate) fn refocus_after_focused_window_unmap(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    close: ClosedWindowFocus,
) {
    for seat in state.seats.ids() {
        refresh_pointer_focus_at(state, dispatcher, seat, InputTime::now(), false);
    }
    for seat in close.seats.clone() {
        if state.seats.contains(seat) {
            focus_after_focused_window_close(state, dispatcher, seat, &close);
        }
    }
}
```

(`InputTime` is `crate::seat::InputTime`; `src/input/focus.rs` already
imports it after the timestamps plan. The private `monotonic_time_msec` of
that file no longer exists.)

`focus_after_focused_window_close` takes `close: &ClosedWindowFocus`; its
body reads `close.closed` and `close.workspace_id` unchanged.

The `ClosedWindowFocus` code above, the `delete_self` change of Step 6 and
the test edits of Step 7 were dry-run at `0e9c9eb`: they compile, and
`remember_closed_window_focus(close)` in `xdg_surface.rs` needed no
`.clone()`.

`validate_activation_serial` keeps its signature; its body becomes:

```rust
let Some(seat_id) = crate::seats::seat_of_wl_seat(state, seat) else {
    return false;
};
client.object_is(seat.wayland_id(), state)
    && seat.client_id() == client.client_id()
    && surface.client_id() == client.client_id()
    && state.seats[seat_id].validate_implicit_grab_serial(client.client_id(), surface, serial)
```

`focus_fullscreen_window(state, dispatcher, seat, window)`: after the
`popup_grab_client()` check, add (seat0 keeps today's behavior):

```rust
if seat != SeatId::SEAT0 {
    if let Some(focused_root) = state.focused_root_surface_for_seat(seat) {
        if state.root_surface_workspace(focused_root) != Some(workspace_id) {
            return;
        }
    }
}
```
and `state.focused_root_surface() == Some(root)` becomes
`state.focused_root_surface_for_seat(seat) == Some(root)`.
`FocusFullscreenWindow::execute` calls it for every seat (R5).
`RefreshLockFocus::execute` calls `refresh_scene_focus` for every seat (R5).

`normalize_keyboard_focus_with_snapshot(state, seat, ...)`: first statement
`if state.seats[seat].retiring { return None; }`.
`refresh_pointer_focus_at` in `src/input/focus.rs` (the timestamps plan
moved the body there; `refresh_pointer_focus` is only its `u32` wrapper):
first statement `if state.seats[seat].retiring { return; }`.

Xwayland follows seat0. In `set_keyboard_focus_with_snapshot` and in
`finish_released_keyboard`, wrap
`dispatcher.dispatch(crate::xwayland::XwaylandAction::KeyboardFocus);` in
`if seat == SeatId::SEAT0 { ... }`.

### Step 5: State focus queries

`src/state.rs`, replace `focused_root_surface`, `focused_window` and
`active_output_id` with:

```rust
pub fn focused_root_surface_for_seat(&self, seat: SeatId) -> Option<Resolved<WlSurfaceId>> {
    let focus = self.seats.get(seat)?.keyboard_focus()?;
    focus.exists(self).then_some(())?;
    self.root_surface_for_surface(focus.surface)
}

/// seat0's focused root: borders, opacity and IPC default to seat0.
pub fn focused_root_surface(&self) -> Option<Resolved<WlSurfaceId>> {
    self.focused_root_surface_for_seat(SeatId::SEAT0)
}

pub fn focused_window_for_seat(&self, seat: SeatId) -> Option<WindowId> {
    self.window_for_root(self.focused_root_surface_for_seat(seat)?)
}

pub fn focused_window(&self) -> Option<WindowId> {
    self.focused_window_for_seat(SeatId::SEAT0)
}

/// xdg `activated`: any live seat's keyboard focus is on `window`.
pub fn window_focused_by_any_seat(&self, window: WindowId) -> bool {
    self.seats
        .iter()
        .any(|(seat, _)| self.focused_window_for_seat(seat) == Some(window))
}

/// The output under `seat`'s pointer, else under its keyboard focus, else the stored fallback.
pub fn active_output_id_for_seat(&self, seat: SeatId) -> Option<OutputId> {
    // the former body of active_output_id, with `self.seats.seat0`
    // replaced by `self.seats[seat]`
}

pub fn active_output_id(&self) -> Option<OutputId> {
    self.active_output_id_for_seat(SeatId::SEAT0)
}
```

Add `use crate::seats::SeatId;` to `src/state.rs`.

Urgency follows the seat that focused the window:
`pub fn clear_urgency_for_focused_window(&mut self)` becomes
`clear_urgency_for_focused_window(&mut self, seat: SeatId)` with
`let window = self.focused_window_for_seat(seat)?;`; its caller at the end of
`set_keyboard_focus_with_snapshot` passes `seat`. The private
`clear_focused_window_urgency_on(&mut self, workspace_id)` clears every
seat's focused window on that workspace:
```rust
fn clear_focused_window_urgency_on(&mut self, workspace_id: WorkspaceId) {
    let windows: Vec<WindowId> = self
        .seats
        .ids()
        .into_iter()
        .filter_map(|seat| self.focused_window_for_seat(seat))
        .collect();
    for window in windows {
        let on_workspace = self
            .managed_window_state(window)
            .is_some_and(|managed| managed.workspace_id == workspace_id);
        if on_workspace {
            let _ = self.set_window_urgent(window, false);
        }
    }
}
```

`src/clients.rs` `reconfigure_mapped_toplevel`: `let activated = state.focused_window() == Some(window);`
becomes `let activated = state.window_focused_by_any_seat(window);`.

`src/capture.rs`:

```rust
pub(crate) fn sync_activated_from_keyboard_focus(state: &mut State, dispatcher: &mut Dispatcher) {
    let active = keyboard_activated_toplevels(state);
    apply_activated(state, dispatcher, &active);
}

fn apply_activated(state: &mut State, dispatcher: &mut Dispatcher, active: &[ToplevelKey]) {
    // body unchanged except: `let activated = Some(*key) == active;`
    // becomes `let activated = active.contains(key);`
}

/// Toplevels any live seat's keyboard focus is on.
fn keyboard_activated_toplevels(state: &State) -> Vec<ToplevelKey> {
    state
        .seats
        .ids()
        .into_iter()
        .filter_map(|seat| {
            let focus = state.seats[seat].keyboard_focus()?;
            let root = state.root_surface_for_surface(focus.surface).unwrap_or(focus.surface);
            let window = state.window_for_root(root)?;
            state.capture.by_window.get(&window).copied()
        })
        .collect()
}
```
Remove `keyboard_activated_toplevel`. The two test calls in `src/capture.rs`
(around line 5697) change: `apply_activated(&mut state, &mut dispatcher, Some(key))`
becomes `apply_activated(&mut state, &mut dispatcher, &[key])`, and
`apply_activated(&mut state, &mut dispatcher, None)` becomes
`apply_activated(&mut state, &mut dispatcher, &[])`.

### Step 6: production callers outside the converted set

After Step 3 these callers hold `crate::seats::SeatId::SEAT0`. Edit them as
the table says ("all seats" means R5). Callers not listed keep `SEAT0` for a
later phase (that phase's table lists them).

| Caller (file, function) | Callee | Change |
|---|---|---|
| `src/clients.rs` `process` (client disconnect loop, Phase 3) | `focus_after_client_disconnect` | pass the loop's `seat` |
| `src/dbus.rs` `dispatch_session_active` | `refresh_scene_focus` | all seats |
| `src/wayland_objects/ext_workspace_manager_v1.rs` `publish_workspace_state_changed` | `refresh_pointer_focus_only`, `keep_or_restore_keyboard_focus` | all seats (one loop calling both, in that order) |
| `src/wayland_objects/zwlr_layer_surface_v1.rs` `apply_commit` (2 sites) | `refresh_keyboard_focus_with_snapshot` | all seats; `LayerLayoutObjectSnapshot` is `Copy`, so build `layout_snapshot` once before the loop as today and pass `Some(layout_snapshot)` in every iteration |
| `src/wayland_objects/zwlr_layer_surface_v1.rs` `destroy_impl`, `apply_layout`, `on_client_disconnect` | `keep_or_restore_keyboard_focus` | all seats |
| `src/wayland_objects/xdg_surface.rs` `on` (2 sites, set/unset fullscreen) | `refresh_pointer_focus_only` | all seats |
| `src/wayland_objects/zwlr_foreign_toplevel_handle_v1.rs` `fullscreen` | `refresh_pointer_focus_only` | all seats |
| `src/output_management.rs` `publish_output_changes`, `publish_layout_after_disable` | `clamp_pointer_to_outputs` | `for seat in state.seats.ids() { crate::seat::clamp_pointer_to_outputs(state, seat); }` |
| `src/wayland_objects/wl_surface.rs` `PostWlSurface::execute`, `FocusNewToplevel` | `should_focus_new_toplevel_on_map`, `set_keyboard_focus_from_surface` | `for seat in state.seats.ids() { if should_focus_new_toplevel_on_map(state, seat, root_surface) { set_keyboard_focus_from_surface(state, dispatcher, seat, Some(SurfaceFocus::new(root_surface))); } }` |
| `src/wayland_objects/wl_surface.rs` `PostWlSurface::ClearFocusAfterDestroy` | field type | `released_keyboard: Vec<(crate::seats::SeatId, crate::input::SurfaceFocus)>` |
| `src/wayland_objects/wl_surface.rs` `delete_self` | `focused_window_close` | see below |
| `src/xwayland/xwm/focus.rs`, `src/xwayland/xwm/window.rs` (all calls) | `set_keyboard_focus`, `focus_after_client_disconnect` | keep `SEAT0` (Xwayland follows seat0) |
| `src/libinput.rs`, `src/wayland_objects/zwlr_virtual_pointer_v1.rs`, `src/wayland_objects/zwp_virtual_keyboard_v1.rs` | input entry points | keep `SEAT0` (Phases 7, 9, 11) |
| `src/config.rs`, `src/wayland_objects/xdg_activation_v1.rs`, `zwlr_foreign_toplevel_handle_v1.rs` `activate`, `ext_session_lock_v1.rs` | focus setters | keep `SEAT0` (config: Phase 9a; activation, foreign toplevel, lock: Phase 9b) |

`delete_self` in `src/wayland_objects/wl_surface.rs` (line 4365): the
`closed_window` computation becomes

```rust
let closed_window = if let Some(mut close) = remembered {
    // This surface is grabbed and `destroy_window` already dropped the
    // managed window, so keep only seats whose focus is still this surface.
    close.seats.retain(|seat| {
        state
            .seats
            .get(*seat)
            .and_then(|seat_state| seat_state.keyboard_focus())
            .is_some_and(|focus| focus.surface == object)
    });
    (!close.seats.is_empty()).then_some(close)
} else {
    crate::input::focus::focused_window_close(state, object)
};
```

The value `focused_window_close` stored by `src/wayland_objects/xdg_surface.rs`
(`remember_closed_window_focus`) is no longer `Copy`; add `.clone()` where
the compiler asks.

### Step 7: tests to adapt

- `src/input/focus.rs` tests: `close_of` builds
  `ClosedWindowFocus { closed: windows.closing, workspace_id: windows.workspace_id, seats: vec![crate::seats::SeatId::SEAT0] }`;
  every `refocus_after_surface_destroy(..., None)` passes `Vec::new()` as the
  last argument.
- Any other test that builds a `ClosedWindowFocus` or matches
  `released_keyboard` gets the same two edits.

### Step 8: new tests

In `src/input/focus.rs` `mod tests` (use `three_windows`, `place_window`,
`state_for_tests`):

- `each_seat_keeps_its_own_keyboard_focus`: `let seat1 = state.seats.insert_test_seat("seat1");`
  focus `windows.older` on seat0 and `windows.closing` on seat1 with
  `set_keyboard_focus`; assert both seats' `keyboard_focus()` surfaces, and
  `state.focused_window()` is the window of `older`.
- `activated_follows_any_seat`: same setup; assert
  `state.window_focused_by_any_seat(window_of(older))`,
  `state.window_focused_by_any_seat(window_of(closing))`, and not for
  `under_pointer`.
- `closing_a_window_refocuses_every_seat_that_held_it`: on seat0 focus
  `closing`; on seat1 focus `older`, then `closing` (so `older` is in
  seat1's history). Set `state.seats.seat0.pointer_pos = (50.0, 10.0)` and
  `state.seats[seat1].pointer_pos = (90.0, 90.0)`. Build the close with
  `focused_window_close(&state, windows.closing).unwrap()` and assert its
  `seats` is `vec![SeatId::SEAT0, seat1]`. Call
  `refocus_after_focused_window_unmap(&mut state, &mut dispatcher, close)`.
  Assert seat0 focuses `under_pointer` (window under its pointer) and seat1
  focuses `older` (its history; its pointer misses every window).
- `only_seat0_focus_reaches_xwayland`: with a fresh `Dispatcher::default()`,
  `set_keyboard_focus` on seat1 queues no `XwaylandAction::KeyboardFocus`,
  and on seat0 queues one. Count with
  `dispatcher.test_count_queued_action::<crate::xwayland::XwaylandAction>(|action| matches!(action, crate::xwayland::XwaylandAction::KeyboardFocus))`
  (same helper as `workspace_state_changed` at the end of this test
  module).

In `src/seat.rs` `mod xdg_seat_tests`:
- `keys_on_one_seat_do_not_change_the_other_seats_modifiers`: press key 42
  (left shift) with `handle_keyboard_key(&mut state, &mut d, seat1, 42, 1, 1)`;
  assert `state.seats[seat1].keyboard.modifiers().mods_depressed != 0` and
  `state.seats.seat0.keyboard.modifiers().mods_depressed == 0`.
- `pointer_motion_moves_only_its_seat`: insert an output with the helper the
  existing motion tests use; `handle_pointer_motion(.., seat1, 10.0, 5.0, ..)`;
  assert seat1 moved by (10, 5) and seat0 did not.

**Done when** (first run `SRC=$(git ls-files -- 'src/*.rs' | grep -v '^src/protocol_generated.rs$')` and `cargo fmt`): build (no new warnings) and tests pass; `rg -n -A6 'fn (set_keyboard_focus|handle_keyboard_key|handle_keyboard_key_at|refresh_pointer_focus|refresh_pointer_focus_at)\(' src`
shows a `seat: crate::seats::SeatId` (or `seat: SeatId`) parameter in each
signature (rustfmt puts one parameter per line, hence `-A6`).

**Commit:**
```
Make pointer and keyboard focus per seat

Input entry points, pointer focus, keyboard focus, focus restore, popup
grab focus and picking take a SeatId. Global events refresh every seat.
A window is activated while any seat focuses it; borders and IPC keep
following seat0, and only seat0's focus reaches Xwayland.
```

---
> Coordinator note, added during execution: `dispatch_modifiers` (two private copies, in `src/seat.rs` and `src/input/focus.rs`) was missing from Phase 4. It now takes `seat` after `dispatcher`, applied in its own commit after Phase 4.

## Phase 5: grabs and drags per seat

**Goal:** interactive move/resize (pointer bindings, decorations,
`xdg_toplevel.move/resize`), tiled drags, popup grabs requested by
`xdg_popup.grab`, drag-and-drop and `xdg_toplevel_drag_v1` run on one seat.
Queries that only ask "is anything dragging/resizing this window" look at
every seat.

Files: `src/seats.rs`, `src/seat.rs`, `src/input/grab.rs`,
`src/input/toplevel_drag.rs`, `src/input/interaction.rs`,
`src/input/focus.rs`, `src/state.rs`, `src/tiling.rs`, `src/clients.rs`,
`src/libinput.rs`, `src/wayland_objects/{wl_data_device.rs,
wl_data_device_manager.rs, wl_data_offer.rs, wl_data_source.rs, wl_surface.rs,
xdg_surface.rs, xdg_popup.rs, xdg_toplevel_drag_v1.rs}`, tests touched by the
recipes.

### Step 1: lookups by object (`src/seats.rs`)

```rust
use crate::{
    clients::ClientId,
    protocol_generated::{WlDataOfferId, XdgToplevelDragV1Id},
    state::ObjectId,
};

/// Seat whose active drag uses the data source with this object id.
pub(crate) fn seat_with_drag_source(state: &State, source: ObjectId) -> Option<SeatId> {
    state.seats.ids().into_iter().find(|seat| {
        state.seats[*seat]
            .active_drag()
            .is_some_and(|drag| drag.source.object_id() == Some(source))
    })
}

/// Seat whose active drag registered `offer` for `client_id`.
pub(crate) fn seat_with_drag_offer(
    state: &State,
    client_id: ClientId,
    offer: Resolved<WlDataOfferId>,
) -> Option<SeatId> {
    state
        .seats
        .ids()
        .into_iter()
        .find(|seat| state.seats[*seat].active_drag_contains_offer(client_id, offer))
}

/// Seat whose toplevel drag is `drag`.
pub(crate) fn seat_with_toplevel_drag(
    state: &State,
    drag: Resolved<XdgToplevelDragV1Id>,
) -> Option<SeatId> {
    state.seats.ids().into_iter().find(|seat| {
        state.seats[*seat]
            .toplevel_drag
            .as_ref()
            .is_some_and(|session| session.drag == drag)
    })
}
```

(`ObjectId` is `crate::state::ObjectId`, the type `DragSource::object_id`
returns.)

### Step 2: data device knows its seat

`src/wayland_objects/wl_data_device.rs`: add `seat: SeatId` to
`WlDataDevice`, set to `SeatId::SEAT0` in `new`, plus
`pub(crate) fn on_seat(mut self, seat: SeatId) -> Self` and
`pub(crate) fn seat(&self) -> SeatId` exactly like `WlPointer` (Phase 3).
`src/wayland_objects/wl_data_device_manager.rs` `GetDataDevice`:
```rust
let resolved_seat = client.resolve_or_disconnect(seat, state, dispatcher)?;
let seat_id = crate::seats::seat_of_wl_seat(state, resolved_seat);
let device = WlDataDevice::new(WlDataDeviceId::from(id), seat, self.version)
    .on_seat(seat_id.unwrap_or(SeatId::SEAT0));
```
and register the device only when `seat_id` is `Some` (on
`state.seats[seat_id]`); a device for a dead seat stays inert. Keep the
existing initial-selection code but run it only when `seat_id` is `Some`,
with `state.seats[seat_id]` in place of `state.seats.seat0`. (The same
manager change for primary selection and data control is Phase 8.)

### Step 3: convert (R2)

```sh
python3 /tmp/tema_ms_tool.py convert src/seat.rs finish_active_drag cancel_active_drag complete_drag_drop apply_pointer_interactive_grab finish_pointer_interactive_grab abort_pointer_interactive_grab recover_pointer_after_interactive_grab_loss request_toplevel_move request_toplevel_resize
python3 /tmp/tema_ms_tool.py convert src/input/grab.rs apply_interaction_intent apply_pointer_interactive_grab finish_pointer_interactive_grab abort_pointer_interactive_grab settle_pointer_interactive_grab tiled_drag_settle place_dragged_window recover_pointer_after_interactive_grab_loss anchored_grab_target prepare_window_for_pointer_grab start_window_grab tiled_drag_session_new start_tiled_drag tiled_drag_pickup tiled_drag_motion move_grabbed_root start_interactive_move start_interactive_resize start_interactive_split_resize start_interactive_tiled_resize clear_pointer_focus_for_compositor_grab update_visible_cursor_for_grab_change begin_compositor_pointer_grab end_compositor_pointer_grab visible_cursor_owner_client refresh_visible_cursor_surface_outputs
python3 /tmp/tema_ms_tool.py convert src/input/toplevel_drag.rs begin attach pickup_tiled follow_source_window forget_attached end motion dragged_root
python3 /tmp/tema_ms_tool.py convert src/input/interaction.rs request_toplevel_move request_toplevel_resize
python3 /tmp/tema_ms_tool.py convert src/clients.rs create_data_offer_for_device
```

(`create_data_offer_for_device` reads the seat's active drag to copy the
chosen action into a new drag offer.)

The resulting signatures, for reference:

`src/seat.rs`: `finish_active_drag(state, dispatcher, seat)`,
`cancel_active_drag(state, dispatcher, seat, source)`,
`complete_drag_drop(state, dispatcher, seat)`, and the wrappers
`apply_pointer_interactive_grab(state, dispatcher, seat)`,
`finish_pointer_interactive_grab(state, dispatcher, seat, time)`,
`abort_pointer_interactive_grab(state, dispatcher, seat, time)`,
`recover_pointer_after_interactive_grab_loss(state, dispatcher, seat, time)`.
Inside them, `ClientAction::DataDeviceDragLeave { seat: crate::seats::SeatId::SEAT0 }`
and `DataDeviceDragDrop { .. }` constructions use `seat`.

`src/input/grab.rs` (every function in the file that reads
`state.seats.seat0` or calls one of the functions listed here):
`apply_interaction_intent(state, dispatcher, seat, intent, options)`,
`apply_pointer_interactive_grab`, `finish_pointer_interactive_grab`,
`abort_pointer_interactive_grab`, `settle_pointer_interactive_grab`,
`tiled_drag_settle(state, dispatcher, seat, session, origin, end)`,
`place_dragged_window(state, seat, surface)`,
`recover_pointer_after_interactive_grab_loss`,
`anchored_grab_target`, `prepare_window_for_pointer_grab`,
`start_window_grab`, `tiled_drag_session_new(state, seat, ...)`,
`start_tiled_drag`, `tiled_drag_pickup`, `tiled_drag_motion`,
`move_grabbed_root`, `start_interactive_move`, `start_interactive_resize`,
`start_interactive_split_resize`, `start_interactive_tiled_resize`,
`clear_pointer_focus_for_compositor_grab`,
`update_visible_cursor_for_grab_change(state, dispatcher, seat, update)` (its
`update(&mut state.seats.seat0)` becomes `update(&mut state.seats[seat])`),
`begin_compositor_pointer_grab`, `end_compositor_pointer_grab`,
`visible_cursor_owner_client(state, seat)` and
`refresh_visible_cursor_surface_outputs(state, dispatcher, seat)` (the
private ones in this file).
Not converted: `place_grabbed_root`, `note_root_position`,
`restore_tiled_drag_origin`, the pure helpers.

`src/input/toplevel_drag.rs`: `begin(state, dispatcher, seat, source, origin)`,
`attach(state, dispatcher, seat, toplevel, offset)`,
`pickup_tiled(state, dispatcher, seat, window, root)`,
`follow_source_window(state, dispatcher, seat, window, source_floating)`
(its `state.active_output_id()` becomes
`state.active_output_id_for_seat(seat)`),
`forget_attached(state, seat)`, `end(state, dispatcher, seat, how)`,
`motion(state, dispatcher, seat)`, `dragged_root(state, seat)`.

`src/input/interaction.rs`:
`request_toplevel_move(state, dispatcher, seat, client_id, ...)`,
`request_toplevel_resize(state, dispatcher, seat, client_id, ...)`; at the
top of each add `if !state.seats.contains(seat) { return false; }`.
The `crate::seat` wrappers of the same names (if any) get the same
parameter.

### Step 4: functions that look at every seat

Rewrite these bodies; signatures stay:

```rust
// src/input/grab.rs
pub(crate) fn tiled_drag_tracks_surface(state: &State, surface: Resolved<WlSurfaceId>) -> bool {
    state.seats.ids().into_iter().any(|seat| {
        // the former body with `state.seats.seat0` replaced by `state.seats[seat]`,
        // as a closure returning bool
    })
}
```

`tiled_resize_active_root_surfaces` stays unchanged: it reads no seat, it
only calls `crate::tiling::active_split_resize_windows`, which the
`src/tiling.rs` item below makes cover every seat.

`src/input/toplevel_drag.rs`:
- `tracks_root(state, root)`: true when any seat's toplevel drag tracks it
  (former body inside `state.seats.ids().into_iter().any(|seat| ...)`).
- `on_mapped(state, dispatcher, root)`: find
  `let Some(seat) = state.seats.ids().into_iter().find(|seat| tracks_root_on(state, *seat, root)) else { return };`
  and run the former body with `seat`. Add the private helper
  `fn tracks_root_on(state: &State, seat: SeatId, root: Resolved<WlSurfaceId>) -> bool`
  (the former `tracks_root` body for one seat), and make `tracks_root` call it
  for every seat.
- `detach(state, dispatcher, root)`, `clear_attached_for_drag(state, drag)`,
  `clear_attached_toplevel(state, toplevel, client_id)`: loop
  `for seat in state.seats.ids() { ... }` around the former body; a `return`
  that meant "nothing to do" becomes `continue`. These functions have no
  `seat` parameter, so `r3` does not touch them: inside each loop replace, by
  hand, every `state.seats.seat0` with `state.seats[seat]` **and** every
  `crate::seats::SeatId::SEAT0` the recipes inserted (for example in
  `tiled_drag_settle(.., crate::seats::SeatId::SEAT0, ..)` in `detach`) with
  `seat`. The same applies to `tiled_drag_tracks_surface` above.

`src/state.rs`:
- `clear_resize_anchor_if_idle`: `if self.seats.seat0.resize_grab_window() == Some(window)`
  becomes `if self.seats.ids().into_iter().any(|seat| self.seats[seat].resize_grab_window() == Some(window))`.
- The animation pump (around line 3564): the `finished_snap` computation
  reads seat0's set only. Replace it and the removal loop with:
  ```rust
  let finished_snap = self
      .seats
      .iter()
      .flat_map(|(_, seat)| seat.tiled_resize_snap_windows.iter().copied())
      .filter(|window| {
          self.window_root_surface(*window)
              .is_none_or(|surface| advanced_surfaces.contains(&surface))
      })
      .collect::<Vec<_>>();
  for window in finished_snap {
      for seat in self.seats.ids() {
          self.seats[seat].tiled_resize_snap_windows.remove(&window);
      }
  }
  ```

`src/tiling.rs`:
- `tiled_resize_snap_windows`: union over seats:
  ```rust
  let mut windows = BTreeSet::new();
  for seat in state.seats.ids() {
      windows.extend(state.seats[seat].tiled_resize_snap_windows.iter().copied());
  }
  windows.extend(active_split_resize_windows(state));
  windows
  ```
- `active_split_resize_windows`: union of the former result over every seat
  whose `active_tiled_resize()` is `Some`.

`src/clients.rs` `flush_deferred_resize_configure`: the
`if let Some(ActiveGrab::Resize { .. }) = state.seats.seat0.pointer_interactive_grab`
becomes a loop over `state.seats.ids()` that takes the first seat whose
`pointer_interactive_grab` is that `Resize` with `grab_window == window`;
the body inside is unchanged.

`src/wayland_objects/wl_surface.rs` `PostWlSurface::CancelTiledDrag`: for
every seat whose `pointer_interactive_grab` is `MoveTiled(session)` with
`session.root_surface == root`, call
`crate::input::abort_pointer_interactive_grab(state, dispatcher, seat, 0)`.

### Step 5: call sites

```sh
SRC=$(git ls-files -- 'src/*.rs' | grep -v '^src/protocol_generated.rs$')
perl -0777 -pi -e 's/(?<![.\w])(?<!fn )\b(finish_active_drag|cancel_active_drag|complete_drag_drop|apply_pointer_interactive_grab|finish_pointer_interactive_grab|abort_pointer_interactive_grab|recover_pointer_after_interactive_grab_loss|apply_interaction_intent|settle_pointer_interactive_grab|tiled_drag_settle|anchored_grab_target|prepare_window_for_pointer_grab|start_window_grab|start_tiled_drag|tiled_drag_pickup|tiled_drag_motion|move_grabbed_root|start_interactive_move|start_interactive_resize|start_interactive_split_resize|start_interactive_tiled_resize|clear_pointer_focus_for_compositor_grab|update_visible_cursor_for_grab_change|begin_compositor_pointer_grab|end_compositor_pointer_grab|request_toplevel_move|request_toplevel_resize|pickup_tiled|follow_source_window)\(\s*([^,()]+?)\s*,\s*([^,()]+?)\s*([,)])(?!\s*(?:[\w.]*\.)?seat(?:_id)?\b|\s*crate::seats::|\s*SeatId::)/$1($2, $3, crate::seats::SeatId::SEAT0$4/g' $SRC
perl -0777 -pi -e 's/(?<![.\w])(?<!fn )\b(place_dragged_window|tiled_drag_session_new|forget_attached|dragged_root)\(\s*([^,()]+?)\s*([,)])(?!\s*(?:[\w.]*\.)?seat(?:_id)?\b|\s*crate::seats::|\s*SeatId::)/$1($2, crate::seats::SeatId::SEAT0$3/g' $SRC
# grab.rs private names that also exist in seat.rs: grab.rs only
perl -0777 -pi -e 's/(?<![.\w])(?<!fn )\b(refresh_visible_cursor_surface_outputs)\(\s*([^,()]+?)\s*,\s*([^,()]+?)\s*([,)])(?!\s*(?:[\w.]*\.)?seat(?:_id)?\b|\s*crate::seats::|\s*SeatId::)/$1($2, $3, crate::seats::SeatId::SEAT0$4/g' src/input/grab.rs
perl -0777 -pi -e 's/(?<![.\w])(?<!fn )\b(visible_cursor_owner_client)\(\s*([^,()]+?)\s*([,)])(?!\s*(?:[\w.]*\.)?seat(?:_id)?\b|\s*crate::seats::|\s*SeatId::)/$1($2, crate::seats::SeatId::SEAT0$3/g' src/input/grab.rs
# toplevel_drag's generic names: only qualified calls, everywhere
perl -0777 -pi -e 's/\btoplevel_drag::(begin|attach|end|motion)\(\s*([^,()]+?)\s*,\s*([^,()]+?)\s*([,)])(?!\s*(?:[\w.]*\.)?seat(?:_id)?\b|\s*crate::seats::|\s*SeatId::)/toplevel_drag::$1($2, $3, crate::seats::SeatId::SEAT0$4/g' $SRC
cargo fmt
```

Inside `src/input/toplevel_drag.rs` itself, calls to `attach(`, `end(`,
`motion(` are unqualified: add `seat` by hand (the build reports them as
`E0061`). Then apply R3 (`python3 /tmp/tema_ms_tool.py r3 $SRC`).

Dry run at `0e9c9eb` (Phases 1 to 4 applied, re-run after the review
fixes): after Step 3 and the commands above, `cargo check --tests` reported
exactly two errors, both listed in this phase: the unqualified
`attach(state, dispatcher, toplevel, offset)` in `toplevel_drag::begin`, and
the method call `self.create_data_offer_for_device(...)` in
`handle_data_device_drag_enter` (add `seat` by hand). No borrow error
appeared. Running the R1a/R1b commands of Phases 4 to 6 a second time
changed nothing (the recipes are idempotent).

Production callers outside the converted set:

| Caller | Callee | Change |
|---|---|---|
| `src/clients.rs` `process` (disconnect loop) | `recover_pointer_after_interactive_grab_loss`, `cancel_active_drag` | the loop's `seat` |
| `src/libinput.rs` `process`, `Stop` | `abort_pointer_interactive_grab`, `toplevel_drag::end` | all seats (R5) |
| `src/wayland_objects/wl_data_device.rs` `start_drag` | every seat call | `let seat = data_device.seat(); if !state.seats.contains(seat) { return Ok(()); }` at the top, then `state.seats.seat0` -> `state.seats[seat]` in the function, and `seat` for `cancel_active_drag`, `release_pointer_capture` (still seat-less until Phase 6), `toplevel_drag::begin`, `refresh_active_drag_focus` |
| `src/wayland_objects/wl_data_offer.rs` `before_destroy` | drag calls | `let Some(seat) = crate::seats::seat_with_drag_offer(state, owner_client_id, offer) else { return; };` before the first seat use; then `state.seats[seat]`, `finish_active_drag(.., seat)`, `cancel_active_drag(.., seat, None)` |
| `src/wayland_objects/wl_data_offer.rs` `is_active_drag_offer` | seat query | `self.role == DataOfferRole::Drag && crate::seats::seat_with_drag_offer(state, client_id, offer).is_some()` |
| `src/wayland_objects/wl_data_offer.rs` `on` (accept, set_actions, finish, the `active_drag_offer_ids` loop) | seat reads | at each site, `let Some(seat) = client.resolve(self.id, state).and_then(\|offer\| crate::seats::seat_with_drag_offer(state, client.client_id(), offer)) else { <the branch's existing "inactive offer" path, usually log_ignored and return> };` then `state.seats[seat]`. If a site has no inactive path, stop and report. |
| `src/wayland_objects/wl_data_source.rs` `clear_selection_source` | drag part | `if let Some(seat) = crate::seats::seat_with_drag_source(state, source.object_id()) { seat::cancel_active_drag(state, dispatcher, seat, Some(source)); }` (the selection part is Phase 8) |
| `src/wayland_objects/xdg_surface.rs` `Move` | `request_toplevel_move` | `let seat = client.resolve_or_disconnect(seat, state, dispatcher)?; let Some(seat) = crate::seats::seat_of_wl_seat(state, seat) else { return Ok(()); };` and pass `seat` |
| `src/wayland_objects/xdg_surface.rs` `Resize` | `PostXdgToplevel::RequestResize` | same lookup; add the field `seat: crate::seats::SeatId` to `RequestResize` and pass it to `request_toplevel_resize` in its `execute` |
| `src/wayland_objects/xdg_popup.rs` `Grab` | `PostXdgPopup::RequestPopupGrab` | see the code below the table |
| `src/wayland_objects/xdg_toplevel_drag_v1.rs` `on` (`Attach`, phase `Active`) | `toplevel_drag::attach` | `if let Some(seat) = crate::seats::seat_with_toplevel_drag(state, self.resolved()) { crate::input::toplevel_drag::attach(state, dispatcher, seat, toplevel, offset); }` |
| `src/wayland_objects/xdg_toplevel_drag_v1.rs` `current_attachment` | seat read | look the session up on `crate::seats::seat_with_toplevel_drag(state, self.resolved())` instead of `state.seats.seat0` |
| `src/input/focus.rs` `refresh_drag_focus` | `dragged_root` | `seat` (R3) |
| `src/clients.rs` `handle_data_device_drag_enter` | `self.create_data_offer_for_device(state, dispatcher, ...)` (a method call, so the recipes skip it) | add `seat` as third argument by hand (Step 3 converted the method) |

For the `xdg_popup` row: in `Grab`, the line
`let _seat = client.resolve_or_disconnect(seat, state, dispatcher)?;` becomes

```rust
let seat = client.resolve_or_disconnect(seat, state, dispatcher)?;
// Keep a removed seat's id: request_popup_grab rejects it (failure path).
let seat = seat.try_ref(state).map(|seat| seat.seat()).unwrap_or(SeatId::TOMBSTONE);
```

Add the field `seat: crate::seats::SeatId` to `PostXdgPopup::RequestPopupGrab`,
set it in `Grab`, and pass it to `crate::seat::request_popup_grab` in
`execute`. In `request_popup_grab`, add as the first check
`if !state.seats.contains(seat) { return false; }`, so a grab on a dead seat
takes the existing failure path.

### Tests

`src/seat.rs` `mod xdg_seat_tests` (reuse the helpers of the existing
interactive move and drag tests in that module, for example the ones that
call `handle_pointer_button(.., 0x110, 1, ..)` on a decoration):
- `an_interactive_move_on_one_seat_ignores_the_other_seats_pointer`: start a
  move on seat1 (press the binding modifier+button on seat1, or call
  `request_toplevel_move` with `seat1` and a serial from
  `state.seats[seat1].test_arm_drag_serial(focus)`); move seat0's pointer;
  assert the window did not move; move seat1's pointer; assert it moved.
- `a_drag_on_seat1_does_not_end_on_seat0_release`: arm a drag on seat1 the
  way the existing drag tests do (with `seat1`); release button `0x110` on
  seat0; assert `state.seats[seat1].active_drag().is_some()`.

`src/input/toplevel_drag.rs` or `xdg_toplevel_drag_v1.rs` tests: the
existing tests keep passing on seat0.

**Done when** (first run `SRC=$(git ls-files -- 'src/*.rs' | grep -v '^src/protocol_generated.rs$')` and `cargo fmt`): build and tests pass; `rg -n 'state\.seats\.seat0' src/input/grab.rs src/input/toplevel_drag.rs`
and `rg -n 'SeatId::SEAT0' src/input/grab.rs src/input/toplevel_drag.rs`
print only test code.

**Commit:**
```
Run grabs and drags on the seat that started them

Interactive move and resize, tiled drags, popup grabs, drag-and-drop
and xdg toplevel drags take a SeatId. xdg_toplevel.move/resize and
xdg_popup.grab use their wl_seat argument; data devices know their seat.
Queries about a window being dragged or resized look at every seat.
```

---
## Phase 6: pointer constraints, relative pointer, gestures, warp, cursor shape

**Goal:** pointer lock/confine, relative motion, pointer gestures (client and
compositor swipes), `wp_pointer_warp_v1`, `wp_cursor_shape_device_v1` and
`wl_pointer.set_cursor` act on the seat of the `wl_pointer` involved.

Files: `src/input/{pointer_lock.rs, pointer_confine.rs, pointer_warp.rs,
gesture.rs, focus.rs, grab.rs}`, `src/seat.rs`, `src/libinput.rs`,
`src/config.rs`, `src/wayland_objects/{zwp_pointer_constraints_v1.rs,
zwp_locked_pointer_v1.rs, zwp_confined_pointer_v1.rs,
zwp_relative_pointer_manager_v1.rs, zwp_relative_pointer_v1.rs,
zwp_pointer_gestures_v1.rs, zwp_pointer_gesture_swipe_v1.rs,
zwp_pointer_gesture_pinch_v1.rs, zwp_pointer_gesture_hold_v1.rs,
wp_pointer_warp_v1.rs, wp_cursor_shape_device_v1.rs, wl_surface.rs,
zwlr_foreign_toplevel_handle_v1.rs, wl_data_device.rs}`, tests.

### Step 1: convert (R2)

```sh
python3 /tmp/tema_ms_tool.py convert src/input/pointer_lock.rs maybe_activate_pointer_lock release_active_pointer_lock release_pointer_capture recheck_pointer_capture compositor_blocks_pointer_capture release_pointer_lock_unless_surface active_lock_fields end_lock warp_to_committed_hint warp_pointer
python3 /tmp/tema_ms_tool.py convert src/input/pointer_confine.rs maybe_activate_pointer_confine recheck_pointer_confinement confine_pointer_motion release_active_pointer_confine release_pointer_confine_unless_surface active_confine_allows warp_active_confine_into_region end_confine placed_region warp_pointer
python3 /tmp/tema_ms_tool.py convert src/input/pointer_warp.rs warp_pointer_for_client
python3 /tmp/tema_ms_tool.py convert src/input/gesture.rs gesture_target handle_pointer_gesture_begin live_target handle_pointer_gesture_swipe_update handle_pointer_gesture_pinch_update handle_pointer_gesture_end cancel_pointer_gesture owned_swipe owned_swipe_update start_workspace_swipe track_workspace_swipe abort_owned_swipe cancel_pointer_gesture_unless_client
```

If `ms_tool.py` reports that one of these names does not exist (a helper
was renamed by an earlier plan), stop and report.
After converting, any other function in these four files that the
compiler shows calling a converted function without a seat gets converted
the same way (add it to a `convert` call).

`run_swipe_binding`, `release_workspace_swipe` and `settle_tracked_swipe`
are converted in Phase 9: their only seat use is `execute_action` /
`finish_workspace_activation`, which get a seat there (converting them now
leaves an unused-parameter warning).

In every function converted in this phase, also replace
`state.active_output_id()` with `state.active_output_id_for_seat(seat)`.
Workspace swipes move the workspace on the swiping seat's output:
`State::begin_workspace_swipe` (`src/state.rs`, line 1955) becomes
`begin_workspace_swipe(&mut self, seat: SeatId, direction)` and its
`self.active_output_id()` becomes `self.active_output_id_for_seat(seat)`;
`start_workspace_swipe` calls `state.begin_workspace_swipe(seat, transition_direction)`.

### Step 2: functions keyed by an object, over every seat

`src/input/pointer_lock.rs`:

```rust
pub(crate) fn release_pointer_lock_for_surface(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    surface: Resolved<WlSurfaceId>,
    geometry: Option<PointerLockWarpGeometry>,
    release: PointerLockRelease,
) {
    for seat in state.seats.ids() {
        let Some(fields) = active_lock_fields(state, seat) else {
            continue;
        };
        if fields.surface != surface {
            continue;
        }
        end_lock(state, dispatcher, seat, fields, release, geometry.clone());
    }
}

pub(crate) fn release_grabbed_pointer_lock(
    lock: &ZwpLockedPointerV1,
    id: Resolved<ZwpLockedPointerV1Id>,
    state: &mut State,
    dispatcher: &mut Dispatcher,
    release: PointerLockRelease,
) {
    let Some(seat) = state
        .seats
        .ids()
        .into_iter()
        .find(|seat| state.seats[*seat].active_pointer_lock == Some(id))
    else {
        return;
    };
    let fields = LockFields {
        id,
        surface: lock.surface(),
        lifetime: lock.lifetime(),
        region: lock.region().cloned(),
        hint: lock.committed_hint(),
    };
    end_lock(state, dispatcher, seat, fields, release, None);
}
```

`PointerLockRelease` is `Copy`; `PointerLockWarpGeometry` is only `Clone`,
hence `geometry.clone()` in the loop. `placed_region` reads the seat's
pointer focus (the confine's origin), so it is converted too. `src/input/pointer_confine.rs`
`release_pointer_confine_for_surface` and `release_grabbed_pointer_confine`
get the same two shapes (loop over seats; find the seat whose
`active_pointer_confine == Some(id)`).

`RecheckPointerLock::execute` (post action): all seats (R5) for
`maybe_activate_pointer_lock` and `recheck_pointer_confinement`.

### Step 3: a constraint only activates on its pointer's seat

In `maybe_activate_pointer_lock(state, dispatcher, seat)`, inside the
closure that reads the lock (`let lock = lock_id.try_ref(state)?;`), add
before the status check:

```rust
if crate::seats::seat_of_wl_pointer(state, lock.pointer()) != Some(seat) {
    return None;
}
```

In `maybe_activate_pointer_confine(state, dispatcher, seat)`, do the same
with the confine object. `ZwpConfinedPointerV1` has no `pointer()` accessor:
add one to `src/wayland_objects/zwp_confined_pointer_v1.rs`, identical to
`ZwpLockedPointerV1::pointer` (it returns the core's `pointer` field).

`zwp_pointer_constraints_v1.rs` (manager `on`): after creating the
constraint, call `maybe_activate_pointer_lock` and
`maybe_activate_pointer_confine` with
`crate::seats::seat_of_wl_pointer(state, pointer)` when it is `Some`
(do nothing when `None`).

### Step 4: pointer objects use their pointer's seat

- `zwp_relative_pointer_manager_v1.rs` `GetRelativePointer`:
  `if let Some(seat) = crate::seats::seat_of_wl_pointer(state, pointer) { state.seats[seat].register_relative_pointer(pointer, relative); }`.
- `zwp_relative_pointer_v1.rs` and the three gesture objects
  (`zwp_pointer_gesture_{swipe,pinch,hold}_v1.rs`) unregister on destroy:
  replace the single `state.seats.seat0.unregister_*(...)` with
  `for seat in state.seats.ids() { state.seats[seat].unregister_*(...); }`
  (same arguments).
- `zwp_pointer_gestures_v1.rs` `GetSwipeGesture`, `GetPinchGesture`,
  `GetHoldGesture`: register through
  `crate::seats::seat_of_wl_pointer(state, pointer)` as above.
- `wp_pointer_warp_v1.rs` `WarpPointer`: replace
  `let _pointer = client.resolve_or_disconnect(pointer, state, dispatcher)?;`
  (and its comment) with
  ```rust
  let pointer = client.resolve_or_disconnect(pointer, state, dispatcher)?;
  let Some(seat) = crate::seats::seat_of_wl_pointer(state, pointer) else {
      return Ok(());
  };
  ```
  and pass `seat` to `warp_pointer_for_client`.
- `wp_cursor_shape_device_v1.rs` `SetShape`: after the
  `pointer.try_ref(state).is_none()` check, add
  `let Some(seat) = crate::seats::seat_of_wl_pointer(state, pointer) else { return Ok(()); };`
  and replace `state.seats.seat0` with `state.seats[seat]` in that arm. The
  tablet-tool variant of `DeviceKind` (if any) keeps its current behavior.
- `wl_pointer.rs` `SetCursor` already uses `self.seat` (Phase 3).

### Step 5: call sites

```sh
SRC=$(git ls-files -- 'src/*.rs' | grep -v '^src/protocol_generated.rs$')
perl -0777 -pi -e 's/(?<![.\w])(?<!fn )\b(maybe_activate_pointer_lock|release_active_pointer_lock|release_pointer_capture|recheck_pointer_capture|release_pointer_lock_unless_surface|end_lock|warp_to_committed_hint|maybe_activate_pointer_confine|recheck_pointer_confinement|release_active_pointer_confine|release_pointer_confine_unless_surface|warp_active_confine_into_region|end_confine|warp_pointer_for_client|handle_pointer_gesture_begin|live_target|handle_pointer_gesture_swipe_update|handle_pointer_gesture_pinch_update|handle_pointer_gesture_end|cancel_pointer_gesture|owned_swipe_update|track_workspace_swipe|abort_owned_swipe|cancel_pointer_gesture_unless_client)\(\s*([^,()]+?)\s*,\s*([^,()]+?)\s*([,)])(?!\s*(?:[\w.]*\.)?seat(?:_id)?\b|\s*crate::seats::|\s*SeatId::)/$1($2, $3, crate::seats::SeatId::SEAT0$4/g' $SRC
perl -0777 -pi -e 's/(?<![.\w])(?<!fn )\b(compositor_blocks_pointer_capture|active_lock_fields|confine_pointer_motion|active_confine_allows|placed_region|gesture_target|owned_swipe|start_workspace_swipe)\(\s*([^,()]+?)\s*([,)])(?!\s*(?:[\w.]*\.)?seat(?:_id)?\b|\s*crate::seats::|\s*SeatId::)/$1($2, crate::seats::SeatId::SEAT0$3/g' $SRC
# `warp_pointer` exists in pointer_lock.rs and pointer_confine.rs (both converted);
# pointer_warp.rs calls `pointer_confine::warp_pointer`.
perl -0777 -pi -e 's/(?<![.\w])(?<!fn )\b(warp_pointer)\(\s*([^,()]+?)\s*,\s*([^,()]+?)\s*([,)])(?!\s*(?:[\w.]*\.)?seat(?:_id)?\b|\s*crate::seats::|\s*SeatId::)/$1($2, $3, crate::seats::SeatId::SEAT0$4/g' src/input/pointer_lock.rs src/input/pointer_confine.rs src/input/pointer_warp.rs
cargo fmt
python3 /tmp/tema_ms_tool.py r3 $SRC
```

`crate::input::gesture::...` and `crate::input::pointer_lock::...`
qualified calls are rewritten too (the recipe matches the name after
`::`).

Dry run at `0e9c9eb` (Phases 1 to 5 applied, plus the
`begin_workspace_swipe` change of Step 1): `cargo check --tests` is clean
with no warning after Step 1 and these commands.

Production callers left with `SEAT0` after R3:

| Caller | Callee | Change |
|---|---|---|
| `src/libinput.rs` `deliver_gesture`, `process` (`Quiesce`, `Stop`) | gesture, lock and confine functions | `Quiesce` and `Stop`: all seats (R5). `deliver_gesture`: keep `SEAT0` (Phase 11). Also in `Stop`, `state.seats.seat0.clear_device_state();` becomes `for seat in state.seats.ids() { state.seats[seat].clear_device_state(); }`. |
| `src/config.rs` (`cycle_focused_workspace`, `finish_root_mode_change`, `select_workspace_index`, `move_focused_window_to_workspace`, `finish_workspace_activation`) | `release_pointer_capture`, `recheck_pointer_capture` | keep `SEAT0` (Phase 9 gives these functions a seat) |
| `src/wayland_objects/wl_surface.rs` `apply_surface_payload`, `force_unmap_for_role_dismissal` | `release_pointer_lock_for_surface`, `release_pointer_confine_for_surface` | none (they loop over seats now) |
| `src/wayland_objects/wl_data_device.rs` `start_drag` | `release_pointer_capture` | `seat` (the device's seat from Phase 5) |
| `src/wayland_objects/zwlr_foreign_toplevel_handle_v1.rs` `activate` | `release_pointer_capture` | keep `SEAT0` (Phase 9b) |
| `src/seat.rs` `release_seat_input`, `quiesce_seat_for_session_pause`, `clear_pointer_focus` | gesture, lock functions | `seat` (R3 did it) |
| `src/seat.rs` `remove_popup_grab` (inside its seat loop) | `recheck_pointer_capture` | the loop's `seat` |
| `src/input/focus.rs` `leave_destroyed_surface_focus` (inside its seat loop) | `cancel_pointer_gesture` | the loop's `seat` |

### Tests

`src/input/pointer_lock.rs` `mod tests` (reuse its setup helper, which
locks a pointer on a focused surface):
- `a_lock_from_a_seat1_pointer_does_not_activate_on_seat0`: create seat1
  with `state.seats.insert_test_seat("seat1")`; create the client's
  `wl_pointer` with `WlPointer::new(id, version).on_seat(seat1)`; request the
  lock through the manager; with seat0's pointer and keyboard focus on the
  surface, assert the lock stays inactive and
  `state.seats.seat0.active_pointer_lock.is_none()`; give seat1 the same
  focus and call `maybe_activate_pointer_lock(.., seat1)`; assert it is
  active on seat1.

`src/input/gesture.rs` tests: the existing tests keep passing on seat0.

**Done when** (first run `SRC=$(git ls-files -- 'src/*.rs' | grep -v '^src/protocol_generated.rs$')` and `cargo fmt`): build and tests pass; `python3 /tmp/tema_ms_tool.py list src/input/pointer_lock.rs src/input/pointer_confine.rs src/input/pointer_warp.rs src/input/gesture.rs`
prints nothing.

**Commit:**
```
Scope pointer constraints, gestures and warps to a seat

Pointer lock and confine, relative motion, pointer gestures, workspace
swipes, pointer warp and cursor shapes act on the seat of the wl_pointer
involved. A constraint activates only on its pointer's seat.
```

---
## Phase 7: input method, text input and virtual keyboard per seat

**Goal:** each seat has its own input method (zwp_input_method_v2), keyboard
grab, input popups and text inputs (`state.seats[seat].ime`). A text input
follows its seat's keyboard focus. A virtual keyboard types on the seat it
was created for.

Re-measure first (the text-input plan ran before this one):
`python3 /tmp/tema_ms_tool.py list src/input/ime.rs src/wayland_objects/zwp_text_input_v3.rs src/wayland_objects/zwp_text_input_manager_v3.rs src/wayland_objects/zwp_input_method_v2.rs src/wayland_objects/zwp_input_method_manager_v2.rs src/wayland_objects/zwp_input_method_keyboard_grab_v2.rs src/wayland_objects/zwp_input_popup_surface_v2.rs src/wayland_objects/zwp_virtual_keyboard_v1.rs`.
Every function it prints must be handled by a step below. If it prints a
function this phase does not name, treat it by the rule of its file: in
`src/input/ime.rs`, convert it (Step 2); in an object file, use the
object's seat (Step 3). If that rule does not fit, stop and report.

Order for this phase (the general order rule applied to its steps): Step 1
(new helpers), the `convert` command of Step 2, the commands of Step 4 with
`cargo fmt` and `r3`, then the hand rewrites of Step 2, Step 3, Step 3b, and
finally the call-site edits at the end of Step 4.

### Step 1: lookups (`src/seats.rs`) and `ImeState` helpers

```rust
use crate::protocol_generated::{
    ZwpInputMethodKeyboardGrabV2Id, ZwpInputMethodV2Id, ZwpInputPopupSurfaceV2Id, ZwpTextInputV3Id,
};

pub(crate) fn seat_with_input_method(
    state: &State,
    input_method: Resolved<ZwpInputMethodV2Id>,
) -> Option<SeatId> {
    state
        .seats
        .ids()
        .into_iter()
        .find(|seat| state.seats[*seat].ime.input_method() == Some(input_method))
}

pub(crate) fn seat_with_keyboard_grab(
    state: &State,
    grab: Resolved<ZwpInputMethodKeyboardGrabV2Id>,
) -> Option<SeatId> {
    state
        .seats
        .ids()
        .into_iter()
        .find(|seat| state.seats[*seat].ime.keyboard_grab() == Some(grab))
}

pub(crate) fn seat_with_text_input(
    state: &State,
    text_input: Resolved<ZwpTextInputV3Id>,
) -> Option<SeatId> {
    state
        .seats
        .ids()
        .into_iter()
        .find(|seat| state.seats[*seat].ime.has_text_input(text_input))
}

pub(crate) fn seat_with_input_popup(
    state: &State,
    popup: Resolved<ZwpInputPopupSurfaceV2Id>,
) -> Option<SeatId> {
    state
        .seats
        .ids()
        .into_iter()
        .find(|seat| state.seats[*seat].ime.has_popup(popup))
}
```

`src/input/ime.rs`, `impl ImeState`, add:

```rust
pub(crate) fn has_text_input(&self, text_input: Resolved<ZwpTextInputV3Id>) -> bool {
    self.text_inputs.values().any(|inputs| inputs.contains(&text_input))
}

pub(crate) fn has_popup(&self, popup: Resolved<ZwpInputPopupSurfaceV2Id>) -> bool {
    self.popups.iter().any(|record| record.popup == popup)
}

pub(crate) fn has_popup_surface(&self, surface: Resolved<WlSurfaceId>) -> bool {
    self.popups.iter().any(|record| record.surface == surface)
}
```
(`text_inputs: BTreeMap<ClientId, Vec<Resolved<ZwpTextInputV3Id>>>` and
`popups: Vec<InputPopupRecord>` are the `ImeState` fields; the text-input
plan does not change them.)

### Step 2: convert `src/input/ime.rs` (R2)

```sh
python3 /tmp/tema_ms_tool.py convert src/input/ime.rs relay_text_input_commit deactivate_input_method release_keyboard_grab forward_hardware_key send_grab_key send_grab_modifiers announce_keyboard_grab clear_active_preedit keyboard_focus_changed leave_text_inputs enter_text_inputs popup_placement retire_input_method_popups
```

`relay_existing_activation` reads no seat state and keeps its signature
(converting it leaves an unused parameter).

Then rewrite these four by hand (signatures stay):

```rust
pub(crate) fn input_popup_visible(state: &State, surface: Resolved<WlSurfaceId>) -> bool {
    if state.session_lock.input_gated() {
        return false;
    }
    let Some(seat) = state
        .seats
        .ids()
        .into_iter()
        .find(|seat| state.seats[*seat].ime.has_popup_surface(surface))
    else {
        return false;
    };
    if state.seats[seat].ime.input_method().is_none()
        || state.seats[seat].ime.active_text_input().is_none()
    {
        return false;
    }
    surface
        .try_ref(state)
        .is_some_and(|surface| surface.has_committed_buffer())
}

pub(crate) fn reposition_popups(state: &mut State, dispatcher: &mut Dispatcher) {
    for seat in state.seats.ids() {
        reposition_seat_popups(state, dispatcher, seat);
    }
}

fn reposition_seat_popups(state: &mut State, dispatcher: &mut Dispatcher, seat: SeatId) {
    // the former body of reposition_popups, with `state.seats.seat0`
    // replaced by `state.seats[seat]`, and the placeholder the recipe left in
    // `popup_placement(state, crate::seats::SeatId::SEAT0, ...)` replaced by
    // `seat` (write this function after the Step 4 commands)
}

pub(crate) fn popup_output_base(state: &State, surface: Resolved<WlSurfaceId>) -> Option<(i32, i32)> {
    let seat = state
        .seats
        .ids()
        .into_iter()
        .find(|seat| state.seats[*seat].ime.has_popup_surface(surface))?;
    // the former body, with `state.seats.seat0` replaced by `state.seats[seat]`
}
```

`deliver_text_input_event(state, dispatcher, text_input, event)`: only its
`TextInputClientEvent::ImeCommit { .. }` arm reads the seat
(`state.seats.seat0.ime.active_text_input`). At the start of that arm add
`let Some(seat) = crate::seats::seat_with_text_input(state, text_input) else { return; };`
and use `state.seats[seat]` there; the other arms are unchanged.
`deliver_input_method_event(state, dispatcher, input_method, events)`: the
same with `crate::seats::seat_with_input_method(state, input_method)` (when
`None`, keep whatever the function does today for a dead input method; if
it reads no seat at all, change nothing).

### Step 3: objects

- `zwp_text_input_manager_v3.rs` `GetTextInput`:
  ```rust
  let seat = client.resolve_or_disconnect(seat, state, dispatcher)?;
  let seat = seat.try_ref(state).map(|seat| seat.seat()).unwrap_or(SeatId::TOMBSTONE);
  let text_input = client
      .insert_object(state, ZwpTextInputV3::new(id, self.version).on_seat(seat))
      .0;
  if !state.seats.contains(seat) {
      return Ok(());
  }
  ```
  and the registration and initial-enter code below use `state.seats[seat]`.
- `ZwpTextInputV3`: add `seat: SeatId` (`new` sets `SeatId::SEAT0`, plus
  `on_seat` and `seat()` like `WlPointer`). `unregister`: return when
  `!state.seats.contains(self.seat)`; use `state.seats[self.seat]` and pass
  `self.seat` to `deactivate_input_method`. `commit`: return right after
  resolving `text_input` when `!state.seats.contains(self.seat)`; use
  `state.seats[self.seat]` and pass `self.seat` to
  `relay_text_input_commit`.
- `zwp_input_method_manager_v2.rs` `GetInputMethod`: resolve the seat as
  above (`try_ref ... seat()` with `SeatId::TOMBSTONE` fallback);
  `let live = state.seats.contains(seat) && state.seats[seat].ime.input_method().is_none();`
  create `ZwpInputMethodV2::new(input_method, self.version, !live).on_seat(seat)`;
  the rest uses `state.seats[seat]`.
- `ZwpInputMethodV2`: add `seat: SeatId` the same way. `is_live`,
  `clear_seat` and `on` use `state.seats[self.seat]` (guard each with
  `state.seats.contains(self.seat)`; not contained means "not live") and pass
  `self.seat` to the `ime::` calls.
- `zwp_input_method_keyboard_grab_v2.rs`: in `Release` and
  `on_client_disconnect`, replace the `state.seats.seat0.ime.keyboard_grab() == Some(grab)`
  test with `if let Some(seat) = crate::seats::seat_with_keyboard_grab(state, grab)`
  and pass `seat` to `ime::release_keyboard_grab`. In
  `deliver_keyboard_grab_event`, first statement
  `let Some(seat) = crate::seats::seat_with_keyboard_grab(state, grab) else { return; };`
  then `state.seats[seat]` for the other reads (the `Initial` arm's own
  check becomes redundant; keep it).
- `zwp_input_popup_surface_v2.rs` `dismiss`:
  `let record = crate::seats::seat_with_input_popup(state, popup).and_then(|seat| state.seats[seat].ime.take_popup(popup));`
- `zwp_virtual_keyboard_manager_v1.rs` `CreateVirtualKeyboard`: resolve the
  seat as for text input and create
  `ZwpVirtualKeyboardV1::new(id, self.version).on_seat(seat)`.
  `ZwpVirtualKeyboardV1` gets `seat: SeatId` the same way. In
  `release_pressed` and `on`, return early when
  `!state.seats.contains(self.seat)`, replace `state.seats.seat0` with
  `state.seats[self.seat]`, and pass `self.seat` to
  `dispatch_client_event`, `ensure_client_keymap` and
  `crate::seat::handle_keyboard_key` (they hold `SEAT0` from Phases 3 and 4).

### Step 3b: the popup trigger in `wl_surface.rs` `apply_update`

`TEXT_INPUT_V3_PLAN.md` Phase 4 added, at the end of `apply_update`, an
`else if` that dispatches `RepositionInputPopups` when the committed surface
is the keyboard focus of the seat whose input method has popups and an
active text input. It reads `state.seats.seat0` after Phase 1. Replace that
`else if` condition (the three `&&` terms) with one that checks every seat:

```rust
        } else if state.seats.ids().into_iter().any(|seat| {
            let seat_state = &state.seats[seat];
            !seat_state.ime.input_popups().is_empty()
                && seat_state.ime.active_text_input().is_some()
                && seat_state
                    .keyboard_focus()
                    .is_some_and(|focus| focus.surface == resolved_surface)
        }) {
```

Keep the comment and the `dispatch_post_action` line inside it.
`RepositionInputPopups` runs `reposition_popups`, which loops over every
seat (Step 2), and so does the `ime::reposition_popups(state, dispatcher)`
call that plan added to `zwp_text_input_v3.rs` `unregister`: neither call
needs a seat.

The text-input plan's other changes (`commit_kind` with three arguments,
`reset_for_leave`, the one-enabled-text-input rule in `ImeState::note_commit`,
`ZwpInputMethodV2::{activation_serial, activation_pending}`) read no seat and
need nothing here; `note_commit` now enforces "one enabled text input per
seat" because each seat has its own `ImeState`.

### Step 4: call sites

```sh
SRC=$(git ls-files -- 'src/*.rs' | grep -v '^src/protocol_generated.rs$')
perl -0777 -pi -e 's/(?<![.\w])(?<!fn )\b(relay_text_input_commit|deactivate_input_method|release_keyboard_grab|forward_hardware_key|send_grab_key|send_grab_modifiers|announce_keyboard_grab|clear_active_preedit|keyboard_focus_changed|leave_text_inputs|enter_text_inputs|retire_input_method_popups)\(\s*([^,()]+?)\s*,\s*([^,()]+?)\s*([,)])(?!\s*(?:[\w.]*\.)?seat(?:_id)?\b|\s*crate::seats::|\s*SeatId::)/$1($2, $3, crate::seats::SeatId::SEAT0$4/g' $SRC
perl -0777 -pi -e 's/(?<![.\w])(?<!fn )\b(popup_placement)\(\s*([^,()]+?)\s*([,)])(?!\s*(?:[\w.]*\.)?seat(?:_id)?\b|\s*crate::seats::|\s*SeatId::)/$1($2, crate::seats::SeatId::SEAT0$3/g' $SRC
cargo fmt
python3 /tmp/tema_ms_tool.py r3 $SRC
```

Dry run at `0e9c9eb` (Phases 1 to 6 applied): Step 2's `convert` and the
commands above compile with no error and no warning (the object call sites
then hold `SEAT0` until you edit them).

After the commands above, do the hand rewrites of Step 2 and Steps 3 and 3b
(they are written with the final signatures), then edit the object call
sites so they pass the object's seat instead of `SEAT0` (`rg -n 'SeatId::SEAT0' src/wayland_objects/zwp_text_input_v3.rs src/wayland_objects/zwp_input_method_v2.rs src/wayland_objects/zwp_input_method_manager_v2.rs src/wayland_objects/zwp_input_method_keyboard_grab_v2.rs src/wayland_objects/zwp_virtual_keyboard_v1.rs`
must print only test code and the `seat: SeatId::SEAT0` default in each
object's `new` (`ZwpTextInputV3`, `ZwpInputMethodV2`, `ZwpVirtualKeyboardV1`);
and `rg -n 'crate::seats::SeatId::SEAT0' src/input/ime.rs` must print only
test code, if any).
`src/seat.rs` `handle_keyboard_key` already passes `seat` to
`forward_hardware_key` after R3; `set_keyboard_focus_with_snapshot` passes
`seat` to `keyboard_focus_changed`.

### Tests

In `src/wayland_objects/zwp_input_method_v2.rs` tests (reuse
`new_fixture`, `bind_input_method`, `get_text_input`, `focus`):
- `input_methods_on_two_seats_are_both_live`: add seat1
  (`insert_test_seat`), bind a `wl_seat` resource for it
  (`WlSeat::new(id)` with its `seat` set to seat1: add a `#[cfg(test)]`
  constructor `WlSeat::new_on(id, seat)` in `wl_seat.rs`), get an input
  method on seat0 and one on seat1; assert neither got `unavailable` and
  `state.seats[seat1].ime.input_method()` is the second one.
- `a_text_input_on_seat1_ignores_seat0_focus`: a text input created for
  seat1; `set_keyboard_focus` on seat0 to the client's surface; assert the
  text input got no `enter` (check `opcodes(...)` as the existing tests do).

**Done when** (first run `SRC=$(git ls-files -- 'src/*.rs' | grep -v '^src/protocol_generated.rs$')` and `cargo fmt`): build and tests pass; the `list` command at the top of this
phase prints nothing; `python3 /tmp/tema_ms_tool.py list src/wayland_objects/wl_surface.rs`
does not print `apply_update`; `rg -n 'SeatId::SEAT0' src/input/ime.rs` prints
only test code (if any).

**Commit:**
```
Give each seat its own input method and text inputs

Text inputs, input methods, keyboard grabs and input popups belong to
the seat named by their wl_seat argument and follow that seat's
keyboard focus. Virtual keyboards type on their seat.
```

---
## Phase 8: clipboard, primary selection and data control per seat

**Goal:** each seat has its own clipboard and primary selection. A
`wl_data_device`, `zwp_primary_selection_device_v1`,
`zwlr_data_control_device_v1` or `ext_data_control_device_v1` belongs to the
seat of its `wl_seat` argument. The selection refresh actions name their
seat. Xwayland selections stay on seat0.

Files: `src/seat.rs`, `src/clients.rs`, `src/input/focus.rs`,
`src/wayland_objects/{wl_seat.rs, wl_data_device.rs,
wl_data_device_manager.rs, wl_data_source.rs,
zwp_primary_selection_device_manager_v1.rs, zwp_primary_selection_device_v1.rs,
zwp_primary_selection_source_v1.rs, zwlr_data_control_manager_v1.rs,
zwlr_data_control_device_v1.rs, zwlr_data_control_source_v1.rs,
ext_data_control_manager_v1.rs, ext_data_control_device_v1.rs,
ext_data_control_source_v1.rs}`, tests.

### Step 1: refresh actions carry the seat

In `src/clients.rs` `enum ClientAction`, the six unit variants
`RefreshDataDeviceSelection`, `RefreshDataControlSelection`,
`RefreshDataControlPrimarySelection`, `RefreshExtDataControlSelection`,
`RefreshExtDataControlPrimarySelection`, `RefreshPrimarySelection` become
struct variants `RefreshDataDeviceSelection { seat: crate::seats::SeatId }`
(same for the five others). Then (78 occurrences at `0e9c9eb`):

```sh
SRC=$(git ls-files -- 'src/*.rs' | grep -v '^src/protocol_generated.rs$')
perl -0777 -pi -e 's/\bClientAction::(RefreshDataDeviceSelection|RefreshDataControlSelection|RefreshDataControlPrimarySelection|RefreshExtDataControlSelection|RefreshExtDataControlPrimarySelection|RefreshPrimarySelection)\b(?!\s*\{)/ClientAction::$1 { seat: crate::seats::SeatId::SEAT0 }/g' $SRC
cargo fmt
```

A path to a `const` is a valid pattern, so the `matches!` in tests keep
compiling and match seat0 events (`SeatId` derives `PartialEq, Eq`).
In `Client::process`, the six unqualified match arms become
`RefreshDataDeviceSelection { seat } => { self.refresh_data_device_selection(state, &mut dispatcher, seat); }`
and so on. This command does all six:

```sh
perl -0777 -pi -e 's/            (Refresh(?:DataDeviceSelection|DataControlSelection|DataControlPrimarySelection|ExtDataControlSelection|ExtDataControlPrimarySelection|PrimarySelection)) => \{\n                self\.(refresh_[a-z_]+)\(state, &mut dispatcher\);/            $1 { seat } => {\n                self.$2(state, &mut dispatcher, seat);/g' src/clients.rs
```

(check afterwards that `rg -n 'Refresh[A-Za-z]*Selection =>' src/clients.rs`
prints nothing).

In `src/seat.rs`, `SeatState::publish_clipboard_selection` and
`publish_primary_selection`: every `seat: crate::seats::SeatId::SEAT0` the
script wrote inside them becomes `seat: self.id`, and the
`dispatcher.dispatch(crate::xwayland::XwaylandAction::SelectionChanged(..))`
at the end of each is wrapped in `if self.id == SeatId::SEAT0 { ... }`.

`src/input/focus.rs` `refresh_selection_focus_clients(dispatcher, old_focus, new_focus)`
becomes `refresh_selection_focus_clients(dispatcher, seat, old_focus, new_focus)`;
its four actions use `seat`. It has three call sites: one in
`set_keyboard_focus_with_snapshot` (around `focus.rs:109`) and two in
`finish_released_keyboard` (around `:538` and `:545`); the R1b recipe
`perl -0777 -pi -e 's/(?<![.\w])(?<!fn )\b(refresh_selection_focus_clients)\(\s*([^,()]+?)\s*([,)])(?!\s*(?:[\w.]*\.)?seat(?:_id)?\b|\s*crate::seats::|\s*SeatId::)/$1($2, crate::seats::SeatId::SEAT0$3/g' src/input/focus.rs`
plus `r3` turns all three into `seat` (both callers have a `seat` parameter).

### Step 2: client-side refresh per seat

Convert the six refresh functions of `Client` (they read
`state.seats.seat0`):

```sh
python3 /tmp/tema_ms_tool.py convert src/clients.rs refresh_data_device_selection refresh_data_control_selection refresh_data_control_primary_selection refresh_ext_data_control_selection refresh_ext_data_control_primary_selection refresh_primary_selection
```

Add `if state.seats.get(seat).is_none() { return; }` as the first statement
of each. `create_selection_data_offer` and the other offer helpers do not
read the seat; leave them.

Dry run at `0e9c9eb` (Phases 1 to 7 mechanical steps applied): Step 1, Step 2,
the `publish_*` edits and the `refresh_selection_focus_clients` change
compile with no error and no warning; the `matches!` patterns in tests
needed no edit.

### Step 3: devices know their seat

For each of `ZwpPrimarySelectionDeviceV1`, `ZwlrDataControlDeviceV1`,
`ExtDataControlDeviceV1` (and `WlDataDevice`, done in Phase 5): add the field
`seat: SeatId` (`new` sets `SeatId::SEAT0`; add `on_seat` and `seat()` like
`WlPointer`; keep the existing `seat_id: WlSeatId` field and its accessor).

Managers (`GetDevice` / `GetDataDevice`):
```rust
let resolved_seat = client.resolve_or_disconnect(seat, state, dispatcher)?;
let seat_id = resolved_seat.try_ref(state).map(|seat| seat.seat()).unwrap_or(SeatId::TOMBSTONE);
// create the device with `.on_seat(seat_id)`
if !state.seats.contains(seat_id) {
    return Ok(()); // inert device: never registered, never refreshed
}
```
then register on `state.seats[seat_id]` and dispatch the initial refresh
with `{ seat: seat_id }`. For `wl_data_device_manager.rs` (replacing what
Phase 5 wrote) the whole arm is:

```rust
GetDataDevice { id, seat } => {
    let resolved_seat = client.resolve_or_disconnect(seat, state, dispatcher)?;
    let seat_id = resolved_seat.try_ref(state).map(|seat| seat.seat()).unwrap_or(SeatId::TOMBSTONE);
    let _ = client.insert_object(
        state,
        WlDataDevice::new(WlDataDeviceId::from(id), seat, self.version).on_seat(seat_id),
    );
    if !state.seats.contains(seat_id) {
        return Ok(()); // inert device: never registered, never refreshed
    }
    let data_device = client.resolve(WlDataDeviceId::from(id), state).unwrap();
    state.seats[seat_id].register_data_device(data_device);
    if state.seats[seat_id]
        .keyboard_focus()
        .is_some_and(|focus| focus.client_id() == client.client_id())
    {
        dispatcher.dispatch_to(
            client.client_id(),
            ClientAction::RefreshDataDeviceSelection { seat: seat_id },
        );
    }
}
```

`zwp_primary_selection_device_manager_v1.rs` `GetDevice` has the same shape
(`ZwpPrimarySelectionDeviceV1::new(id, seat, self.version).on_seat(seat_id)`,
`register_primary_selection_device`, `RefreshPrimarySelection { seat: seat_id }`).
The two data-control managers have no keyboard-focus check: they register
(`register_data_control_device` / `register_ext_data_control_device`) and
dispatch both `Refresh*Selection { seat: seat_id }` and
`Refresh*PrimarySelection { seat: seat_id }` as today. Keep any version check
or other line the current arm has.

Device objects (`on`, `on_client_disconnect`, `set_selection`,
`set_primary_selection`, `Release`/`Destroy`): replace
`state.seats.seat0` with `state.seats[device.seat()]` (the device is
`self` or `data_device` in those functions), after an early return when
`!state.seats.contains(device.seat())`. For `unregister_*` on release or
disconnect, use `if let Some(seat) = state.seats.get_mut(self.seat) { seat.unregister_...(..) }`
(a removed seat is fine to skip).

Sources (`wl_data_source.rs` `clear_selection_source`,
`zwp_primary_selection_source_v1.rs` `destroy_primary_selection_source`,
`zwlr_data_control_source_v1.rs` `destroy_data_control_source`,
`ext_data_control_source_v1.rs` `destroy_ext_data_control_source`): the
selection part loops over every seat, because a source may be the
selection of any seat:

```rust
for seat in state.seats.ids() {
    if state.seats[seat]
        .selection_source()
        .is_some_and(|selection| selection.object_id() == source.object_id())
    {
        let serial = state.seats[seat].selection_serial();
        state.seats[seat].replace_selection_source(None, serial);
        state.seats[seat].publish_clipboard_selection(dispatcher, skip_client);
    }
}
```
(the primary-selection blocks use `primary_selection_source`,
`primary_selection_serial`, `replace_primary_selection_source`,
`publish_primary_selection`, with the same shape). Which blocks each file has:

| File, function | Blocks to wrap in the seat loop |
|---|---|
| `wl_data_source.rs` `clear_selection_source` | the clipboard block only. Its drag part (`active_drag()` / `cancel_active_drag`) already uses `crate::seats::seat_with_drag_source` since Phase 5 |
| `zwlr_data_control_source_v1.rs` `destroy_data_control_source` (around lines 128-151) | the clipboard block **and** the primary block, one loop each |
| `ext_data_control_source_v1.rs` `destroy_ext_data_control_source` (around lines 129-149) | the clipboard block **and** the primary block |
| `zwp_primary_selection_source_v1.rs` `destroy_primary_selection_source` | the primary block only |

`src/wayland_objects/wl_seat.rs`: `finish_data_control_devices` and
`finish_ext_data_control_devices` gain a `seat: SeatId` parameter (passed
`self.seat` from `Release`) and read
`state.seats.get(seat).map(|seat| seat.data_control_devices(client.client_id())).unwrap_or_default()`
for the list and `if let Some(seat_state) = state.seats.get_mut(seat) { seat_state.unregister_...(device) }`
for the unregistration.

`install_x_selection` (`src/seat.rs`) and `src/xwayland/xwm/*.rs` keep
`state.seats.seat0` (D10).

### Step 4: build

```sh
SRC=$(git ls-files -- 'src/*.rs' | grep -v '^src/protocol_generated.rs$')
cargo fmt && python3 /tmp/tema_ms_tool.py r3 $SRC && cargo build && cargo test
```
Any remaining `{ seat: crate::seats::SeatId::SEAT0 }` in production code
(`rg -n 'Refresh[A-Za-z]*Selection \{ seat: crate::seats' src` outside test
modules) must be one of: the managers before Step 3 rewrote them (fix), or
`install_x_selection`'s paths (seat0, keep).

### Tests

`src/wayland_objects/wl_data_device.rs` tests (reuse the fixture of
`set_selection_requires_keyboard_focus`):
- `selections_are_per_seat`: add seat1; create a `wl_data_device` on seat1
  (`WlDataDevice::new(..).on_seat(seat1)`, registered on
  `state.seats[seat1]`); give seat1 keyboard focus to the client; set a
  selection through the seat1 device with a serial from
  `state.seats[seat1]`; assert `state.seats[seat1].selection_source().is_some()`
  and `state.seats.seat0.selection_source().is_none()`.

`src/wayland_objects/zwlr_data_control_device_v1.rs` tests:
- `a_data_control_device_sees_only_its_seat`: devices on seat0 and seat1 for
  one client; set seat1's selection; process the queued actions; assert
  only the seat1 device received a `selection` event with an offer.

**Done when** (first run `SRC=$(git ls-files -- 'src/*.rs' | grep -v '^src/protocol_generated.rs$')` and `cargo fmt`): build and tests pass; `python3 /tmp/tema_ms_tool.py list src/clients.rs src/wayland_objects/*data*.rs src/wayland_objects/*primary_selection*.rs src/wayland_objects/wl_seat.rs`
prints at most `active_cursor_surface_refresh_params` and
`active_dnd_icon_surface_refresh_params` of `src/clients.rs` (Phase 12
handles them; the seat-less serial in `Client::process` already uses
`state.seats.next_serial()` since Phase 1).

**Commit:**
```
Keep a clipboard and primary selection per seat

Data devices, primary selection devices and wlr/ext data-control devices
belong to the seat of their wl_seat. Selection refresh actions name
their seat. Xwayland selections stay on seat0.
```

---
## Phase 9a: bindings, workspaces, shortcuts inhibitor, idle

**Goal:** bindings and workspace actions act on the triggering seat;
shortcuts inhibitors and idle notifications are per seat. (Phase 9 is split
in two commits, 9a and 9b. A reference to "Phase 9" elsewhere in this plan
means whichever of the two owns that file.)

### Step 1: config actions (`src/config.rs`)

```sh
python3 /tmp/tema_ms_tool.py convert src/config.rs execute_action active_workspace_group focused_managed_root workspace_at_index require_focused_window require_workspace_index cycle_focused_workspace finish_root_mode_change select_workspace_index move_focused_window_to_workspace activate_adjacent_workspace finish_workspace_activation
python3 /tmp/tema_ms_tool.py convert src/input/gesture.rs run_swipe_binding release_workspace_swipe settle_tracked_swipe
```

`State::activate_adjacent_workspace` (`src/state.rs`, line 2048; the
config function of the same name calls it as a method) becomes
`activate_adjacent_workspace(&mut self, seat: SeatId, direction)` with
`self.active_output_id()` replaced by `self.active_output_id_for_seat(seat)`;
the config function passes its `seat`, and the test calls in `src/drm.rs`
(around line 11617) pass `SeatId::SEAT0`. New windows still open on seat0's
output (`attach_fresh_managed_window`, `ensure_root_surface_workspace` keep
`active_output_id()`; see "Decisions taken with the coordinator").

`ms_tool.py` adds `seat` after `dispatcher` or after `state`. In every one
of these bodies, also replace `state.active_output_id()` with
`state.active_output_id_for_seat(seat)` by hand. In `execute_action`, the
`ToggleShortcutsInhibit` arm calls
`crate::wayland_objects::zwp_keyboard_shortcuts_inhibitor_v1::toggle_focused(state, dispatcher, seat)`.

`apply_general_settings`: the cursor theme applies to every seat:
```rust
pub fn apply_general_settings(state: &mut State, dispatcher: &mut Dispatcher) {
    let general = state.config.general.clone();
    let mut changed_seat0 = false;
    for seat in state.seats.ids() {
        let changed = state.seats[seat]
            .set_cursor_theme(general.cursor_theme.clone(), general.cursor_size);
        if seat == SeatId::SEAT0 {
            changed_seat0 = changed;
        }
        if changed && state.seats[seat].cursor_is_visible() {
            let position = state.seats[seat].pointer_position();
            request_outputs_for_points(state, [position], dispatcher);
        }
    }
    if changed_seat0 {
        dispatcher.dispatch(crate::xwayland::XwaylandAction::RefreshHints);
    }
}
```

Call sites:
```sh
SRC=$(git ls-files -- 'src/*.rs' | grep -v '^src/protocol_generated.rs$')
perl -0777 -pi -e 's/(?<![.\w])(?<!fn )\b(execute_action|cycle_focused_workspace|finish_root_mode_change|select_workspace_index|move_focused_window_to_workspace|activate_adjacent_workspace|finish_workspace_activation|run_swipe_binding|release_workspace_swipe|settle_tracked_swipe)\(\s*([^,()]+?)\s*,\s*([^,()]+?)\s*([,)])(?!\s*(?:[\w.]*\.)?seat(?:_id)?\b|\s*crate::seats::|\s*SeatId::)/$1($2, $3, crate::seats::SeatId::SEAT0$4/g' $SRC
perl -0777 -pi -e 's/(?<![.\w])(?<!fn )\b(active_workspace_group|focused_managed_root|workspace_at_index|require_focused_window|require_workspace_index)\(\s*([^,()]+?)\s*([,)])(?!\s*(?:[\w.]*\.)?seat(?:_id)?\b|\s*crate::seats::|\s*SeatId::)/$1($2, crate::seats::SeatId::SEAT0$3/g' $SRC
cargo fmt
python3 /tmp/tema_ms_tool.py r3 $SRC
```

Dry run at `0e9c9eb` (mechanical steps of Phases 1 to 8 applied): after the
two `convert` commands and the call-site commands, `cargo check --tests`
reported exactly the expected errors: the `state.activate_adjacent_workspace(direction)`
method call in `src/config.rs` and two in `src/drm.rs` tests (add `seat` /
`SeatId::SEAT0` as described above), the `execute_action(&mut state, &mut Dispatcher::default(), ...)`
test calls in `src/config.rs` (`E0061`: insert `crate::seats::SeatId::SEAT0,`
as third argument), and an unused `seat` warning in `active_workspace_group`
until its `state.active_output_id()` is replaced. After those edits it was
clean.

After R3, `handle_keyboard_key` and `run_swipe_binding` pass their `seat`
to `execute_action`; `settle_tracked_swipe` passes its `seat` to
`finish_workspace_activation`. The `crate::input::pointer_lock::release_pointer_capture`
and `recheck_pointer_capture` calls inside the converted config functions
now get `seat` too (R3). If any other production caller keeps `SEAT0`
(`rg -n 'crate::seats::SeatId::SEAT0' src/config.rs` outside tests; the
explicit `SeatId::SEAT0` of `apply_general_settings` is intended), stop and
report.

### Step 2: shortcuts inhibitor (`zwp_keyboard_shortcuts_inhibitor_v1.rs`)

- `ZwpKeyboardShortcutsInhibitorV1` gets `seat: SeatId` (`new` sets
  `SeatId::SEAT0`, plus `on_seat` and `seat()`). The manager's
  `InhibitShortcuts` resolves the seat
  (`let seat = client.resolve_or_disconnect(WlSeatId::from(seat), state, dispatcher)?; let seat = seat.try_ref(state).map(|seat| seat.seat()).unwrap_or(SeatId::TOMBSTONE);`)
  and creates the inhibitor with `.on_seat(seat)`.
- `focused_inhibitor(state, seat)` becomes:
  ```rust
  pub(crate) fn focused_inhibitor(
      state: &State,
      seat: SeatId,
  ) -> Option<Resolved<ZwpKeyboardShortcutsInhibitorV1Id>> {
      let focus = state.seats.get(seat)?.keyboard_focus?;
      state.window_for_root(focus.surface)?;
      let inhibitor = focus.surface.try_ref(state)?.shortcuts_inhibitor()?;
      inhibitor
          .try_ref(state)
          .is_some_and(|object| object.seat() == seat)
          .then_some(inhibitor)
  }
  ```
- `shortcuts_inhibited(state, seat)`, `toggle_focused(state, dispatcher, seat)`
  pass `seat` down; `toggle_focused` reads `state.seats[seat].keyboard_focus`.
- Callers: `handle_keyboard_key` (`shortcuts_inhibited(state, seat)`) and
  `execute_action` (Step 1).

### Step 3: idle notifications per seat

`src/seats.rs` gets the one entry point for "real input happened on a
seat" (TRANSIENT_SEAT_PLAN extends it so a transient seat also resets
seat0's idle; keep every caller going through it). Add
`use crate::runner::Dispatcher;` to `src/seats.rs` (nothing earlier imports
it there):

```rust
/// Real input on `seat` at `now`: the seat's idle clock and the idle
/// notifications created for that seat.
pub(crate) fn note_seat_activity(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: SeatId,
    now: std::time::Instant,
) {
    state.seats[seat].note_real_input(now);
    crate::wayland_objects::ext_idle_notification_v1::on_activity(state, dispatcher, seat, now);
}
```

`src/seat.rs` `record_real_input(state, dispatcher, seat)` (converted in
Phase 4) becomes a call to it:
```rust
pub(crate) fn record_real_input(state: &mut State, dispatcher: &mut Dispatcher, seat: SeatId) {
    crate::seats::note_seat_activity(state, dispatcher, seat, Instant::now());
}
```

`src/wayland_objects/ext_idle_notification_v1.rs` (add
`use crate::seats::SeatId;`; `src/config.rs` needs the same import for the
`SeatId::SEAT0` in `apply_general_settings`):
- Add the field `seat_id: SeatId` to `ExtIdleNotificationV1`, a parameter
  `seat_id: SeatId` to the private `new` (after `seat`), and
  `pub(crate) fn seat_id(&self) -> SeatId`. `new` has exactly one caller,
  `create_notification` in the same file.
- `create_notification`: after resolving `seat`,
  `let seat_id = seat.try_ref(state).map(|seat| seat.seat()).unwrap_or(SeatId::TOMBSTONE);`
  and pass it to `new`. If `!state.seats.contains(seat_id)`, the object is
  still created but never fires: inside the `let resolved = { ... }` block,
  after `notification.attach(..)`, arm only when
  `!inhibited && state_has_seat` (compute
  `let state_has_seat = state.seats.contains(seat_id);` before
  `insert_object`), and after the block write
  `if !state_has_seat { return Ok(()); }` right before
  `state.idle_notifications.push(resolved);`.
- `on_activity(state, dispatcher, seat: SeatId, now)`: after grabbing each
  notification, `if notification.seat_id() != seat { continue; }` before
  `handle_activity`.
- Callers (measured): production `src/seat.rs` `record_real_input` (now via
  `note_seat_activity`); tests `src/idle_inhibit.rs:463` and
  `src/wayland_objects/ext_idle_notifier_v1.rs:257, 263, 287, 423`. Update
  them with R1a:
  ```sh
  perl -0777 -pi -e 's/(?<![.\w])(?<!fn )\b(on_activity)\(\s*([^,()]+?)\s*,\s*([^,()]+?)\s*([,)])(?!\s*(?:[\w.]*\.)?seat(?:_id)?\b|\s*crate::seats::|\s*SeatId::)/$1($2, $3, crate::seats::SeatId::SEAT0$4/g' src/idle_inhibit.rs src/wayland_objects/ext_idle_notifier_v1.rs
  ```

`evaluate` (deadline expiry) stays as it is: each notification's own
deadline was armed by its own seat's activity. Output wake-on-input
(`output_power::wake_on_input`) stays global.

### Tests (9a)

- `src/config.rs` tests: `workspace_index_uses_the_triggering_seats_output`:
  two outputs side by side, built like
  `move_to_workspace_publishes_the_source_and_destination_outputs` (around
  `config.rs:5020`: `test_output_with_crtc_name(backend, 1, 0, 0, 100, 100)`
  and `(backend, 2, 100, 0, 100, 100)`); seat1 from
  `state.seats.insert_test_seat("seat1")`; seat0's pointer at (10, 10),
  seat1's at (150, 10); `execute_action(&mut state, &mut dispatcher, seat1, CompositorAction::WorkspaceIndex { index: 2 })`
  changes the right output's active workspace and not the left one's.
- `src/wayland_objects/ext_idle_notifier_v1.rs` tests:
  `activity_on_another_seat_does_not_reset_a_notification`: with the
  file's fixture, a notification for seat0 with a 1000 ms timeout armed at
  `t0`; `on_activity(.., seat1, t0 + 900ms)` with seat1 from
  `insert_test_seat`; `evaluate(.., t0 + 1000ms)` sends `idled`.

**Done when** (first run `SRC=$(git ls-files -- 'src/*.rs' | grep -v '^src/protocol_generated.rs$')` and `cargo fmt`): build and tests pass; `python3 /tmp/tema_ms_tool.py list src/config.rs src/wayland_objects/zwp_keyboard_shortcuts_inhibitor_v1.rs src/wayland_objects/ext_idle_notification_v1.rs`
prints nothing except `apply_general_settings` if you have not rewritten it
yet (Step 1 does).

**Commit:**
```
Act on the triggering seat for bindings and idle

Key, mouse and gesture bindings run on the seat that triggered them and
workspace actions use that seat's output. Shortcut inhibitors are per
seat. Idle notifications watch their own seat through
note_seat_activity.
```

---

## Phase 9b: activation, virtual pointer, session lock, capture

**Goal:** `xdg_activation` and foreign-toplevel `activate` focus the right
seat, virtual pointers drive their seat, the session lock saves and
restores every seat's focus, and capture reads a given seat's cursor.

### Step 1: activation

`src/state.rs` `ActivationTokenData`: the field `seat: Option<Resolved<WlSeatId>>`
becomes `seat: Option<SeatId>`, and `issue_tracked(&mut self, client_id, seat: Option<SeatId>, serial, surface, app_id)`.
`src/wayland_objects/xdg_activation_token_v1.rs` `Commit`: pass
`self.seat.and_then(|seat| crate::seats::seat_of_wl_seat(state, seat))`.
`src/wayland_objects/xdg_activation_v1.rs` `Activate`:
`let Some(_) = state.activation_tokens.consume(&token)` becomes
`let Some(token_data) = ...`, and right after it:
```rust
// A tracked token always names a seat. Its seat may be gone: ignore it.
let Some(seat) = token_data.seat.filter(|seat| state.seats.contains(*seat)) else {
    log::debug!("ignoring activation: the token's seat is gone");
    return Ok(());
};
```
then pass `seat` to `set_keyboard_focus_from_surface`. If `WlSeatId` is no
longer used in `src/state.rs` after this change (the compiler warns), remove
it from that file's `use` list. Tests that call
`issue_tracked` with a `Some(Resolved<WlSeatId>)` pass `Some(SeatId::SEAT0)`
instead; tests that read `ActivationTokenData::seat` compare with
`Some(SeatId::SEAT0)`.

`src/wayland_objects/zwlr_foreign_toplevel_handle_v1.rs`: `Activate { seat }`
resolves the seat
(`let seat = client.resolve_or_disconnect(seat, state, dispatcher)?; let seat = seat.try_ref(state).map(|seat| seat.seat()).unwrap_or(SeatId::TOMBSTONE);`)
and calls `self.activate(state, dispatcher, seat)`;
`activate(&self, state, dispatcher, seat: SeatId)` returns at once when
`!state.seats.contains(seat)` (a dead seat activates nothing) and passes
`seat` to `release_pointer_capture` and `set_keyboard_focus_from_surface`.

### Step 2: virtual pointer

`src/seat.rs` `SeatState`: add
```rust
/// Live zwlr_virtual_pointer_v1 objects driving this seat.
pub(crate) virtual_pointers: u32,
```
(`0` in `new`).

`src/seats.rs`:
```rust
/// A virtual pointer of `seat` appeared or went away. When that changes
/// whether the seat has a pointer, repaint around its pointer so its cursor
/// (drawn from Phase 12 on) appears or disappears at once.
pub(crate) fn note_virtual_pointer(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: SeatId,
    added: bool,
) {
    if !state.seats.contains(seat) {
        return;
    }
    let seat_state = &mut state.seats[seat];
    let had_pointer = seat_state.virtual_pointers > 0;
    seat_state.virtual_pointers = if added {
        seat_state.virtual_pointers.saturating_add(1)
    } else {
        seat_state.virtual_pointers.saturating_sub(1)
    };
    if (seat_state.virtual_pointers > 0) != had_pointer {
        let position = seat_state.pointer_position();
        crate::drm::request_outputs_for_points(state, [position], dispatcher);
    }
}
```

`zwlr_virtual_pointer_manager_v1.rs` `create`:
```rust
let seat_id = match seat.to_opt() {
    Some(seat) => {
        let seat = client.resolve_or_disconnect(seat, state, dispatcher)?;
        seat.try_ref(state).map(|seat| seat.seat()).unwrap_or(SeatId::TOMBSTONE)
    }
    None => SeatId::SEAT0,
};
```
create `ZwlrVirtualPointerV1::new(id, output_id, !self.allowed).on_seat(seat_id)`
and, when `self.allowed` is true (the manager has no `inert` field; a
pointer made by a manager that is not allowed is inert), call
`crate::seats::note_virtual_pointer(state, dispatcher, seat_id, true)` (a
no-op for a dead seat).

`ZwlrVirtualPointerV1` (`zwlr_virtual_pointer_v1.rs`):
- Add `seat: SeatId` (`new` sets `SeatId::SEAT0`, plus `on_seat` and
  `seat()` like `WlPointer`).
- Input requests (`Motion`, `MotionAbsolute`, `Button`, `Axis`, `Frame`,
  `AxisSource`, `AxisStop`, `AxisDiscrete`) already return early through
  `self.accepts_input(state, dispatcher)`. Add as the first check inside
  `accepts_input`: `if !state.seats.contains(self.seat) { return false; }`.
  `Destroy` does not go through it and always runs.
- In the `Button` arm, `state.seats.seat0.pointer_button_pressed(button)` and
  `state.seats.seat0.pointer_button_press_id(button)` become
  `state.seats[self.seat]...`.
- Every `seat::handle_pointer_*` / `seat::record_real_input` call in `on`
  passes `self.seat` instead of `crate::seats::SeatId::SEAT0` (keep the
  order of the calls and of `output_power::wake_on_input`).
- `owns(state, button, id)` becomes `owns(state, seat, button, id)` reading
  `state.seats.get(seat).and_then(|seat| seat.pointer_button_press_id(button)) == Some(id)`;
  `forget_stale` and `release_pressed` pass `self.seat`, and
  `release_pressed` passes `self.seat` to `seat::handle_pointer_button`.
- `Destroy` and `on_client_disconnect`: after `self.release_pressed(state, dispatcher);`
  (not inside it: it returns early when nothing is pressed) add
  `if !self.inert { crate::seats::note_virtual_pointer(state, dispatcher, self.seat, false); }`
  (`inert` is the field `accepts_input` already reads).

### Step 3: session lock

`src/seat.rs` `SeatState`: add
`pub(crate) pre_lock_keyboard_focus: Option<SurfaceFocus>` (`None` in `new`).

`src/wayland_objects/ext_session_lock_v1.rs`, where a lock is accepted
(the function that calls `capture_focus(state)`, around line 431): after
`state.session_lock.install(...)`, add
```rust
if !keep_focus {
    for seat in state.seats.ids() {
        if seat != SeatId::SEAT0 {
            state.seats[seat].pre_lock_keyboard_focus = state.seats[seat].keyboard_focus();
        }
    }
}
```
(seat0 keeps using `SessionLock`'s `PreLockFocus`). In `release_lock`, in
the `unlock` branch, the existing
`restore_keyboard_focus_after_unlock(state, dispatcher, crate::seats::SeatId::SEAT0, saved_focus.keyboard)`
gets `SeatId::SEAT0` (written as such), followed by
```rust
for seat in state.seats.ids() {
    if seat == SeatId::SEAT0 {
        continue;
    }
    let saved = state.seats[seat].pre_lock_keyboard_focus.take();
    crate::input::focus::restore_keyboard_focus_after_unlock(state, dispatcher, seat, saved);
}
```

### Step 4: capture reads a given seat's cursor

`src/capture.rs`:
- Rename `cursor_snapshot(state, scale)` to
  `cursor_snapshot_for_seat(state: &mut State, seat: SeatId, scale)` and
  convert it (`python3 /tmp/tema_ms_tool.py convert src/capture.rs cursor_snapshot_for_seat`
  after the rename; it puts `seat` after `state`). At its top add
  `if !state.seats.contains(seat) { return None; }`.
  **This is the accessor that replaces the single-seat cursor lookup; the
  round-3 index tells the capture track to use it when merging.**
- `cursor_hotspot_position(state, seat, target, image)`: convert the same
  way.
- `cursor_placement(state, seat, target)`: add `seat` after `state` and
  pass it to both functions above.
- `paint_toplevel_cursor(state, key, bytes, stride)`: keeps its signature
  and calls `cursor_snapshot_for_seat(state, SeatId::SEAT0, scale)` (a
  painted cursor is seat0's).
- `image_copy_buffer_size(state, target, cursor: bool)` becomes
  `image_copy_buffer_size(state, target, cursor: Option<SeatId>)`; the
  `if cursor {` branch becomes `if let Some(seat) = cursor {` and calls
  `cursor_placement(state, seat, target)`.
- `keyboard_activated_toplevels` (Phase 4) already covers every seat.

Callers. A pointer cursor session follows its `wl_pointer`'s seat and never
falls back to seat0: when that seat is gone, the id is `SeatId::TOMBSTONE`,
`cursor_snapshot_for_seat` returns `None`, and the session reports the
cursor as absent (the existing "no placement" path: `note_left` / frame
failure).
- `ext_image_copy_capture_cursor_session_v1.rs` (`self.pointer`):
  `let seat = self.pointer.try_ref(state).map(|pointer| pointer.seat()).unwrap_or(SeatId::TOMBSTONE);`
  then `image_copy_buffer_size(state, target, Some(seat))` and
  `cursor_placement(state, seat, target)`.
- `ext_image_copy_capture_frame_v1.rs` `queue_capture`: read
  `let pointer = session.pointer();` while `session` is borrowed, then after
  that borrow ends
  `let cursor_seat = pointer.map(|pointer| pointer.try_ref(state).map(|pointer| pointer.seat()).unwrap_or(SeatId::TOMBSTONE));`
  replaces `cursor_capture`, and `image_copy_buffer_size(state, target, cursor_seat)`.
  Its second use, `if cursor_capture {` (around line 140), becomes
  `if let Some(seat) = cursor_seat {` and passes that `seat` to
  `capture_cursor`.
  `capture_cursor` gets a `seat: SeatId` parameter for its
  `cursor_placement` call.
- `ext_image_copy_capture_manager_v1.rs`: `image_copy_buffer_size(state, target, None)`.
- `src/drm.rs` `capture_cursor_overlay` keeps using seat0 (Phase 12 makes it
  explicit).

### Tests (9b)

- `src/wayland_objects/xdg_activation_v1.rs` tests:
  `activation_focuses_the_tokens_seat`: issue a token with seat1 (call
  `state.activation_tokens.issue_tracked(client_id, Some(seat1), ..)`
  directly), activate; assert seat1 focuses the surface and seat0 does not.
  `activation_with_a_dead_seat_is_ignored`: token with
  `Some(SeatId::TOMBSTONE)`; activate; no seat's focus changes.
- `src/capture.rs` tests: the existing cursor-session test keeps passing
  (seat0 pointer).

**Done when** (first run `SRC=$(git ls-files -- 'src/*.rs' | grep -v '^src/protocol_generated.rs$')` and `cargo fmt`): build and tests pass; `python3 /tmp/tema_ms_tool.py list src/capture.rs src/wayland_objects/*.rs`
prints only functions that mean seat0 on purpose (the "allowed" table of
Phase 14, which includes `capture_focus` in `ext_session_lock_v1.rs`) or
that a later phase converts (`apply_content` and `delete_self` in
`wl_surface.rs`, Phase 12).

**Commit:**
```
Route activation, virtual pointers, lock and capture by seat

xdg-activation and foreign-toplevel activate focus the token's or the
request's seat and ignore a seat that is gone. Virtual pointers drive
their seat. Session lock restores every seat's focus. Capture reads the
cursor of a given seat through cursor_snapshot_for_seat.
```

---
## Phase 10: seat lifecycle (`create_seat`, `remove_seat`, dynamic `wl_seat` globals)

**Goal:** the public API of D2. A new seat gets a `wl_seat` global announced
to every client; removing a seat releases everything it holds, withdraws its
global and frees its state after the client events queued before the
removal are written. Nothing calls it yet except tests (Phase 11 wires
config and IPC; `TRANSIENT_SEAT_PLAN.md` adds transient seats).

### Step 1: `SeatState` identity fields

`src/seat.rs`, struct `SeatState`, add:
```rust
origin: crate::seats::SeatOrigin,
/// This seat's `wl_seat` global. `None` for seat0 (advertised by
/// `Globals::initialize`) and for seats created in unit tests.
global: Option<crate::globals::GlobalName>,
/// libinput devices with the pointer capability assigned to this seat.
pub(crate) pointer_devices: u32,
```
initialized to `crate::seats::SeatOrigin::Default`, `None`, `0` in `new`.
Add to `impl SeatState`:
```rust
pub fn origin(&self) -> crate::seats::SeatOrigin {
    self.origin
}

pub(crate) fn set_origin(&mut self, origin: crate::seats::SeatOrigin) {
    self.origin = origin;
}

pub(crate) fn global(&self) -> Option<crate::globals::GlobalName> {
    self.global
}

pub(crate) fn set_global(&mut self, global: Option<crate::globals::GlobalName>) {
    self.global = global;
}

/// A cursor is drawn for this seat (seat0 always draws one, see Phase 12).
pub(crate) fn has_pointer(&self) -> bool {
    self.pointer_devices > 0 || self.virtual_pointers > 0
}
```

`src/state.rs` `active_output_id_for_seat`: a seat other than seat0 with no
pointer device and no virtual pointer has a meaningless pointer position,
so it prefers its keyboard focus. Make the body:
```rust
pub fn active_output_id_for_seat(&self, seat: SeatId) -> Option<OutputId> {
    let seat_state = &self.seats[seat];
    let from_focus = || {
        seat_state.keyboard_focus().and_then(|focus| {
            focus
                .try_ref(self)
                .and_then(|surface| self.layout_output_id_for_surface(focus.surface, surface))
        })
    };
    let (pointer_x, pointer_y) = seat_state.pointer_position();
    let from_pointer = || {
        self.output_at_point(pointer_x.round() as i32, pointer_y.round() as i32)
            .or_else(|| {
                self.clamp_point_to_outputs(pointer_x.round() as i32, pointer_y.round() as i32)
                    .and_then(|(x, y)| self.output_at_point(x, y))
            })
    };
    if seat != SeatId::SEAT0 && !seat_state.has_pointer() {
        from_focus().or_else(from_pointer).or_else(|| self.fallback_output_id())
    } else {
        from_pointer().or_else(from_focus).or_else(|| self.fallback_output_id())
    }
}
```
(the seat0 order is today's order; check the closures against the body
Phase 4 produced and keep its helper names).

### Step 2: `src/seats.rs`

Add:

```rust
// New names only: `ClientId` (Phase 5) and `Dispatcher` (Phase 9a) are
// already imported in this file. Never import a name twice (E0252).
use std::collections::BTreeSet;

use crate::{
    clients::{ClientAction, ClientManagerAction},
    drm::request_outputs_for_points,
    globals::Global,
};

/// Who made a seat. A config reload removes `Config` seats that left the config.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeatOrigin {
    Default,
    Config,
    Ipc,
    Transient,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CreateSeatError {
    /// Empty, longer than 32 bytes, or a byte outside `[A-Za-z0-9_-]`.
    InvalidName,
    /// A live seat already has this name.
    NameTaken,
}

pub(crate) fn validate_seat_name(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

impl Seats {
    /// Add a live seat built by `make` from its new id and the shared serial counter.
    pub(crate) fn insert(&mut self, make: impl FnOnce(SeatId, Rc<Cell<u32>>) -> SeatState) -> SeatId {
        let id = SeatId(self.next_id);
        self.next_id += 1;
        let seat = make(id, Rc::clone(&self.serial));
        self.others.insert(id, seat);
        id
    }

    /// Move a live seat to `retired`. seat0 is never retired.
    pub(crate) fn retire(&mut self, id: SeatId) -> bool {
        if id == SeatId::SEAT0 {
            return false;
        }
        match self.others.remove(&id) {
            Some(seat) => {
                self.retired.insert(id, seat);
                true
            }
            None => false,
        }
    }

    /// Drop retired seats. Runs from `ClientManagerAction::PurgeRetiredSeats`,
    /// after the events queued before the removal.
    pub(crate) fn purge_retired(&mut self) {
        self.retired.clear();
    }
}

/// Create a seat and advertise its `wl_seat` global.
pub(crate) fn create_seat(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    name: &str,
    origin: SeatOrigin,
) -> Result<SeatId, CreateSeatError> {
    if !validate_seat_name(name) {
        return Err(CreateSeatError::InvalidName);
    }
    if state.seats.by_name(name).is_some() {
        return Err(CreateSeatError::NameTaken);
    }
    let keyboard = state.xkb.create_keyboard_state();
    let id = state
        .seats
        .insert(|id, serial| SeatState::new(id, name.to_string(), serial, keyboard));
    // The new pointer starts at the center of seat0's current output.
    let start = state
        .active_output_id()
        .and_then(|output_id| state.output_bounds(output_id))
        .map(|bounds| {
            (
                f64::from(bounds.x) + f64::from(bounds.width) / 2.0,
                f64::from(bounds.y) + f64::from(bounds.height) / 2.0,
            )
        })
        .unwrap_or((0.0, 0.0));
    let general = state.config.general.clone();
    {
        let seat = &mut state.seats[id];
        seat.set_origin(origin);
        let _ = seat.set_cursor_theme(general.cursor_theme, general.cursor_size);
        seat.pointer_pos = start;
    }
    let global = crate::wayland_objects::wl_seat::WlSeatGlobal::for_seat(id);
    let (interface, version) = global.interface();
    let global_name = state.insert_global(global);
    state.seats[id].set_global(Some(global_name));
    dispatcher.dispatch(ClientManagerAction::RegistryGlobalAdded {
        name: global_name.as_u32(),
        interface: interface.to_string(),
        version,
    });
    if state.session_lock.input_gated() {
        // A seat created while locked focuses the lock surface at once.
        crate::input::focus::refresh_scene_focus(state, dispatcher, id);
    }
    crate::ipc::mark_dirty(state, dispatcher);
    log::info!("created seat {name} ({id:?}, {origin:?})");
    Ok(id)
}

/// Remove a seat (never seat0). Returns `false` when there is nothing to remove.
pub(crate) fn remove_seat(state: &mut State, dispatcher: &mut Dispatcher, seat: SeatId) -> bool {
    if seat == SeatId::SEAT0 || !state.seats.contains(seat) {
        return false;
    }
    log::info!("removing seat {} ({seat:?})", state.seats[seat].name());
    // Devices go back through seat0 (Phase 11 adds the device move here).
    // From here on, focus normalization yields None for this seat.
    state.seats[seat].retiring = true;
    crate::input::gesture::abort_owned_swipe(state, dispatcher, seat);
    crate::input::gesture::cancel_pointer_gesture(
        state,
        dispatcher,
        seat,
        crate::seat::monotonic_time_msec(),
    );
    // Keys, buttons, drag, popup grab, interactive grab, pointer lock and
    // confine, keyboard and pointer focus (which also leaves text inputs).
    crate::seat::release_seat_input(state, dispatcher, seat);
    // Clipboard and primary selection: cancel the sources, publish "none".
    let serial = state.seats[seat].next_serial();
    if let Some(previous) = state.seats[seat].replace_selection_source(None, serial) {
        previous.cancelled(dispatcher);
    }
    state.seats[seat].publish_clipboard_selection(dispatcher, None);
    let serial = state.seats[seat].next_serial();
    if let Some(previous) = state.seats[seat].replace_primary_selection_source(None, serial) {
        previous.cancelled(dispatcher);
    }
    state.seats[seat].publish_primary_selection(dispatcher, None);
    // Data-control devices of this seat get `finished`.
    let mut clients: BTreeSet<ClientId> = BTreeSet::new();
    clients.extend(state.seats[seat].data_control_client_ids());
    clients.extend(state.seats[seat].ext_data_control_client_ids());
    for client_id in clients {
        dispatcher.dispatch_to(client_id, ClientAction::FinishSeatDataControlDevices { seat });
    }
    // Its input method becomes unavailable: release the keyboard grab and the
    // popups, then tell the input method client.
    crate::input::ime::release_keyboard_grab(state, dispatcher, seat, None);
    crate::input::ime::retire_input_method_popups(state, dispatcher, seat, None);
    if let Some(input_method) = state.seats[seat].ime.input_method() {
        state.seats[seat].ime.clear_input_method();
        dispatcher.dispatch_to(
            input_method.client_id(),
            ClientAction::InputMethodUnavailable { input_method },
        );
    }
    // Idle notifications of this seat never fire again.
    crate::wayland_objects::ext_idle_notification_v1::retire_seat(state, dispatcher, seat);
    // Its cursor disappears.
    let position = state.seats[seat].pointer_position();
    request_outputs_for_points(state, [position], dispatcher);
    if let Some(name) = state.seats[seat].global() {
        let _ = state.remove_global(name);
        dispatcher.dispatch(ClientManagerAction::RegistryGlobalRemoved { name: name.as_u32() });
    }
    state.seats.retire(seat);
    dispatcher.dispatch(ClientManagerAction::PurgeRetiredSeats);
    crate::capture::sync_activated_from_keyboard_focus(state, dispatcher);
    crate::ipc::mark_dirty(state, dispatcher);
    true
}
```

Replace the body of `insert_test_seat` (Phase 4) with
`self.insert(|id, serial| SeatState::new(id, name.to_string(), serial, crate::xkb::Xkb::new().create_keyboard_state()))`.

If `release_seat_input`'s `set_keyboard_focus(.., None)` does not already
reconfigure the previously focused window (it does: `reconfigure_activation_roots`
runs for the old focus), nothing else is needed for `activated`.

### Step 3: client and manager actions

`src/clients.rs`:
- `ClientManagerAction`: add `PurgeRetiredSeats,`; in `ClientManager::process`
  add the arm `PurgeRetiredSeats => state.seats.purge_retired(),`.
- `ClientAction`: add `FinishSeatDataControlDevices { seat: crate::seats::SeatId },`;
  in `Client::process` add the arm
  `FinishSeatDataControlDevices { seat } => self.finish_seat_data_control_devices(state, &mut dispatcher, seat),`
  and the method:

```rust
/// The seat of these devices was removed: `finished`, offers inert.
fn finish_seat_data_control_devices(
    &mut self,
    state: &mut State,
    dispatcher: &mut ClientDispatcher,
    seat: crate::seats::SeatId,
) {
    use crate::wayland_objects::{
        ext_data_control_offer_v1::inert_ext_data_control_offer,
        zwlr_data_control_offer_v1::inert_data_control_offer,
    };
    let devices: Vec<_> = self
        .iter_resolved_of::<crate::protocol_generated::ZwlrDataControlDeviceV1Id>(state)
        .collect();
    for device in devices {
        let finish = device
            .try_ref(state)
            .is_some_and(|device| device.seat() == seat && !device.is_inert());
        if !finish {
            continue;
        }
        let (offer, primary_offer) = {
            let device = device.ref_mut(state);
            device.finish(dispatcher);
            (device.take_selection_offer(), device.take_primary_offer())
        };
        if let Some(seat_state) = state.seats.get_mut(seat) {
            seat_state.unregister_data_control_device(device);
        }
        if let Some(offer) = offer {
            inert_data_control_offer(offer, state);
        }
        if let Some(offer) = primary_offer {
            inert_data_control_offer(offer, state);
        }
    }
    let devices: Vec<_> = self
        .iter_resolved_of::<crate::protocol_generated::ExtDataControlDeviceV1Id>(state)
        .collect();
    for device in devices {
        let finish = device
            .try_ref(state)
            .is_some_and(|device| device.seat() == seat && !device.is_inert());
        if !finish {
            continue;
        }
        let (offer, primary_offer) = {
            let device = device.ref_mut(state);
            device.finish(dispatcher);
            (device.take_selection_offer(), device.take_primary_offer())
        };
        if let Some(seat_state) = state.seats.get_mut(seat) {
            seat_state.unregister_ext_data_control_device(device);
        }
        if let Some(offer) = offer {
            inert_ext_data_control_offer(offer, state);
        }
        if let Some(offer) = primary_offer {
            inert_ext_data_control_offer(offer, state);
        }
    }
}
```
(`finish`, `take_selection_offer`, `take_primary_offer`, `is_inert` are the
methods `wl_seat.rs` `finish_data_control_devices` already calls on both
device types.)

- `ClientAction`: add `InputMethodUnavailable { input_method: Resolved<crate::protocol_generated::ZwpInputMethodV2Id> },`
  and in `Client::process` the arm
  ```rust
  InputMethodUnavailable { input_method } => {
      if let Some(object) = input_method.try_ref_mut(state) {
          object.make_inert();
          object.send_unavailable(&mut dispatcher);
      }
  }
  ```
  with, in `src/wayland_objects/zwp_input_method_v2.rs`,
  `pub(crate) fn make_inert(&mut self) { self.inert = true; }` next to
  `set_active` (the field `inert` is the one `new(.., inert)` sets). If
  `send_unavailable` is private, make it `pub(crate)`.

`src/globals.rs` and `src/clients.rs`, the registry race. A seat created and
removed before the client manager broadcasts `RegistryGlobalAdded` has a
name that `withdraw` already dropped (no registry was offered it).
`handle_registry_global_added` would still send `global` for it (an unknown
name is not "hidden", and `note_offer` ignores it), no `global_remove` would
ever follow, and a bind would kill the client. Add to `impl Globals`:
```rust
/// Known and not withdrawn.
pub fn is_live(&self, name: GlobalName) -> bool {
    self.slots_by_name.contains_key(&name) && !self.removed.contains(&name)
}
```
and make the first statements of `Client::handle_registry_global_added`
(after `let global_name = ...;`):
```rust
if !state.globals.is_live(global_name) {
    // Withdrawn before this broadcast reached the client: never announce it.
    return;
}
```

This changes one existing behavior on purpose: a global that vanished
before the broadcast is no longer announced to normal clients either. Update
the test `a_hidden_interface_announced_for_a_vanished_global_is_not_sent_to_a_sandboxed_client`
in `src/wayland_objects/wl_registry.rs` (around line 455): rename it to
`a_vanished_global_is_never_announced`, keep the sandboxed assertions, and
change the normal-client assertion
`assert!(sent(&normal_dispatcher, "zwlr_gamma_control_manager_v1"));` (and
an `offered(&normal, ..)` assertion if the test has one) to its negation
(`assert!(!sent(..))`, `assert!(!offered(..))`).

`src/wayland_objects/ext_idle_notification_v1.rs`:

```rust
/// `seat` was removed: its notifications stop and are forgotten.
pub(crate) fn retire_seat(state: &mut State, dispatcher: &mut Dispatcher, seat: SeatId) {
    let object_ids: Vec<ObjectId> = state
        .idle_notifications
        .iter()
        .map(|notification| notification.object_id())
        .collect();
    let mut retired = Vec::new();
    for object_id in object_ids {
        let Some(mut notification) = state
            .objects
            .try_grab_object::<ExtIdleNotificationV1>(object_id)
        else {
            continue;
        };
        if notification.seat_id() == seat {
            notification.release_deadline(dispatcher);
            retired.push(object_id);
        }
    }
    state
        .idle_notifications
        .retain(|notification| !retired.contains(&notification.object_id()));
}
```

Dead-seat guards on the entry points. Add
`if !state.seats.contains(seat) { return; }` (or `return false;` /
`return None;` where the function returns a value) as the first statement
of: `handle_pointer_motion`, `handle_pointer_motion_absolute_at`,
`handle_pointer_button_at`, `handle_pointer_scroll`, `handle_keyboard_key_at`
(`src/seat.rs`), `set_keyboard_focus_with_snapshot` and
`refresh_pointer_focus_at` (`src/input/focus.rs`), `cancel_active_drag`
(`src/seat.rs`), `maybe_activate_pointer_lock` and
`maybe_activate_pointer_confine`, and `note_seat_activity`
(`src/seats.rs`; put the guard before `note_real_input`). Every one of them
is only ever called with a live seat in production; the guard keeps a stale
id from writing into the tombstone. `remove_seat` runs `release_seat_input`
while the seat is still live, so the guard does not skip that cleanup.

Xwayland (decided with the user): extra `wl_seat` globals are not hidden
from Xwayland, as in jay. Xwayland may bind every seat; tema still drives X
keyboard focus, X selections and the X cursor from seat0 only (D10).

### Tests (`src/seats.rs` `mod tests`)

Use `crate::test_support::state_for_tests()` and `Dispatcher::default()`.

- `create_seat_adds_a_live_named_seat_and_a_global`: `create_seat(&mut state, &mut d, "seat1", SeatOrigin::Ipc)`
  returns `Ok(id)`; `state.seats.by_name("seat1") == Some(id)`;
  `state.seats.ids() == vec![SeatId::SEAT0, id]`; `state.seats[id].global()` is
  `Some`; `state.globals.iter().filter(|(_, g)| g.interface().0 == "wl_seat").count() == 2`;
  one `ClientManagerAction::RegistryGlobalAdded { interface, .. }` with
  `interface == "wl_seat"` is queued
  (`d.test_count_queued_action::<ClientManagerAction>(|a| matches!(a, ClientManagerAction::RegistryGlobalAdded { interface, .. } if interface == "wl_seat"))`).
- `create_seat_rejects_bad_and_taken_names`: `""`, `"a b"`, a 33-byte name
  give `InvalidName`; `"seat0"` and a second `"seat1"` give `NameTaken`.
- `remove_seat_withdraws_the_global_and_keeps_state_until_purged`: create
  seat1, `remove_seat` returns `true`; `!state.seats.contains(id)`;
  `state.seats.get(id).is_some()`; `RegistryGlobalRemoved` and
  `PurgeRetiredSeats` are queued in that order
  (`d.test_queued_positions::<ClientManagerAction>(..)` as other tests use
  it); `state.seats.purge_retired()` then `state.seats.get(id).is_none()`.
- `remove_seat_refuses_seat0_and_unknown_ids`.
- `remove_seat_clears_keyboard_focus`: map a window with the helpers of
  `src/input/focus.rs` tests (copy `insert_root`), focus it on seat1,
  `remove_seat`; assert `state.seats.get(seat1).unwrap().keyboard_focus().is_none()`
  and `!state.window_focused_by_any_seat(window)`.
- `a_new_seat_shares_the_serial_counter`: after `create_seat`,
  `let a = state.seats.seat0.next_serial(); let b = state.seats[id].next_serial();`
  then `assert!(b > a)`.
- `create_then_remove_in_one_turn_is_never_announced` (in
  `src/wayland_objects/wl_registry.rs` tests, next to
  `a_vanished_global_is_never_announced`, whose private helpers `registry`,
  `sent` and `offered` it uses):
  `create_seat` then `remove_seat` with one `Dispatcher`, without running
  the queue; then process `ClientAction::RegistryGlobalAdded { name, interface: "wl_seat".into(), version }`
  for the new seat's global name on that client; assert
  `!state.globals.is_live(GlobalName::from_raw(name))` and that no
  `IoUringAction::Sendmsg` was queued for it.
- `requests_on_objects_of_a_removed_seat_do_not_panic` (`src/seats.rs`):
  create seat1, `remove_seat`, `state.seats.purge_retired()`; then call with
  `seat1`: `handle_keyboard_key(.., seat1, 30, 1, 1)`,
  `handle_pointer_motion(.., seat1, 5.0, 5.0, 5.0, 5.0, 1, 1000)`,
  `handle_pointer_button(.., seat1, 0x110, 1, 2)`,
  `set_keyboard_focus(.., seat1, None)`, `cancel_active_drag(.., seat1, None)`,
  `crate::input::pointer_lock::maybe_activate_pointer_lock(.., seat1)`,
  `crate::seats::note_seat_activity(.., seat1, Instant::now())`; nothing
  panics and `state.seats.seat0` is unchanged (compare its `pointer_position()`
  and `keyboard_focus()` before and after).
- One test per object file, each named `<request>_on_a_removed_seat_is_ignored`
  and built with that file's existing test fixture, the object created for
  `SeatId::TOMBSTONE` (`.on_seat(SeatId::TOMBSTONE)`, or a `wl_seat` from the
  `#[cfg(test)] WlSeat::new_on(id, SeatId::TOMBSTONE)` constructor of Phase 7):
  `wl_data_device.rs` (`set_selection`, `start_drag`),
  `zwp_primary_selection_device_v1.rs` (`set_selection`),
  `zwlr_data_control_device_v1.rs` (`set_selection`),
  `wp_cursor_shape_device_v1.rs` (`set_shape` on a pointer of that seat),
  `zwp_relative_pointer_manager_v1.rs` (`get_relative_pointer`),
  `zwp_pointer_constraints_v1.rs` (`lock_pointer`),
  `zwp_text_input_v3.rs` (`enable` + `commit`),
  `zwlr_virtual_pointer_v1.rs` (`motion`, `button`),
  `zwp_virtual_keyboard_v1.rs` (`key`),
  `xdg_surface.rs` (`xdg_toplevel.move` with that `wl_seat`),
  `xdg_popup.rs` (`grab` with that `wl_seat`). Each asserts no panic and no
  change to `state.seats.seat0` (focus, selection, pointer position, active
  drag, as relevant). If a file has no fixture that can send the request,
  write the test against the request's handler function directly; if that is
  not possible either, stop and report. Every one of these tests, and
  `requests_on_objects_of_a_removed_seat_do_not_panic`, ends with
  `assert!(state.seats.tombstone_is_pristine());`: a dead-seat path must
  return (after `state.seats.contains(seat)` is false) before it writes any
  seat state. If one of these assertions fails, the fix is limited to the
  guard this plan already specifies for that request: `WlDataDevice`
  `set_selection` / `start_drag` and the three other device objects
  (`contains(device.seat())` early return, Phase 8 Step 3 and Phase 5 row
  `start_drag`), `wp_cursor_shape_device_v1` / `zwp_relative_pointer_manager_v1` /
  `zwp_pointer_constraints_v1` (`seat_of_wl_pointer` returns `None`, Phase 6
  Steps 3-4), `ZwpTextInputV3::commit` (Phase 7 Step 3),
  `ZwlrVirtualPointerV1::accepts_input` (Phase 9b), `ZwpVirtualKeyboardV1`
  (Phase 7 Step 3), `xdg_toplevel.move` (`seat_of_wl_seat`, Phase 5) and
  `request_popup_grab` (Phase 5), plus the entry-point guards listed above in
  this phase. If that guard is in place and the assertion still fails, stop
  and report; do not add other edits and do not weaken the assertion.
- `removing_a_seat_makes_its_input_method_unavailable`: with the fixture of
  `src/wayland_objects/zwp_input_method_v2.rs` tests, bind an input method on
  seat1 (`WlSeat::new_on`), `remove_seat(seat1)`, drain; the input method got
  `unavailable` (opcode 6) and a later `commit` on it is ignored.

**Done when** (first run `SRC=$(git ls-files -- 'src/*.rs' | grep -v '^src/protocol_generated.rs$')` and `cargo fmt`): build and tests pass.

**Commit:**
```
Add create_seat and remove_seat with dynamic wl_seat globals

A created seat gets its own wl_seat global announced to every client.
Removing a seat releases its input, grabs, drags, focus and selections,
finishes its data-control devices, stops its idle notifications,
withdraws its global and drops its state after queued events.
```

---
## Phase 11: device assignment (`[[seat]]` config, routing, reload)

**Goal:** every libinput device belongs to a seat. `[[seat]]` tables in
`config.toml` assign devices by name, sysname or `ID_PATH`; unmatched
devices go to seat0; startup and every reload create configured seats,
re-match every device and remove `Config` seats that left the config.
libinput events are delivered to the device's seat.

### Step 1: config (`src/config.rs`)

```rust
/// Identity of one input device, used to match `[[seat]]` rules.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InputDeviceInfo {
    /// libinput device name, for example "Logitech USB Receiver".
    pub name: String,
    /// Kernel node name, for example "event7".
    pub sysname: String,
    /// udev `ID_PATH`, absent for virtual devices.
    pub id_path: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SeatConfig {
    pub name: String,
    pub devices: Vec<DeviceMatch>,
}

/// Every field that is set must equal the device's value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceMatch {
    pub name: Option<String>,
    pub sysname: Option<String>,
    pub id_path: Option<String>,
}

impl DeviceMatch {
    pub fn matches(&self, info: &InputDeviceInfo) -> bool {
        self.name.as_ref().is_none_or(|name| *name == info.name)
            && self.sysname.as_ref().is_none_or(|sysname| *sysname == info.sysname)
            && self
                .id_path
                .as_ref()
                .is_none_or(|id_path| info.id_path.as_ref() == Some(id_path))
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SeatConfigFile {
    name: String,
    #[serde(default)]
    devices: Vec<DeviceMatchFile>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct DeviceMatchFile {
    name: Option<String>,
    sysname: Option<String>,
    id_path: Option<String>,
}
```

(`Option::is_none_or` is already used in this crate, for example in
`src/state.rs`; if the toolchain rejects it, use `map_or(true, ...)`.)

- `ConfigFile` gets `seat: Vec<SeatConfigFile>,` (the TOML key is `seat`, an
  array of tables `[[seat]]`; the struct already has `#[serde(default)]`).
- `RuntimeConfig` gets `pub seats: Vec<SeatConfig>,` (empty in
  `Default`/`defaults_with_path`).
- In `RuntimeConfig::compile`, before building `Self`:
  ```rust
  let mut seats = Vec::with_capacity(parsed.seat.len());
  let mut seen_seats = BTreeSet::new();
  for seat in parsed.seat {
      if !crate::seats::validate_seat_name(&seat.name) {
          bail!("invalid seat name `{}`: use 1 to 32 characters from A-Z a-z 0-9 _ -", seat.name);
      }
      if !seen_seats.insert(seat.name.clone()) {
          bail!("duplicate [[seat]] `{}`", seat.name);
      }
      let mut devices = Vec::with_capacity(seat.devices.len());
      for device in seat.devices {
          if device.name.is_none() && device.sysname.is_none() && device.id_path.is_none() {
              bail!("a device rule of seat `{}` names no name, sysname or id_path", seat.name);
          }
          devices.push(DeviceMatch {
              name: device.name,
              sysname: device.sysname,
              id_path: device.id_path,
          });
      }
      seats.push(SeatConfig { name: seat.name, devices });
  }
  ```
  and put `seats` into the returned `RuntimeConfig`.
- Add:
  ```rust
  impl RuntimeConfig {
      /// First `[[seat]]` (file order) with a matching rule, else seat0.
      pub fn seat_name_for_device(&self, info: &InputDeviceInfo) -> &str {
          self.seats
              .iter()
              .find(|seat| seat.devices.iter().any(|rule| rule.matches(info)))
              .map(|seat| seat.name.as_str())
              .unwrap_or(crate::seats::SEAT0_NAME)
      }

      /// Seat names the config asks for, without seat0.
      pub fn configured_seat_names(&self) -> Vec<String> {
          self.seats
              .iter()
              .map(|seat| seat.name.clone())
              .filter(|name| name != crate::seats::SEAT0_NAME)
              .collect()
      }
  }
  ```

`config.toml.example`: append

```toml

# Seats. Every seat has its own wl_seat, cursor, keyboard focus, clipboard and
# primary selection; all seats share the windows and workspaces. A device goes
# to the first [[seat]] (in file order) with a matching rule, or to "seat0".
# A rule matches when every key it names equals the device's value exactly:
#   name    - libinput device name (`libinput list-devices`, `temactl seats`)
#   sysname - kernel node name under /dev/input, for example "event7"
#   id_path - udev ID_PATH (`udevadm info /dev/input/event7 | grep ID_PATH`)
# A seat listed here exists even with no device. Removing it and reloading
# removes it. `temactl move-device DEVICE SEAT` moves a device at runtime.
# An IPC move is remembered per (sysname, name) across device re-open and
# reloads; a change to [[seat]] clears it and the rules win.
# Names: 1 to 32 characters from A-Z a-z 0-9 _ -.
# [[seat]]
# name = "seat1"
# devices = [
#   { name = "Logitech USB Receiver" },
#   { sysname = "event7" },
#   { id_path = "pci-0000:00:14.0-usb-0:3:1.0" },
# ]
```

### Step 2: devices know their seat (`src/libinput.rs`)

`Input` keeps its libinput handle in an `Option` so unit tests can build
inputs without libinput (the handle is always `Some` in the compositor):

```rust
pub struct Input {
    /// `None` only for inputs built by `Input::test_new`.
    device: Option<input::Device>,
    devnum: u64,
    info: crate::config::InputDeviceInfo,
    pointer: bool,
    keyboard: bool,
    seat: crate::seats::SeatId,
}

impl Input {
    pub(crate) fn info(&self) -> &crate::config::InputDeviceInfo {
        &self.info
    }

    pub(crate) fn has_pointer(&self) -> bool {
        self.pointer
    }

    pub(crate) fn has_keyboard(&self) -> bool {
        self.keyboard
    }

    pub(crate) fn seat(&self) -> crate::seats::SeatId {
        self.seat
    }

    pub(crate) fn set_seat(&mut self, seat: crate::seats::SeatId) {
        self.seat = seat;
    }

    #[cfg(test)]
    pub(crate) fn test_new(
        info: crate::config::InputDeviceInfo,
        pointer: bool,
        keyboard: bool,
        seat: crate::seats::SeatId,
    ) -> Self {
        Self { device: None, devnum: 0, info, pointer, keyboard, seat }
    }
}
```

The two `self.libinput.path_remove_device(input.device);` calls (in
`quiesce_device` and `Stop`) become
`if let Some(device) = input.device { self.libinput.path_remove_device(device); }`.

In `add_device`, after `path_add_device` succeeded:

```rust
let info = crate::config::InputDeviceInfo {
    name: device.name().to_string(),
    sysname: device.sysname().to_string(),
    id_path: udev::Device::from_devnum(udev::DeviceType::Character, devnum as libc::dev_t)
        .ok()
        .and_then(|udev_device| {
            udev_device
                .property_value("ID_PATH")
                .and_then(|value| value.to_str())
                .map(str::to_string)
        }),
};
let pointer = device.has_capability(input::DeviceCapability::Pointer);
let keyboard = device.has_capability(input::DeviceCapability::Keyboard);
let seat = crate::seats::seat_for_device(state, dispatcher, &info);
log::info!("input device {:?} ({}) on seat {}", info.name, info.sysname, state.seats[seat].name());
if pointer {
    state.seats[seat].pointer_devices += 1;
}
let input_id = state.inputs.insert(Input { device: Some(device), devnum, info, pointer, keyboard, seat });
```

`quiesce_device(&mut self, state, devnum)` becomes
`quiesce_device(&mut self, state: &mut State, dispatcher: &mut Dispatcher, devnum: u64)`;
its only caller, the `Quiesce` arm, passes its `dispatcher`. Where an `Input` is removed
(`quiesce_device` and `Stop`), after `state.inputs.remove(input_id)` returned
it, add
```rust
if input.pointer && state.seats.contains(input.seat) {
    let seat_state = &mut state.seats[input.seat];
    seat_state.pointer_devices = seat_state.pointer_devices.saturating_sub(1);
    if !seat_state.has_pointer() {
        // Its cursor disappears (Phase 12 stops drawing it): repaint there.
        let position = seat_state.pointer_position();
        crate::drm::request_outputs_for_points(state, [position], dispatcher);
    }
}
```
(in `Stop`, skip the `request_outputs_for_points` line: the compositor is
stopping).

`src/seats.rs`: `Seats` gets the field
```rust
/// IPC `move_device` choices: (sysname, libinput name) -> seat name. They
/// survive a device re-open (VT switch, resume, replug) and config reloads
/// that leave `[[seat]]` unchanged; a change of `[[seat]]` clears them.
pub(crate) device_overrides: BTreeMap<(String, String), String>,
```
(`BTreeMap::new()` in `Seats::new`), and:

```rust
use crate::{config::InputDeviceInfo, state::InputId};

/// Seat name a device should be on: an IPC override, else its `[[seat]]`
/// rule, else seat0.
fn wanted_seat_name(state: &State, info: &InputDeviceInfo) -> (String, SeatOrigin) {
    let key = (info.sysname.clone(), info.name.clone());
    match state.seats.device_overrides.get(&key) {
        Some(name) => (name.clone(), SeatOrigin::Ipc),
        None => (state.config.seat_name_for_device(info).to_string(), SeatOrigin::Config),
    }
}

/// Seat for a device that just appeared. A missing seat is created (origin
/// `Ipc` for an override, `Config` for a rule).
pub(crate) fn seat_for_device(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    info: &InputDeviceInfo,
) -> SeatId {
    let (name, origin) = wanted_seat_name(state, info);
    if let Some(seat) = state.seats.by_name(&name) {
        return seat;
    }
    create_seat(state, dispatcher, &name, origin).unwrap_or(SeatId::SEAT0)
}

/// Move one device to `seat`. Keys and buttons held on the old seat are
/// released (tema tracks pressed keys per seat, not per device).
pub(crate) fn move_input_to_seat(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    input: InputId,
    seat: SeatId,
) {
    let Some((old, pointer)) = state
        .inputs
        .try_get(input)
        .map(|input| (input.seat(), input.has_pointer()))
    else {
        return;
    };
    if old == seat || !state.seats.contains(seat) {
        return;
    }
    if state.seats.contains(old) {
        crate::seat::release_pressed_input(state, dispatcher, old);
    }
    if pointer {
        if state.seats.contains(old) {
            let old_seat = &mut state.seats[old];
            old_seat.pointer_devices = old_seat.pointer_devices.saturating_sub(1);
            let position = old_seat.pointer_position();
            request_outputs_for_points(state, [position], dispatcher);
        }
        state.seats[seat].pointer_devices += 1;
        let position = state.seats[seat].pointer_position();
        request_outputs_for_points(state, [position], dispatcher);
    }
    if let Some(input) = state.inputs.try_get_mut(input) {
        input.set_seat(seat);
    }
    log::info!("input device moved to seat {}", state.seats[seat].name());
    crate::ipc::mark_dirty(state, dispatcher);
}

/// Startup and reload: create configured seats, re-match every device,
/// remove `Config` seats the config no longer names. `seat_rules_changed`
/// is true when `[[seat]]` differs from the previous config; then the IPC
/// overrides are dropped and the config wins.
pub(crate) fn apply_seat_config(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat_rules_changed: bool,
) {
    if seat_rules_changed {
        state.seats.device_overrides.clear();
    }
    let wanted = state.config.configured_seat_names();
    for name in &wanted {
        match state.seats.by_name(name) {
            // A seat made by IPC under a name the config now lists becomes a
            // config seat (a later config without it removes it).
            Some(seat) => {
                if state.seats[seat].origin() == SeatOrigin::Ipc {
                    state.seats[seat].set_origin(SeatOrigin::Config);
                }
            }
            None => {
                if let Err(error) = create_seat(state, dispatcher, name, SeatOrigin::Config) {
                    log::warn!("cannot create configured seat {name}: {error:?}");
                }
            }
        }
    }
    let inputs: Vec<(InputId, (String, SeatOrigin))> = state
        .inputs
        .iter()
        .map(|(id, input)| (id, wanted_seat_name(state, input.info())))
        .collect();
    for (input, (name, origin)) in inputs {
        let seat = match state.seats.by_name(&name) {
            Some(seat) => seat,
            None => create_seat(state, dispatcher, &name, origin).unwrap_or(SeatId::SEAT0),
        };
        move_input_to_seat(state, dispatcher, input, seat);
    }
    let stale: Vec<SeatId> = state
        .seats
        .ids()
        .into_iter()
        .filter(|seat| {
            state.seats[*seat].origin() == SeatOrigin::Config
                && !wanted.iter().any(|name| name == state.seats[*seat].name())
        })
        .collect();
    for seat in stale {
        remove_seat(state, dispatcher, seat);
    }
}
```

At the top of `remove_seat` (Phase 10), right after the `contains` check,
add the device move:
```rust
let inputs: Vec<InputId> = state
    .inputs
    .iter()
    .filter(|(_, input)| input.seat() == seat)
    .map(|(id, _)| id)
    .collect();
for input in inputs {
    move_input_to_seat(state, dispatcher, input, SeatId::SEAT0);
}
```

`src/seat.rs`, next to `release_seat_input`:

```rust
/// Release every key and button `seat` holds, keeping its focus.
pub(crate) fn release_pressed_input(state: &mut State, dispatcher: &mut Dispatcher, seat: SeatId) {
    let now = InputTime::now();
    let keys = state.seats[seat].keyboard.pressed_keys().to_u32s();
    let buttons: Vec<u32> = state.seats[seat].pressed_buttons.keys().copied().collect();
    for key in keys {
        handle_keyboard_key_at(state, dispatcher, seat, key, 0, now);
    }
    for button in buttons {
        handle_pointer_button_at(state, dispatcher, seat, button, 0, now);
    }
}
```

(`IndexMap::iter` yields `(InputId, &Input)`; `try_get` / `try_get_mut` are
the `IndexMap` accessors of `src/indexmap.rs`; `InputId` is
`crate::state::InputId`.)

### Step 3: deliver events to the device's seat

`src/libinput.rs`, in `impl Libinput`:

```rust
/// Seat of the device that produced `event`; seat0 when unknown.
fn seat_for_event(&self, state: &State, event: &input::Event) -> crate::seats::SeatId {
    let device = event.device();
    self.inputs
        .iter()
        .find_map(|input_id| {
            state
                .inputs
                .try_get(*input_id)
                .filter(|input| input.device.as_ref() == Some(&device))
                .map(|input| input.seat)
        })
        .filter(|seat| state.seats.contains(*seat))
        .unwrap_or(crate::seats::SeatId::SEAT0)
}
```

In the `Event` arm, the loop becomes
`while let Some(event) = self.next_event() { let seat = self.seat_for_event(state, &event); match event { ... } }`
(hand edit). Then, in this order:

```sh
SRC=$(git ls-files -- 'src/*.rs' | grep -v '^src/protocol_generated.rs$')
python3 /tmp/tema_ms_tool.py convert src/libinput.rs deliver_wheel_scroll deliver_smooth_scroll deliver_pointer_scroll deliver_gesture
perl -0777 -pi -e 's/(?<![.\w])(?<!fn )\b(deliver_wheel_scroll|deliver_smooth_scroll|deliver_pointer_scroll|deliver_gesture)\(\s*([^,()]+?)\s*,\s*([^,()]+?)\s*([,)])(?!\s*(?:[\w.]*\.)?seat(?:_id)?\b|\s*crate::seats::|\s*SeatId::)/$1($2, $3, crate::seats::SeatId::SEAT0$4/g' src/libinput.rs
python3 /tmp/tema_ms_tool.py r3 src/libinput.rs
# The Event arm lives in `process`, which has no seat parameter: replace its
# placeholders with the loop's `seat` (only between `Event => {` and `OpenInput {`).
perl -0777 -pi -e 's{(\n\s*Event => \{.*?\n\s*OpenInput \{)}{ (my $b = $1) =~ s/crate::seats::SeatId::SEAT0/seat/g; $b }se' src/libinput.rs
cargo fmt
```

`convert` puts `seat` after `dispatcher` in the four `deliver_*` functions
and turns the placeholders inside them (in the `handle_pointer_scroll` and
gesture-handler calls) into `seat`. After this, the `Event` arm passes `seat`
to `record_real_input`, `seat::handle_pointer_motion`,
`seat::handle_pointer_motion_absolute_at`, `seat::handle_pointer_button_at`,
`seat::handle_keyboard_key_at` and the four `deliver_*` calls. Their
`InputTime` arguments from the timestamps plan stay as they are. Check with
`rg -n 'SeatId::SEAT0' src/libinput.rs` (see "Done when").
`output_power::wake_on_input` stays global.

### Step 4: when the rules run

- `src/libinput.rs` `Start` arm: before `self.dispatch_poll_libinput(dispatcher);`
  call `crate::seats::apply_seat_config(state, dispatcher, false);`
  (configured seats exist from startup, before any device opens).
- `src/config.rs` `reload_from_disk`: after `apply_output_settings(state, dispatcher);`
  call `crate::seats::apply_seat_config(state, dispatcher, previous_config.seats != state.config.seats);`
  (`previous_config` is the clone `reload_from_disk` already keeps, around
  `src/config.rs:1693`).
- `src/config.rs` `execute_action`, `ReloadConfig` arm: add the comment
  `// A reload may remove the seat whose key triggered it. Safe: remove_seat
  // retires the state and handle_keyboard_key keeps indexing the retired seat
  // until PurgeRetiredSeats runs from the queue.`

### Tests

`src/config.rs` tests:
- `seat_rules_parse_and_match_in_file_order`: build the config with
  `RuntimeConfig::parse_for_test(toml_text, &Xkb::new())` (the existing test
  helper in `src/config.rs`) with two `[[seat]]` tables (`seat1` matching `{ sysname = "event7" }`, `seat2`
  matching `{ name = "Kbd" }`); assert
  `seat_name_for_device(&InputDeviceInfo { name: "Kbd".into(), sysname: "event7".into(), id_path: None })`
  is `"seat1"`, `{ name: "Kbd", sysname: "event9" }` is `"seat2"`, and
  `{ name: "Mouse", sysname: "event3" }` is `"seat0"`.
- `id_path_rule_needs_an_id_path`: a rule `{ id_path = "x" }` does not match
  a device with `id_path: None`.
- `seat_rules_reject_bad_names_empty_rules_and_duplicates`: three configs,
  each fails `compile` with the message above.
- `example_config_ships_three_finger_workspace_swipes` keeps passing (the
  example's seat section is commented out).

`src/seats.rs` tests (inputs from `Input::test_new`, inserted with
`state.inputs.insert(..)`; `info(name, sysname)` is a local helper building
an `InputDeviceInfo` with `id_path: None`):
- `apply_seat_config_creates_and_removes_config_seats`: set
  `state.config.seats = vec![SeatConfig { name: "seat1".into(), devices: vec![] }]`,
  `apply_seat_config(.., true)`; `by_name("seat1")` is `Some` with origin
  `Config`; set `state.config.seats = vec![]`, `apply_seat_config(.., true)`;
  `by_name("seat1")` is `None`.
- `apply_seat_config_keeps_ipc_seats`: a seat made with
  `create_seat(.., "desk", SeatOrigin::Ipc)` survives `apply_seat_config(.., true)`
  with an empty config.
- `a_config_name_adopts_an_ipc_seat`: `create_seat(.., "desk", Ipc)`, then a
  config listing `desk`, `apply_seat_config(.., true)`: the same id, origin
  `Config`.
- `rules_move_a_device_and_count_its_pointer`: an `Input::test_new(info("Mouse", "event3"), true, false, SeatId::SEAT0)`;
  config `seat1` with `{ sysname = "event3" }` as a `SeatConfig`;
  `apply_seat_config(.., true)`; the input's `seat()` is seat1,
  `state.seats[seat1].pointer_devices == 1`, seat0's is 0.
- `an_ipc_move_survives_a_reopen_and_an_unrelated_reload`: no `[[seat]]`;
  insert the mouse input on seat0; `move_device_by_name(.., "event3", "desk")`
  (Phase 13 adds it; until then call `move_input_to_seat` and insert
  `("event3", "Mouse") -> "desk"` into `device_overrides` by hand, then
  switch to `move_device_by_name` in Phase 13). Simulate a re-open: remove
  the input (`state.inputs.remove(id)`), check
  `seat_for_device(.., &info("Mouse", "event3"))` returns `desk`, then insert
  it again with `Input::test_new(info("Mouse", "event3"), true, false, SeatId::SEAT0)`
  and call `apply_seat_config(.., false)`: the input ends on `desk`.
- `a_seat_rule_change_drops_ipc_overrides`: same start, then a config whose
  `[[seat]]` differs and `apply_seat_config(.., true)`: `device_overrides` is
  empty and the input follows the new rules.

**Done when** (first run `SRC=$(git ls-files -- 'src/*.rs' | grep -v '^src/protocol_generated.rs$')` and `cargo fmt`): build and tests pass; `rg -n 'SeatId::SEAT0' src/libinput.rs`
prints only the fallback in `seat_for_event`.

**Commit:**
```
Assign input devices to seats from [[seat]] config rules

Devices match [[seat]] rules by libinput name, sysname or udev ID_PATH,
first match wins, otherwise seat0. Configured seats exist from startup
and follow config reloads. libinput events go to their device's seat.
```

---
## Phase 12: a cursor and drag icon for every seat

**Goal:** seat0 keeps the hardware cursor plane and its software fallback.
Every other live seat with `has_pointer()` gets its cursor composited into
the frame as overlay scene items, on both renderers (they draw the same
`SceneItem`s). Drag icons are drawn for every seat. Cursor surfaces of every
seat get `wl_surface.enter/leave`.

### Step 1: per-seat cursor collectors (`src/drm.rs`)

```sh
python3 /tmp/tema_ms_tool.py convert src/drm.rs collect_named_cursor_render_item collect_cursor_surface_snapshots collect_software_cursor_items build_surface_cursor_plane_request build_cursor_plane_request collect_dnd_render_items
perl -0777 -pi -e 's/(?<![.\w])(?<!fn )\b(collect_named_cursor_render_item|collect_cursor_surface_snapshots|collect_software_cursor_items|build_surface_cursor_plane_request|build_cursor_plane_request|collect_dnd_render_items)\(\s*([^,()]+?)\s*([,)])(?!\s*(?:[\w.]*\.)?seat(?:_id)?\b|\s*crate::seats::|\s*SeatId::)/$1($2, crate::seats::SeatId::SEAT0$3/g' src/drm.rs src/drm/render_planner.rs
cargo fmt
python3 /tmp/tema_ms_tool.py r3 src/drm.rs src/drm/render_planner.rs
```

(`ms_tool.py` puts `seat` right after `state`; none of these take a
dispatcher.)

IME popups of every seat: `collect_input_popup_render_items` (around
`src/drm.rs:10338`) reads `state.seats.seat0.ime.input_popups()`. Replace
that line with
```rust
let popups: Vec<_> = state
    .seats
    .iter()
    .flat_map(|(_, seat)| seat.ime.input_popups().iter().copied())
    .collect();
```
(`input_popup_visible` already finds the popup's own seat, Phase 7;
`InputPopupRecord` is `Copy`.) No seat parameter is needed.

In `collect_dnd_render_items`, the line
`} else if state.active_output_id() != Some(output_id) {` becomes
`} else if state.active_output_id_for_seat(seat) != Some(output_id) {`.

The cursor plane stays seat0's: the call in the output-view function
(`let cursor_request = build_cursor_plane_request(state, ..., output_id, frame_time_msec);`)
and `capture_cursor_overlay` pass `SeatId::SEAT0` (write it as
`SeatId::SEAT0` with `use crate::seats::SeatId;`), and the
`collect_software_cursor_items` call right after it passes `SeatId::SEAT0`
too.

### Step 2: drag icons of every seat

In `collect_overlay_render_items`, the `collect_dnd_render_items(...)` call
inside the `append_overlay_items` closure becomes:

```rust
for seat in state.seats.ids() {
    collect_dnd_render_items(
        state,
        seat,
        drm_id,
        drm_crtc_id,
        output_id,
        output_bounds,
        items,
        retired_candidates,
    );
}
```

### Step 3: which seats draw a cursor

`src/drm.rs`, a pure function (unit-testable without a DRM device):

```rust
/// Seats whose cursor is composited into frames (never on the cursor plane):
/// every live seat except seat0 that has a pointer device or a virtual
/// pointer and a visible cursor.
pub(crate) fn secondary_cursor_seats(state: &crate::state::State) -> Vec<SeatId> {
    state
        .seats
        .iter()
        .filter(|(seat, seat_state)| {
            *seat != SeatId::SEAT0 && seat_state.has_pointer() && seat_state.cursor_is_visible()
        })
        .map(|(seat, _)| seat)
        .collect()
}

/// seat0 draws its cursor (plane or software) unless it has neither a
/// pointer device nor a virtual pointer while some libinput pointer device
/// exists (all mice were moved to other seats). With no pointer device at
/// all (nested sessions, tests) it draws as today.
pub(crate) fn seat0_draws_cursor(state: &crate::state::State) -> bool {
    state.seats[SeatId::SEAT0].has_pointer()
        || !state.inputs.iter().any(|(_, input)| input.has_pointer())
}
```

In the output-view function, when `!seat0_draws_cursor(state)`, skip
`build_cursor_plane_request` (use `None`) and pass an empty
`software_cursor_items` (`(Vec::new(), None)` instead of calling
`collect_software_cursor_items`); `capture_cursor_overlay` returns `None` in
that case too.

### Step 4: other seats' cursors in the frame

Secondary cursors get their own scene key, so the scene diff tells them
apart from seat0's software cursor. `enum SceneItemKey` (`src/drm.rs:774`)
gains `SeatCursor(u32, u32)` (the seat id's `as_u32()` and the item's index
among that seat's cursor items). In `scene_blocks_tearing`, add the arm
`SceneItemKey::SeatCursor(..) => true`.
Consequences, documented in a comment above `append_secondary_seat_cursors`:
on an output showing another seat's cursor, tearing is off and direct
scanout is not used (an overlay item sits above the content), and a
cursor appearing or disappearing changes the scene's key order, which
`scene_change_damage` treats as a full redraw of that output.

Named-cursor textures of secondary seats are cached per DRM device, so a
still cursor is not re-uploaded every frame. In `pub struct Drm`, right after
`single_pixel_textures` (it must drop before `renderer`), add
```rust
/// Named-cursor textures of seats other than seat0, by (seat id, output
/// scale in 1/120). The scale is in the key so two outputs of one GPU with
/// different scales do not re-upload every frame.
seat_cursor_textures:
    BTreeMap<(u32, u32), (crate::cursor::CursorImageContentKey, Rc<dyn Texture>)>,
```
(`BTreeMap::new()` where `Drm` is built), and in `impl Drm`:
```rust
pub(crate) fn forget_seat_cursor(&mut self, seat: SeatId) {
    if !self.seat_cursor_textures.keys().any(|(id, _)| *id == seat.as_u32()) {
        return;
    }
    // A GLES texture must be deleted with this device's context current
    // (`requires_device_context_on_drop`); this runs from IPC, reload or a
    // binding, where no context is current.
    self.bind_context();
    self.seat_cursor_textures.retain(|(id, _), _| *id != seat.as_u32());
}
```
In `collect_named_cursor_render_item(state, seat, drm_id, ...)`, replace the
`let texture = state.drm.get_mut(drm_id).renderer.upload_rgba(...).ok()?;`
statement with:
```rust
let content_key = image.content_key();
let drm = state.drm.get_mut(drm_id);
let cache_key = (seat.as_u32(), output_scale.as_v120());
let cached = (seat != SeatId::SEAT0)
    .then(|| drm.seat_cursor_textures.get(&cache_key))
    .flatten()
    .filter(|(key, _)| *key == content_key)
    .map(|(_, texture)| Rc::clone(texture));
let texture = match cached {
    Some(texture) => texture,
    None => {
        let texture = drm
            .renderer
            .upload_rgba(&image.pixels_rgba, image.width, image.height)
            .ok()?;
        if seat != SeatId::SEAT0 {
            drm.seat_cursor_textures
                .insert(cache_key, (content_key, Rc::clone(&texture)));
        }
        texture
    }
};
```
`remove_seat` (Phase 10) gets, before `state.seats.retire(seat);`:
```rust
let drm_ids: Vec<_> = state.drm.iter().map(|(id, _)| id).collect();
for drm_id in drm_ids {
    state.drm.get_mut(drm_id).forget_seat_cursor(seat);
}
```

Then the collector:

```rust
fn append_secondary_seat_cursors(
    state: &mut crate::state::State,
    drm_id: DrmId,
    drm_crtc_id: u32,
    output_bounds: RectI,
    frame_time_msec: u32,
    output_scale: crate::state::FractionalScale,
    output_color: &ImageDescription,
    items: &mut Vec<SceneItem>,
    frame_elements: &mut Vec<RecordedFrameElement>,
    retired_candidates: &mut Vec<RetiredBufferCandidate>,
) -> Option<u32> {
    let mut next_frame_in_msec: Option<u32> = None;
    for seat in secondary_cursor_seats(state) {
        let (mut seat_items, delay) = collect_software_cursor_items(
            state,
            seat,
            drm_id,
            drm_crtc_id,
            output_bounds,
            frame_time_msec,
            output_scale,
            output_color,
            retired_candidates,
        );
        // Every item of another seat's cursor gets that seat's key: a named
        // cursor (key `Cursor`) and a client cursor surface (key
        // `Surface(..)`) alike, so two seats showing the same cursor
        // `wl_surface` never produce duplicate keys.
        // The index keeps keys unique when a cursor surface has subsurfaces.
        for (index, item) in seat_items.iter_mut().enumerate() {
            item.state.key = SceneItemKey::SeatCursor(seat.as_u32(), index as u32);
        }
        append_overlay_items(items, frame_elements, |items| items.extend(seat_items));
        next_frame_in_msec = match (next_frame_in_msec, delay) {
            (Some(current), Some(delay)) => Some(current.min(delay)),
            (current, delay) => current.or(delay),
        };
    }
    next_frame_in_msec
}
```

In the output-view function (the one that calls
`collect_overlay_render_items` and then computes `cursor_plane` and
`software_cursor_items`, around line 10226), right after
`collect_overlay_render_items(...)`:

```rust
let secondary_cursor_delay_msec = append_secondary_seat_cursors(
    state,
    drm_id,
    drm_crtc_id,
    output_bounds,
    frame_time_msec,
    output_scale,
    &output_color,
    &mut items,
    &mut frame_elements,
    &mut retired_candidates,
);
```

and after `if cursor_animation_delay_msec.is_none() { cursor_animation_delay_msec = software_cursor_animation_delay_msec; }`:

```rust
cursor_animation_delay_msec = match (cursor_animation_delay_msec, secondary_cursor_delay_msec) {
    (Some(current), Some(delay)) => Some(current.min(delay)),
    (current, delay) => current.or(delay),
};
```

If a variable has another name in that function (`output_color` may be a
reference already: then pass it without `&`), adapt only the name; stop and
report if a value is missing. Secondary cursors are not drawn on the
protected lock-blank frame (that path does not call the output-view
function).

### Step 5: cursor and drag-icon surface outputs (`src/clients.rs`)

Convert the per-seat helpers and add "every seat" variants:

```sh
python3 /tmp/tema_ms_tool.py convert src/clients.rs active_cursor_surface_refresh_params active_dnd_icon_surface_refresh_params
```

They become `(state, seat, client_id)` (seat after `state`) and stay
`Option`-returning; their callers in `src/seat.rs`
(`refresh_visible_cursor_surface_outputs`,
`refresh_visible_dnd_icon_surface_outputs`, both with a `seat`) pass `seat`:
apply
`perl -0777 -pi -e 's/(?<![.\w])(?<!fn )\b(active_cursor_surface_refresh_params|active_dnd_icon_surface_refresh_params)\(\s*([^,()]+?)\s*([,)])(?!\s*(?:[\w.]*\.)?seat(?:_id)?\b|\s*crate::seats::|\s*SeatId::)/$1($2, crate::seats::SeatId::SEAT0$3/g' src/seat.rs src/clients.rs`
then `python3 /tmp/tema_ms_tool.py r3 src/seat.rs`. Add in `src/clients.rs`:

```rust
/// Cursor surfaces of `client_id` shown by any live seat.
pub(crate) fn all_active_cursor_surfaces(
    state: &State,
    client_id: ClientId,
) -> Vec<(Resolved<WlSurfaceId>, i32, i32)> {
    state
        .seats
        .iter()
        .filter_map(|(seat, _)| active_cursor_surface_refresh_params(state, seat, client_id))
        .collect()
}

/// Drag icons of `client_id` shown by any live seat.
pub(crate) fn all_active_dnd_icon_surfaces(
    state: &State,
    client_id: ClientId,
) -> Vec<(Resolved<WlSurfaceId>, i32, i32)> {
    state
        .seats
        .iter()
        .filter_map(|(seat, _)| active_dnd_icon_surface_refresh_params(state, seat, client_id))
        .collect()
}
```

The two `Client` callers (`refresh_surface_outputs` around line 2893 and the
single-root refresh around line 2994, which now hold `SeatId::SEAT0`
placeholders) call these instead:
`let active_cursor_surfaces = all_active_cursor_surfaces(state, self.id);` and
`let active_dnd_icon_surfaces = all_active_dnd_icon_surfaces(state, self.id);`.
`refresh_root_surface_outputs` takes
`active_cursor_surfaces: &[(Resolved<WlSurfaceId>, i32, i32)]` and
`active_dnd_icon_surfaces: &[(Resolved<WlSurfaceId>, i32, i32)]` (pass `&...`).
In its body each of the two blocks

```rust
if let Some((active_surface, base_x, base_y)) = active_cursor_surface {
    if active_surface == root_surface {
        refresh_surface_tree_outputs(self, state, dispatcher, root_surface, base_x, base_y);
    } else {
        clear_surface_tree_outputs(self, state, dispatcher, root_surface);
    }
} else {
    clear_surface_tree_outputs(self, state, dispatcher, root_surface);
}
```
becomes
```rust
if let Some(&(_, base_x, base_y)) = active_cursor_surfaces
    .iter()
    .find(|(active_surface, _, _)| *active_surface == root_surface)
{
    refresh_surface_tree_outputs(self, state, dispatcher, root_surface, base_x, base_y);
} else {
    clear_surface_tree_outputs(self, state, dispatcher, root_surface);
}
```
(the drag-icon block the same with `active_dnd_icon_surfaces`).

Inside the converted per-seat helpers, the former `?` early returns stay
`?` (they now mean "this seat shows nothing for this client").

### Step 6: cursor surface bookkeeping on every seat (`src/wayland_objects/wl_surface.rs`)

A cursor surface may be the cursor of any seat. In `apply_content` (around
line 3077), the single `state.seats.seat0.apply_cursor_surface_offset(...)`
call becomes a loop:
`for seat in state.seats.ids() { state.seats[seat].apply_cursor_surface_offset(<same arguments>); }`
(if the call's result is used, OR the results together). In `delete_self`
(around line 4336), `state.seats.seat0.clear_cursor_surface(...)` becomes the
same loop (OR the `bool` results if the code uses them). If either call
looks different, stop and report.

### Tests

`src/drm.rs` tests (no DRM device is needed):
- `secondary_cursor_seats_lists_seats_with_a_pointer`: seat1 and seat2 from
  `insert_test_seat`; `state.seats[seat1].virtual_pointers = 1`; seat2 has no
  pointer; make both seats' cursors visible with a cursor surface, as the
  drm test around line 14988 does for seat0:
  `state.seats[seat].set_cursor_surface(crate::clients::Resolved::new(ClientId::from_raw(1), WlSurfaceId::from(1), ObjectId::from(1usize)), 0, 0);`
  (the surface object need not exist for this check); assert
  `secondary_cursor_seats(&state) == vec![seat1]`.
- `seat0_draws_cursor_follows_pointer_devices`: with no input it is `true`;
  insert `Input::test_new(.., true, false, seat1)` (pointer on seat1): `false`;
  `state.seats.seat0.virtual_pointers = 1`: `true`.

`src/drm/render_planner.rs` tests (use the `cursor_item` and `item`
helpers there, around line 448; note that this file's `cursor_item` takes
`(bounds, fingerprint)`):
- `a_moving_secondary_cursor_damages_both_positions`: last scene = one
  content item plus a `cursor_item(RectI::new(10, 10, 24, 24), 7)` whose
  `state.key` is set to `SceneItemKey::SeatCursor(1, 0)`; current items = the
  same content plus that cursor at (100, 50); `scene_change_damage(output_bounds, &items, &last_scene, false, false, false)`
  contains both rectangles. Build `last_scene` from the first item list
  with `items.iter().map(|item| item.state.clone()).collect()`.
`src/drm.rs` tests (next to `overlays_paint_above_content_and_below_software_cursor`,
around line 15609, whose private helpers `place`, `scene_item`, `cursor_item`
and `painted_item_keys` it uses):
- `seat0_and_secondary_cursors_paint_in_order`: content as in that test,
  then a secondary cursor built with
  `let mut secondary = place(scene_item(2), RectI::new(40, 40, 24, 24).unwrap()); secondary.state.key = SceneItemKey::SeatCursor(1, 0);`
  appended with `append_overlay_items`, then seat0's software cursor
  (`cursor_item(..)`, the one-argument helper of this file) through
  `incorporate_software_cursor(.., false)`; `painted_item_keys` is
  `[content_key, SceneItemKey::SeatCursor(1, 0), SceneItemKey::Cursor]`.

**Done when** (first run `SRC=$(git ls-files -- 'src/*.rs' | grep -v '^src/protocol_generated.rs$')` and `cargo fmt`): build and tests pass; `python3 /tmp/tema_ms_tool.py list src/drm.rs src/clients.rs src/wayland_objects/wl_surface.rs`
prints nothing. Manual check (not required for the commit; note the result
in the commit body if you ran it): with two seats configured and a second
mouse, two cursors are drawn on both renderers (`general.renderer =
"opengl"` and `"vulkan"`).

**Commit:**
```
Draw a cursor and drag icon for every seat

seat0 keeps the hardware cursor plane and hides it when all pointer
devices moved to other seats. Other seats with a pointer are composited
as overlay scene items with their own scene key and cached textures, on
both renderers. Drag icons of every seat are drawn, and cursor surfaces
of every seat get output enter and leave.
```

---

## Phase 13: IPC and temactl

**Goal:** `seats`, `move_device` and `focused_window` with an optional
seat, exposed by `temactl`.

### Step 1: protocol (`src/ipc/proto.rs`)

- `Request::FocusedWindow` becomes
  ```rust
  FocusedWindow {
      /// Seat name. Absent or null is seat0.
      #[serde(default, skip_serializing_if = "Option::is_none")]
      seat: Option<String>,
  },
  ```
  `{"request":"focused_window"}` still parses and still serializes the same.
  Every `Request::FocusedWindow` pattern or value in the crate (`rg -n 'Request::FocusedWindow' src`)
  becomes `Request::FocusedWindow { seat: None }` (values) or
  `Request::FocusedWindow { .. }` / `{ seat }` (patterns, as each site needs).
- Add `Seats,` and
  ```rust
  /// Move input devices to a seat. `device` is a sysname ("event7"), else
  /// every device with that libinput name. An unknown seat is created.
  MoveDevice { device: String, seat: String },
  ```
  to `Request`.
- Add `Seats(Vec<Seat>),` to `Response`, and:
  ```rust
  #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
  pub struct Seat {
      pub name: String,
      /// `WindowId` of this seat's focused window.
      pub focused_window: Option<u64>,
      pub devices: Vec<InputDevice>,
  }

  #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
  pub struct InputDevice {
      pub name: String,
      pub sysname: String,
      pub id_path: Option<String>,
      pub pointer: bool,
      pub keyboard: bool,
  }
  ```
- Tests next to the existing `assert_json` cases:
  `assert_json(&Request::FocusedWindow { seat: None }, r#"{"request":"focused_window"}"#)`,
  `assert_json(&Request::FocusedWindow { seat: Some("seat1".into()) }, r#"{"request":"focused_window","seat":"seat1"}"#)`,
  `assert_json(&Request::Seats, r#"{"request":"seats"}"#)`,
  `assert_json(&Request::MoveDevice { device: "event7".into(), seat: "seat1".into() }, r#"{"request":"move_device","device":"event7","seat":"seat1"}"#)`.

### Step 2: compositor side

`src/seats.rs`:

```rust
/// Inputs that `device` names: an exact sysname, else every device whose
/// libinput name equals it.
pub(crate) fn inputs_named(state: &State, device: &str) -> Vec<InputId> {
    let by_sysname: Vec<InputId> = state
        .inputs
        .iter()
        .filter(|(_, input)| input.info().sysname == device)
        .map(|(id, _)| id)
        .collect();
    if !by_sysname.is_empty() {
        return by_sysname;
    }
    state
        .inputs
        .iter()
        .filter(|(_, input)| input.info().name == device)
        .map(|(id, _)| id)
        .collect()
}

/// IPC `move_device`: checks only, no change. Same errors as `move_device_by_name`.
pub(crate) fn check_move_device(state: &State, device: &str, seat: &str) -> Result<(), String> {
    if inputs_named(state, device).is_empty() {
        return Err(format!("no input device `{device}`"));
    }
    if state.seats.by_name(seat).is_none() && !validate_seat_name(seat) {
        return Err(format!("invalid seat name `{seat}`"));
    }
    Ok(())
}

/// IPC `move_device`. An unknown seat name creates that seat (origin `Ipc`).
pub(crate) fn move_device_by_name(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    device: &str,
    seat: &str,
) -> Result<(), String> {
    check_move_device(state, device, seat)?;
    let seat = match state.seats.by_name(seat) {
        Some(seat) => seat,
        None => create_seat(state, dispatcher, seat, SeatOrigin::Ipc)
            .map_err(|error| format!("cannot create seat `{seat}`: {error:?}"))?,
    };
    let seat_name = state.seats[seat].name().to_string();
    for input in inputs_named(state, device) {
        if let Some(info) = state.inputs.try_get(input).map(|input| input.info().clone()) {
            // Remembered across re-open and unrelated reloads (Phase 11).
            state.seats.device_overrides.insert((info.sysname, info.name), seat_name.clone());
        }
        move_input_to_seat(state, dispatcher, input, seat);
    }
    Ok(())
}
```

`src/ipc/snapshot.rs`:
- Split `focused_window(state)` into
  `fn window_info(state: &State, window: WindowId) -> Option<proto::Window>`
  (the former body after `let window = ...?;`) and
  `fn focused_window(state: &State) -> Option<proto::Window> { window_info(state, state.focused_window()?) }`.
- Add
  ```rust
  /// `focused_window` request with a seat name. `Err` for an unknown seat.
  pub(crate) fn focused_window_on(state: &State, seat: &str) -> Result<Option<proto::Window>, String> {
      let seat = state.seats.by_name(seat).ok_or_else(|| format!("unknown seat `{seat}`"))?;
      Ok(state.focused_window_for_seat(seat).and_then(|window| window_info(state, window)))
  }

  pub(crate) fn seats(state: &State) -> Vec<proto::Seat> {
      state
          .seats
          .ids()
          .into_iter()
          .map(|seat| proto::Seat {
              name: state.seats[seat].name().to_string(),
              focused_window: state.focused_window_for_seat(seat).map(|window| window.as_u64()),
              devices: state
                  .inputs
                  .iter()
                  .filter(|(_, input)| input.seat() == seat)
                  .map(|(_, input)| proto::InputDevice {
                      name: input.info().name.clone(),
                      sysname: input.info().sysname.clone(),
                      id_path: input.info().id_path.clone(),
                      pointer: input.has_pointer(),
                      keyboard: input.has_keyboard(),
                  })
                  .collect(),
          })
          .collect()
  }
  ```
  The subscription snapshot (`IpcSnapshot`) is unchanged: its
  `focused_window` topic stays seat0.

`src/ipc/connection.rs`:
- `handle_line`: `Ok(Request::FocusedWindow { seat: None })` keeps today's
  reply; `Ok(Request::FocusedWindow { seat: Some(seat) })` replies
  `match snapshot::focused_window_on(state, &seat) { Ok(window) => Reply::Ok(Response::FocusedWindow(window)), Err(error) => Reply::Error(error) }`;
  `Ok(Request::Seats) => Reply::Ok(Response::Seats(snapshot::seats(state)))`;
  `Ok(Request::MoveDevice { .. }) => Reply::Error("move_device needs a connection".to_string())`.
- `request_error`: add `"seats"` and `"move_device"` to the list of known
  request names (so a malformed one says "malformed request", not "unknown
  request").
- `answer`: next to the `SetOutputPower` branch, add the same shape:
  ```rust
  if let Ok(Request::MoveDevice { device, seat }) = serde_json::from_str::<Request>(line) {
      let reply = match crate::seats::check_move_device(state, &device, &seat) {
          Ok(()) => {
              dispatcher.dispatch(IpcServerAction::MoveDevice { device, seat });
              Reply::Ok(Response::Done)
          }
          Err(error) => Reply::Error(error),
      };
      return self.enqueue_or_close(&proto::encode_line(&reply));
  }
  ```

`src/ipc/server.rs`: `IpcServerAction::MoveDevice { device: String, seat: String }`
and the arm
```rust
IpcServerAction::MoveDevice { device, seat } => {
    if let Err(error) = crate::seats::move_device_by_name(state, dispatcher, &device, &seat) {
        log::warn!("ipc move_device: {error}");
    }
}
```

Also mark IPC dirty when focus changes on any seat: `set_keyboard_focus_with_snapshot`
already calls `crate::capture::sync_activated_from_keyboard_focus`, which
marks IPC dirty when the activated set changes; nothing else is needed.

### Step 3: temactl (`src/bin/temactl.rs`)

- `USAGE`: add the lines
  `  seats [-j]`, `  move-device DEVICE SEAT`, and change the
  `focused-window [-j]` line to `focused-window [-j] [--seat NAME]`; add
  after the existing notes:
  `move-device takes a sysname (event7) or a device name; an unknown SEAT is created.`
- `Command`: `Seats { json: bool }`, `MoveDevice { device: String, seat: String }`,
  and `FocusedWindow { json: bool, seat: Option<String> }`.
- `parse_args`: `["seats"]`, `["seats", "-j"]`,
  `["move-device", device, seat]`, and for focused-window the four forms
  `["focused-window"]`, `["focused-window", "-j"]`,
  `["focused-window", "--seat", name]`, `["focused-window", "-j", "--seat", name]`.
- `execute`: `Seats` shows `proto::Response::Seats(seats)` with
  `format_seats(seats)`; `MoveDevice` sends the request and calls
  `ok_response`; `FocusedWindow` sends `FocusedWindow { seat }`.
- Other `Request::FocusedWindow` values in `temactl.rs` (the request in
  `execute`, around line 221, and the test around line 1016 that checks
  `Command::FocusedWindow { json: true }`) become
  `Request::FocusedWindow { seat: None }` / `Command::FocusedWindow { json: true, seat: None }`.
- Every string `format_seats` returns ends with `\n`, like the other
  `format_*` functions (the block text above does).
- `format_seats`:
  ```rust
  fn format_seats(seats: &[proto::Seat]) -> String {
      let mut text = String::new();
      for (index, seat) in seats.iter().enumerate() {
          let mut block = format!(
              "Seat {}\n  Focused window: {}\n",
              seat.name,
              seat.focused_window.map_or("none".to_string(), |id| id.to_string())
          );
          for device in &seat.devices {
              let mut kinds = Vec::new();
              if device.pointer {
                  kinds.push("pointer");
              }
              if device.keyboard {
                  kinds.push("keyboard");
              }
              block.push_str(&format!(
                  "  Device {} ({}){}{}\n",
                  device.sysname,
                  device.name,
                  if kinds.is_empty() { String::new() } else { format!(" [{}]", kinds.join(", ")) },
                  device.id_path.as_ref().map_or(String::new(), |path| format!(" id_path={path}")),
              ));
          }
          push_block(&mut text, index, &block);
      }
      text
  }
  ```
  (`push_block` is the helper `format_outputs` uses to separate blocks.)
- Tests in the temactl test module:
  - `parse_args_reads_the_seat_commands`: `["seats"]` gives
    `Command::Seats { json: false }`, `["seats", "-j"]` gives
    `Command::Seats { json: true }`, `["move-device", "event7", "seat1"]` gives
    `Command::MoveDevice { device: "event7".into(), seat: "seat1".into() }`,
    `["focused-window", "--seat", "seat1"]` gives
    `Command::FocusedWindow { json: false, seat: Some("seat1".into()) }`, and
    `["focused-window", "-j", "--seat", "seat1"]` gives
    `Command::FocusedWindow { json: true, seat: Some("seat1".into()) }`.
  - `format_seats_lists_each_seat_and_its_devices` (TRANSIENT_SEAT_PLAN adds
    one seat to this test). Input:
    ```rust
    let seats = vec![
        proto::Seat {
            name: "seat0".into(),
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
            focused_window: None,
            devices: vec![proto::InputDevice {
                name: "Kbd".into(),
                sysname: "event7".into(),
                id_path: None,
                pointer: false,
                keyboard: true,
            }],
        },
    ];
    ```
    Expected `format_seats(&seats)`, exactly:
    ```rust
    let expected = "\
Seat seat0
  Focused window: 42
  Device event3 (Mouse) [pointer] id_path=pci-0000:00:14.0-usb-0:3:1.0

Seat seat1
  Focused window: none
  Device event7 (Kbd) [keyboard]
";
    assert_eq!(format_seats(&seats), expected);
    ```
    (blocks are separated by one empty line, `push_block`'s rule; the text
    ends with `\n`.)

### Tests

Besides the unit tests above, `src/ipc/connection.rs` tests:
- `focused_window_for_an_unknown_seat_is_an_error`:
  `handle_line(&state, r#"{"request":"focused_window","seat":"nope"}"#)`
  replies `{"error":"unknown seat `nope`"}`.
- `seats_lists_seat0`: `handle_line(&state, r#"{"request":"seats"}"#)`
  contains `"name":"seat0"`; the returned bytes end with `\n`.
- `seats_lists_devices_on_their_seat` (`src/ipc/snapshot.rs` tests): insert
  `Input::test_new(info("Mouse", "event3"), true, false, seat1)` with seat1
  from `insert_test_seat`; `snapshot::seats(&state)` has seat1 with one
  device `{ name: "Mouse", sysname: "event3", pointer: true, keyboard: false }`.
- `move_device_moves_and_remembers` (`src/seats.rs`): the same input on
  seat0; `move_device_by_name(.., "event3", "desk")` creates `desk` (origin
  `Ipc`), moves the input there and stores the override; an unknown device
  returns `Err("no input device `nope`")`.
- In `an_ipc_move_survives_a_reopen_and_an_unrelated_reload` (Phase 11),
  replace the hand-written override with `move_device_by_name`.

**Done when** (first run `SRC=$(git ls-files -- 'src/*.rs' | grep -v '^src/protocol_generated.rs$')` and `cargo fmt`): build and tests pass.

**Commit:**
```
Expose seats over IPC and temactl

New seats and move_device requests, and an optional seat on
focused_window. temactl gains seats, move-device and
focused-window --seat. Unknown seats named by move_device are created.
```

---
## Phase 14: documentation and final audit

**Goal:** the seat model is documented; no placeholder seat0 is left in
production code by accident; the helper script is gone.

### Step 1: audit

```sh
SRC=$(git ls-files -- 'src/*.rs' | grep -v '^src/protocol_generated.rs$')
python3 /tmp/tema_ms_tool.py list $SRC
rg -n 'crate::seats::SeatId::SEAT0' src --glob '!protocol_generated.rs'
```

Allowed results (everything else: find the phase that owns the file; if it
says "keep seat0" with a reason, rewrite the placeholder as explicit
`SeatId::SEAT0` with a one-line comment; otherwise stop and report):

| Site | Why seat0 |
|---|---|
| `src/seat.rs` `install_x_selection` | Xwayland selections follow seat0 (D10) |
| every function under `src/xwayland/` (`xwm/cursor.rs` `begin_cursor`, `xwm/focus.rs` `on_keyboard_focus`, `xwm/selection.rs` `slot_holds`, `slot_is_x_source`, `published_x_object`, `x_keyboard_focus`, `xwm/transfer.rs` `begin_outgoing`, `xwm/window.rs` `focus_is_root`, `release_unmanaged_keyboard_focus`, and their `set_keyboard_focus` / `focus_after_client_disconnect` calls) | X focus and selections follow seat0 (D10) |
| `src/libinput.rs` `seat_for_event` fallback | an event from an unknown device goes to seat0 |
| `src/state.rs` `focused_root_surface`, `focused_window`, `active_output_id` | borders, opacity, IPC default and new-window placement follow seat0 (decision 6) |
| `src/state.rs` `attach_fresh_managed_window`, `ensure_root_surface_workspace` (via `active_output_id`) | decision 6 |
| `src/drm.rs` the cursor-plane request and `capture_cursor_overlay` | the hardware cursor plane and painted capture cursors are seat0's |
| `src/capture.rs` `paint_toplevel_cursor` | painted cursors are seat0's |
| `src/wayland_objects/ext_session_lock_v1.rs` `capture_focus` | seat0's pre-lock focus is stored in `SessionLock`; other seats use `SeatState::pre_lock_keyboard_focus` (Phase 9b) |
| test code | tests exercise seat0 |

`list` may print exactly the functions of the first two rows (and
`install_x_selection`); `rg` may print the rows that write the placeholder
form (xwayland calls, the libinput fallback) and test code.

### Step 2: `ARCHITECTURE.md`

Add a section `## 5.9 Seats` right before the line that starts `## 6.`
(`## 5.7` is the timestamps plan's section and `## 5.8` the capture
track's; if either is missing when you get here, still use `5.9`):

```markdown
## 5.9 Seats

`State.seats` (`src/seats.rs`) holds every seat. `seat0` always exists; other
seats come from `[[seat]]` config tables, the IPC `move_device` request or
ext-transient-seat. Each `SeatState` (`src/seat.rs`) owns its keyboard state
(xkb modifiers and pressed keys), pointer position and cursor, keyboard and
pointer focus with focus history, popup grab, interactive grab, drag-and-drop
and toplevel drag, pointer lock and confine, gestures, input method and text
inputs, clipboard and primary selection, and the per-client resources made
from its `wl_seat` global. All seats share the keymap, the windows and the
workspaces.

A `SeatId` travels with everything per seat: libinput devices
(`Input::seat`, chosen by the `[[seat]]` rules), `wl_seat`, `wl_pointer`,
`wl_keyboard` and the device objects created from them, and the client
actions that write seat events (`ClientAction::SeatEvent { seat, .. }`).
Functions that act on one seat take `seat: SeatId` right after the
dispatcher; functions reacting to a global change (a surface destroyed, a
workspace switch, a lock) loop over `state.seats.ids()`.

Rules: a window is xdg-activated while any seat focuses it; borders, opacity
and the IPC focused window follow seat0. Xwayland may bind every `wl_seat`
and receives each seat's pointer and keyboard events for X11 windows, but
tema's X window manager drives X keyboard focus, `_NET_ACTIVE_WINDOW`, the X
selections and the X cursor from seat0 only: an X11 app used from another
seat gets that seat's input, yet does not appear focused or active to X and
only shares seat0's clipboard;
bindings act on the seat that triggered them, on that seat's output; serials
come from one counter shared by every seat. seat0's cursor may use the
hardware cursor plane; other seats' cursors are composited.

`create_seat` advertises a new `wl_seat` global. `remove_seat` moves the
seat's devices to seat0, releases its keys, buttons, grabs, drags and focus,
cancels its selections, finishes its data-control devices, withdraws its
global, and keeps its state in `Seats::retired` until the client events
queued before the removal are written (`ClientManagerAction::PurgeRetiredSeats`).

Device assignment: `[[seat]]` rules, first match wins, else seat0. An IPC move is remembered per (sysname, name) across device re-open and reloads; a change to `[[seat]]` clears it and the rules win.

IPC: `{"request":"seats"}` lists seats, their focused window and devices;
`{"request":"move_device","device":"event7","seat":"seat1"}` moves a device
(an unknown seat is created); `{"request":"focused_window","seat":"seat1"}`
reports one seat (no `seat` means seat0). `temactl seats`,
`temactl move-device DEVICE SEAT`, `temactl focused-window --seat NAME`.
```

### Step 2b: other documents that still say "one seat"

- `ARCHITECTURE.md` `## 5.1 Input methods`: it already says "one live input
  method per seat"; add "A text input belongs to the seat named in
  `get_text_input` and follows that seat's keyboard focus." 
- `ARCHITECTURE.md` `## 5.4 Virtual pointer`: a virtual pointer drives the
  seat named in `create_virtual_pointer` (seat0 when null).
- `inputs.md` (lines 4-5: "One input method can own the seat. A second one
  is told `unavailable`"): becomes "Each seat has one input method; a second
  one for the same seat is told `unavailable`", and add a line after the
  paragraph: "Devices are assigned to seats by `[[seat]]` rules (see
  `config.toml.example`) or `temactl move-device`; unmatched devices go to
  seat0."
- `src/wayland_objects/zwp_keyboard_shortcuts_inhibitor_v1.rs`: the module
  doc (search for `tema has one seat`) and
  `src/wayland_objects/ext_idle_notification_v1.rs` (search for
  `There is one seat`; earlier phases moved the line numbers): say that the
  inhibitor / notification belongs to the seat of its `wl_seat` argument.
- `ARCHITECTURE.md` `## 22. X focus`: add "X focus follows seat0's keyboard
  focus only; other seats never change it."
- `ARCHITECTURE.md` `## 24. Clipboard and primary selection`: add "The
  clipboard and primary selection are per seat (`SeatState`); Xwayland
  stays on seat0's."
- `ARCHITECTURE.md` `## 26. IPC`: add one sentence: "`seats`,
  `move_device` and `focused_window` with `seat` are described in 5.9;
  `temactl seats` and `temactl move-device DEVICE SEAT` wrap them."

### Step 3: clean up

Delete `/tmp/tema_ms_tool.py`. `cargo fmt`, `cargo build` (no new warnings),
`cargo test`.

**Done when** (first run `SRC=$(git ls-files -- 'src/*.rs' | grep -v '^src/protocol_generated.rs$')` and `cargo fmt`): the audit prints only the allowed sites, build and tests
pass.

**Commit:**
```
Document the seat model

Add the Seats section (5.9) to ARCHITECTURE.md and replace the last seat0
placeholders that mean seat0 on purpose with explicit SeatId::SEAT0.
```

---

## Decisions taken with the coordinator (do not revisit)

1. `wl_seat.name` changes from `my_seat` to `seat0`.
2. An IPC move is remembered per (sysname, name) across device re-open and reloads; a change to `[[seat]]` clears it and the rules win. (This
   supersedes the earlier "reload re-matches" wording.)
3. Seats created by IPC live until the compositor exits; there is no IPC
   request to remove a seat, and a reload keeps them.
4. One pointer constraint and one shortcuts inhibitor per surface stay (not
   per surface and seat); a second request from another seat still raises
   `already_constrained` / `already_inhibited`.
5. Other seats' cursors are part of the composited frame, so they appear in
   output captures whatever `overlay_cursor` / `paint_cursors` says; painted
   cursors use seat0 and pointer cursor sessions use their pointer's seat.
   They are not drawn on the protected lock-blank frame.
6. New windows open on seat0's current output (`attach_fresh_managed_window`,
   `ensure_root_surface_workspace` keep `active_output_id()`).
7. An exclusive layer surface takes every seat's keyboard focus; a newly
   mapped or newly fullscreen window takes the focus of every seat whose
   focused window is on its workspace (or that has none).
8. A `[[seat]]` named `seat0` only pins devices to seat0; seat0 always exists.
9. No per-seat keymap or repeat rate: every seat uses the global keymap
   (`state.xkb`), and repeat stays client-side with today's constants.

---

## Appendix: `ms_tool.py`

Written to `/tmp/tema_ms_tool.py` by the command in "The helper script"
(outside the repository). Never commit it. Phase 14 deletes it.

```python
#!/usr/bin/env python3
"""Multi-seat migration helper (MULTI_SEAT_PLAN.md). Never commit this file.

  ms_tool.py convert [--after PARAM] FILE FN [FN ...]
                                       R2: add `seat: crate::seats::SeatId` after the
                                       `dispatcher` parameter (else after `state`; with
                                       `--after PARAM`, right after PARAM) and,
                                       inside the body, `state.seats.seat0` ->
                                       `state.seats[seat]` and
                                       `crate::seats::SeatId::SEAT0` -> `seat`.
  ms_tool.py r3 FILE [FILE ...]        R3: in every non-test function that has a
                                       `seat: SeatId` parameter, replace
                                       `crate::seats::SeatId::SEAT0` with `seat`.
  ms_tool.py list FILE [FILE ...]      non-test functions that still mention
                                       `state.seats.seat0`, with counts.
"""
import re
import sys

SEAT0_ACCESS = re.compile(r"\bstate\s*\.\s*seats\s*\.\s*seat0\b")
SEAT0_CONST = re.compile(r"\bcrate::seats::SeatId::SEAT0\b")
SEAT_PARAM = re.compile(r"\bseat\s*:\s*(crate::seats::)?SeatId\b")
FN_HEAD = re.compile(r"(?m)^[ \t]*(?:pub(?:\([^)]*\))?\s+)?(?:const\s+)?(?:unsafe\s+)?fn\s+([A-Za-z_][A-Za-z0-9_]*)")


def die(msg):
    sys.stderr.write("ms_tool: " + msg + "\n")
    sys.exit(1)


def skip_literal(text, i):
    """If a string, char literal or comment starts at i, return the index after it."""
    c = text[i]
    if text.startswith("//", i):
        j = text.find("\n", i)
        return len(text) if j < 0 else j
    if text.startswith("/*", i):
        depth, j = 1, i + 2
        while j < len(text) and depth:
            if text.startswith("/*", j):
                depth, j = depth + 1, j + 2
            elif text.startswith("*/", j):
                depth, j = depth - 1, j + 2
            else:
                j += 1
        return j
    m = re.match(r'b?r(#*)"', text[i:])
    if m and (i == 0 or not (text[i - 1].isalnum() or text[i - 1] == "_")):
        end = '"' + m.group(1)
        j = text.find(end, i + m.end())
        return len(text) if j < 0 else j + len(end)
    if c == '"' or text.startswith('b"', i):
        j = i + (2 if c == "b" else 1)
        while j < len(text):
            if text[j] == "\\":
                j += 2
                continue
            if text[j] == '"':
                return j + 1
            j += 1
        return j
    if c == "'":
        m = re.match(r"'(\\(x[0-9a-fA-F]{2}|u\{[0-9a-fA-F]+\}|.)|[^\\'])'", text[i:])
        if m:
            return i + m.end()
    return None


def match_close(text, i, open_ch, close_ch):
    """Index of the bracket closing the one at i."""
    depth = 0
    j = i
    while j < len(text):
        skipped = skip_literal(text, j)
        if skipped is not None:
            j = skipped
            continue
        if text[j] == open_ch:
            depth += 1
        elif text[j] == close_ch:
            depth -= 1
            if depth == 0:
                return j
        j += 1
    die("unbalanced %s at offset %d" % (open_ch, i))


def test_spans(text):
    spans = []
    for m in re.finditer(r"#\[cfg\(test\)\]\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+\w+\s*\{", text):
        start = m.end() - 1
        spans.append((m.start(), match_close(text, start, "{", "}")))
    return spans


def in_spans(pos, spans):
    return any(a <= pos <= b for a, b in spans)


def functions(path, text):
    """(name, head_start, paren_open, body_open, body_close) of non-test fns."""
    if path.endswith("_tests.rs") or path.endswith("/tests.rs"):
        return []
    spans = test_spans(text)
    out = []
    for m in FN_HEAD.finditer(text):
        if in_spans(m.start(), spans):
            continue
        j = m.end()
        if j < len(text) and text[j] == "<":
            depth = 0
            while j < len(text):
                if text.startswith("->", j):
                    j += 2
                    continue
                if text[j] == "<":
                    depth += 1
                elif text[j] == ">":
                    depth -= 1
                    if depth == 0:
                        j += 1
                        break
                j += 1
        while text[j].isspace():
            j += 1
        if text[j] != "(":
            continue
        paren_close = match_close(text, j, "(", ")")
        k = paren_close + 1
        while k < len(text) and text[k] not in "{;":
            k += 1
        if k >= len(text) or text[k] == ";":
            continue
        out.append((m.group(1), m.start(), j, k, match_close(text, k, "{", "}")))
    return out


def split_params(params):
    parts, depth, cur, j = [], 0, "", 0
    while j < len(params):
        if params.startswith("->", j):
            cur += "->"
            j += 2
            continue
        c = params[j]
        if c in "(<[{":
            depth += 1
        elif c in ")>]}":
            depth -= 1
        if c == "," and depth == 0:
            parts.append(cur.strip())
            cur = ""
        else:
            cur += c
        j += 1
    if cur.strip():
        parts.append(cur.strip())
    return parts


def param_name(param):
    m = re.match(r"(?:mut\s+)?([A-Za-z_][A-Za-z0-9_]*)\s*:", param)
    return m.group(1) if m else None


def convert(path, names, after=None):
    text = open(path).read()
    for name in names:
        found = [f for f in functions(path, text) if f[0] == name]
        if not found:
            die("%s: no non-test function `%s`" % (path, name))
        if len(found) > 1:
            die("%s: %d non-test functions named `%s`; convert by hand" % (path, len(found), name))
        _, _, popen, bopen, bclose = found[0]
        pclose = match_close(text, popen, "(", ")")
        params = split_params(text[popen + 1 : pclose])
        body = text[bopen : bclose + 1]
        if re.search(r"\blet\s+(mut\s+)?seat\b", body):
            die("%s `%s`: a local named `seat`; rename it to `seat_state` first (R2 step 3)" % (path, name))
        if not any(SEAT_PARAM.search(p) for p in params):
            names_ = [param_name(p) for p in params]
            if after is not None:
                if after not in names_:
                    die("%s `%s`: no parameter `%s`" % (path, name, after))
                at = names_.index(after) + 1
            elif "dispatcher" in names_:
                at = names_.index("dispatcher") + 1
            elif "state" in names_:
                at = names_.index("state") + 1
            else:
                die("%s `%s`: no `dispatcher` or `state` parameter" % (path, name))
            params.insert(at, "seat: crate::seats::SeatId")
        body = SEAT0_ACCESS.sub("state.seats[seat]", body)
        body = SEAT0_CONST.sub("seat", body)
        new_params = "(" + ", ".join(params) + ")"
        text = text[:popen] + new_params + text[pclose + 1 : bopen] + body + text[bclose + 1 :]
        print("%s: converted %s" % (path, name))
    open(path, "w").write(text)


def r3(paths):
    for path in paths:
        text = open(path).read()
        changed = 0
        # Walk from the end so earlier offsets stay valid.
        for name, _, popen, bopen, bclose in reversed(functions(path, text)):
            pclose = match_close(text, popen, "(", ")")
            if not SEAT_PARAM.search(text[popen:pclose]):
                continue
            body = text[bopen : bclose + 1]
            new_body, n = SEAT0_CONST.subn("seat", body)
            if n:
                changed += n
                text = text[:bopen] + new_body + text[bclose + 1 :]
        if changed:
            open(path, "w").write(text)
            print("%s: %d replacements" % (path, changed))


def list_(paths):
    for path in paths:
        text = open(path).read()
        for name, start, _, bopen, bclose in functions(path, text):
            n = len(SEAT0_ACCESS.findall(text[bopen : bclose + 1]))
            if n:
                line = text.count("\n", 0, start) + 1
                print("%s:%d %s (%d)" % (path, line, name, n))


def main():
    if len(sys.argv) < 3:
        die(__doc__)
    cmd = sys.argv[1]
    if cmd == "convert":
        args = sys.argv[2:]
        after = None
        if args and args[0] == "--after":
            if len(args) < 2:
                die(__doc__)
            after = args[1]
            args = args[2:]
        if len(args) < 2:
            die(__doc__)
        convert(args[0], args[1:], after)
    elif cmd == "r3":
        r3(sys.argv[2:])
    elif cmd == "list":
        list_(sys.argv[2:])
    else:
        die(__doc__)


if __name__ == "__main__":
    main()
```
