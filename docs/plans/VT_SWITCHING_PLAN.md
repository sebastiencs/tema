# VT switching (Ctrl+Alt+Fn) — implementation plan

## Goal

Pressing Ctrl+Alt+F1..F12 on the real hardware session asks logind to switch
to that VT. Coming back resumes tema the same way it resumes today.

## Decisions (already settled, do not revisit)

- **Built-in only.** No config action, no default bindings. Any key press whose
  keysym is `XF86Switch_VT_1`..`XF86Switch_VT_12` switches VT. That is what
  wlroots/sway do. Standard xkb keymaps produce these keysyms for Ctrl+Alt+Fn
  through the `srvr_ctrl` option, which is on by default in `pc` keymaps. A keymap
  without it simply has no VT switching. That is accepted.
- **Works while the session is locked** (ext-session-lock). Coming back finds
  tema still locked. The lock state is not touched.
- **Always wins.** No client can stop it: not a focused client, not IME, not the
  lock gate, and not a future keyboard-shortcuts-inhibit.
- **Tests:** unit tests only, using the existing `Dispatcher` / `state_for_tests` /
  `dbus_for_tests` helpers. No manual hardware checklist phase.

## What already exists (do not rebuild)

Tema already handles the whole session pause/resume cycle from logind:

- `src/dbus.rs`: `TakeControl`, `TakeDevice`, `PauseDevice` / `ResumeDevice`
  signals, `PauseDeviceComplete`, and the session `Active` property
  (`dispatch_session_active`). `Active=false` calls
  `seat::quiesce_for_session_pause`, which releases held keys and buttons, aborts
  grabs and drags, and clears focus.
- `src/udev.rs`: `UdevAction::PauseDevice` / `ResumeDevice` / `SessionActive`
  stop KMS, park input devices, and restore DRM and input on resume.

Jay (`~/github/jay`) adds only one thing on top of the equivalent machinery:
`org.freedesktop.login1.Seat.SwitchTo(u32 vtnr)` on the seat object path
(`src/logind.rs::switch_to`, called from `backends/metal.rs::switch_to`).
An error is logged and nothing else happens. This plan adds that same call and
the key trigger.

**Gotcha that shapes the design.** `RuntimeConfig::binding_for_key` uses
`key_get_one_sym`, so with Ctrl+Alt held the F1 key gives `XF86Switch_VT_1`,
not `F1`. A config binding `"Ctrl+Alt+F1"` would never match. Detection must
look at the keysym `XF86Switch_VT_n`, not at F-keys plus modifiers.

---

## Phase 1 — logind `Seat.SwitchTo` in `src/dbus.rs`

**Goal:** `DbusAction::SwitchVt { vt: u32 }` sends `SwitchTo` to logind and
handles the reply.

1. **Keep the seat object path.** `get_seat()` reads the session `Seat`
   property, which is a variant holding a struct `(so)`: the name, then the object
   path. Today only the name is kept. Change it to return both, for example
   `(String, String)` or a small `SeatInfo { name, path }`. Add a field
   `seat_path: String` to `Dbus` next to `seat`.
   - If the second struct element is missing or is not an object path, fall back
     to `/org/freedesktop/login1/seat/<name>`. Do not fail init over this.
   - Check what `dbus_message_parser` gives for an object path: probably
     `Value::ObjectPath`. Match on that.
   - Update `init()`, the `Dbus { .. }` literal, and the test constructor
     `dbus_for_tests()` (it sets `seat: "seat0"` around line 1338). There, use
     `seat_path: "/org/freedesktop/login1/seat/seat0"`.
2. **New pending kind:** `Pending::SwitchVt { vt: u32 }`.
3. **New action:** `DbusAction::SwitchVt { vt: u32 }` with a doc comment
   (`/// logind Seat.SwitchTo. Sent for XF86Switch_VT_n.`).
4. **New method** `fn switch_vt(&mut self, vt: u32, dispatcher: &mut Dispatcher)`:
   - Return early, with `log::debug!`, when `!self.took_control` (nested under X11:
     `take_session_control` returns `took_control = false`) or when
     `self.released_control` (shutting down).
   - Build the message with `make_method_call`: destination
     `org.freedesktop.login1`, path `self.seat_path`, interface
     `org.freedesktop.login1.Seat`, member `SwitchTo`. Set the serial with
     `self.next_serial()` and add `Value::Uint32(vt)`.
   - Send it with `self.send_message(msg, Pending::SwitchVt { vt }, dispatcher)`.
     That function `unwrap`s the encode. Encoding one u32 cannot fail, so that is
     fine. Do the same as the other callers.
   - `log::info!("switching to VT {vt}")`.
5. **Reply handling** in `handle_message`:
   - `MethodReturn` → `Pending::SwitchVt { .. } => {}`. The reply is empty, and the
     actual switch arrives later as `PauseDevice` + `Active=false`.
   - `Error`: the existing `session_ownership_lost` check runs first. Keep that.
     Then add a branch `Some(Pending::SwitchVt { vt })` →
     `log::warn!("could not switch to VT {vt}: {error_name:?}")`. Never shut
     down for this. A seat without VTs (`CanTTY=false`) returns an error, and that
     is not fatal.
   - The `match pending` in `MethodReturn` is exhaustive, so the compiler points
     at the spot.
6. Wire `SwitchVt { vt } => self.switch_vt(vt, dispatcher)` into
   `impl Model for Dbus::process`.

**Tests** (in the existing `#[cfg(test)]` module of `dbus.rs`, following
`set_locked_hint_is_written_to_the_session`):
- `switch_vt_writes_seat_switch_to`: processing `SwitchVt { vt: 3 }` queues
  exactly one `IoUringAction::Write` whose buffer contains `SwitchTo` and
  `org.freedesktop.login1.Seat`, plus the seat path, and `pending` holds
  `Pending::SwitchVt { vt: 3 }`. If possible, decode the buffer with
  `Message::decode` and assert the body is `[Uint32(3)]`.
- `switch_vt_is_skipped_without_session_control`: with `took_control = false`,
  nothing is written.
- `switch_vt_is_skipped_after_release`: with `released_control = true`, nothing is
  written.
- `switch_vt_error_reply_is_not_fatal`: put `Pending::SwitchVt` in `pending`,
  feed an `Error` message with `org.freedesktop.DBus.Error.Failed` for that
  serial, and assert no shutdown was requested and no `UdevAction` was dispatched.
  An existing test builds error replies (search for
  `TakeDevice".try_into()`, around line 1643). Copy its style.
- `get_seat` parsing: if it can be tested without a socket, factor the body
  parsing into a pure `fn parse_seat_property(body: &[Value]) -> Option<(String, String)>`
  and test both the `(so)` case and the fallback.

**Done when:** `cargo test dbus` passes. No caller sends the action yet.

---

## Phase 2 — keysym → VT number helper

**Goal:** a pure function, easy to test, with no state.

- Add it to `src/xkb.rs` (or a new tiny `src/vt.rs` if that reads better):

  ```rust
  /// VT number for an `XF86Switch_VT_n` keysym (1..=12).
  pub fn vt_for_keysym(keysym: xkb::Keysym) -> Option<u32>
  ```

  Use the `xkbcommon` constants `xkb::keysyms::KEY_XF86Switch_VT_1` ..=
  `KEY_XF86Switch_VT_12` (values `0x1008FE01..=0x1008FE0C`; check the constant
  names exist in xkbcommon 0.7). Return `raw - KEY_XF86Switch_VT_1 + 1` inside the
  range and `None` outside it.
- Add `KeyboardState::vt_for_key(&self, key: u32) -> Option<u32>` in `src/xkb.rs`,
  which calls `vt_for_keysym(self.key_get_one_sym(key))`. That is what
  `seat.rs` will call.

**Tests:**
- `vt_for_keysym` maps VT_1 → 1 and VT_12 → 12, and gives `None` for `F1`,
  `KEY_NoSymbol`, and `0x1008FE00` / `0x1008FE0D` (just outside the range).
- If a `KeyboardState` with the default keymap can be built in tests (check
  `test_support.rs` / `state_for_tests`): press Ctrl and Alt (evdev 29, 56) and
  then F1 (evdev 59), and `vt_for_key(59)` gives `Some(1)`. Without the
  modifiers it gives `None`. This also proves the default keymap has `srvr_ctrl`.
  If the test keymap has no `srvr_ctrl`, skip this test and note it in the PR.

**Done when:** `cargo test` passes for the new tests.

---

## Phase 3 — hook into the keyboard path in `src/seat.rs`

**Goal:** a key press that gives `XF86Switch_VT_n` sends `DbusAction::SwitchVt`.
It never reaches clients, IME, or compositor bindings, and its release is
swallowed.

Location: `pub fn handle_keyboard_key` (around line 1775). The current order is:

1. `state.keyboard.update_key(...)` (xkb state updated)
2. swallow the release of an intercepted key (`take_intercepted_keyboard_key`)
3. compositor bindings, only when `!state.session_lock.input_gated()`
4. IME forwarding
5. lock gating, focus, dispatch to the client

Insert a new block **between 2 and 3**, so it also runs while locked and before
IME:

```rust
if key_state == 1 && state.session_active {
    if let Some(vt) = state.keyboard.vt_for_key(key) {
        log::info!("seat VT switch key={} vt={}", key, vt);
        state.seat.intercept_keyboard_key(key);
        dispatcher.dispatch(crate::dbus::DbusAction::SwitchVt { vt });
        return;
    }
}
```

Notes and pitfalls for the implementer:
- `intercept_keyboard_key` makes step 2 swallow the matching release, so the
  client never sees an unbalanced F1 release. When logind then pauses the
  session, `quiesce_for_session_pause` synthesizes releases for every pressed
  key. The F1 release goes through step 2 and is swallowed. Ctrl and Alt releases
  reach the client, which is correct because the client saw their presses. Then
  `intercepted_keyboard_keys` is cleared. Nothing extra is needed. Just do not
  bypass `intercept_keyboard_key`.
- `state.session_active` guard: while paused, input is parked anyway. This only
  avoids sending `SwitchTo` from a stale event during the transition.
- Do not add a check for nesting under X11 here. `Dbus::switch_vt` already does
  nothing when `!took_control` (phase 1).
- How does `seat.rs` reach the dbus model? Check how other code dispatches
  `DbusAction` (for example `DbusAction::SetLockedHint` from the session-lock
  code, or `DevicePauseQuiesced` from `udev.rs`) and follow that pattern. If
  `DbusAction` is dispatched by type, `dispatcher.dispatch(DbusAction::SwitchVt{..})`
  is enough.
- Key repeat: tema delivers press (1) and release (0) only. If a repeat state (2)
  ever shows up, it must not re-trigger. `key_state == 1` already does that.
- Coming back to tema: libinput reopens the devices. Physical Ctrl/Alt releases
  can arrive for keys tema thinks are already released. `KeyboardState::update_key`
  already treats an unknown release as "no change". Nothing to do, but do not
  change that behaviour.

**Tests** (next to the existing `handle_keyboard_key` tests in `seat.rs`. Search
for tests that call `handle_keyboard_key` and use their fixture):
- Ctrl+Alt+F1 press queues one `DbusAction::SwitchVt { vt: 1 }`, and no
  `SeatClientEvent::KeyboardKey` for F1 goes to the focused client.
- The F1 release that follows is swallowed: no client key event, and no
  second `SwitchVt`.
- **While locked** (`state.session_lock` input gated, see how the lock tests set
  this up) the same press still queues `SwitchVt`.
- With `state.session_active = false`, nothing is queued.
- A config binding on the same chord, if one can be expressed, does not run. The
  VT check comes first.
- Plain F1 with no modifiers still goes to the client as usual.

**Done when:** `cargo test seat` passes and `cargo build` has no warnings from
the change.

---

## Phase 4 — docs and config hygiene

1. **ARCHITECTURE.md:** add a short section near the logind/session part (search
   for `PauseDevice` or `session_active`), written in the file's style. Cover:
   - `XF86Switch_VT_1..12` → `Seat.SwitchTo(n)` on the seat object path
   - it runs before bindings, IME, and lock gating, and its key release is
     swallowed
   - it does nothing when nested under X11 (no session control) or during shutdown
   - an error reply only logs `could not switch to VT n: …`
   - the rest (pause, quiesce, resume) is the existing session pause path.
2. **config.toml.example:** one comment line in `[bindings]`:
   `# Ctrl+Alt+F1..F12 switch VT (built in); bindings on those chords never fire.`
3. **Optional config warning:** in the binding compile path (`config.rs` around
   line 1817, where `keysym_from_name` is resolved), if a binding's keysym is
   `XF86Switch_VT_n`, or is `F1..F12` with exactly Ctrl+Alt, `log::warn!` that it
   is shadowed by VT switching. Do not make it an error, so old configs keep
   loading. Add one config test for the warning path if warnings are testable
   there. Otherwise skip the test.

**Done when:** docs updated, `cargo test` passes.

---

## Out of scope

- A `switch-to-vt` config action or IPC command (not wanted).
- keyboard-shortcuts-inhibit protocol (when it is added, it must not block the
  phase 3 path).
- Changing the pause/resume machinery. If a real-world bug shows up there, it
  gets its own task.
