# `text-input-v3` (version 1) and its `input-method-v2` relay — audit and fix plan

## Goal

`zwp_text_input_manager_v3` stays advertised at **version 1** (user decision; do
not advertise version 2). This plan fixes the places where tema's version 1
text-input and its input-method relay differ from the spec, jay and Hyprland.
No new protocol, no new global, no codegen.

Specs (in a toolbox prefix `/run/host`):
- `/usr/share/wayland-protocols/unstable/text-input/text-input-unstable-v3.xml`
  (the XML is version 2; only the version 1 parts apply).
- `protocols/input-method-unstable-v2.xml` (in the repo).

References read for this audit (behavior, not code):
- jay `~/github/jay/src/ifs/wl_seat/text_input.rs` and `text_input/*.rs`:
  one `seat.text_input` slot; `enable` while another text input holds the slot
  is ignored (`do_enable`); a committed `enable` on a connected text input sends
  `activate` again; focus loss disconnects (IME `deactivate` + `done`, text input
  `preedit(null)` + `commit(null)` + `done`), then `leave` + `done`; `enter` +
  `done` on focus; input-method `commit` with a wrong serial is dropped; an
  `activate` clears the input method's pending strings.
- Hyprland `src/protocols/TextInputV3.cpp`, `src/managers/input/TextInput.cpp`,
  `InputMethodRelay.cpp`, `src/protocols/InputMethodV2.cpp`: same
  enable/disable/reset edge model as tema; resets `enabled` when the focused
  surface unmaps; input-method `commit` ignores the serial entirely
  (`m_current = m_pending` always).

Phases run in order, one commit each, tree green after each (`cargo build` with
no new warnings, `cargo test`). Follow the implementer rules of
`PROTOCOLS_ROUND3_PLAN.md` (stage files by name, `cargo fmt`, `git commit -F`,
exact messages, no attribution lines). Line numbers are hints taken at commit
`0e9c9eb`, before `INPUT_TIMESTAMPS_PLAN.md` landed; search for the named
symbol. If a symbol is missing, a signature differs, or a snippet does not match
the surrounding code, **stop and report**. Decisions marked **DEFAULT — Qn** are
open questions: implement the DEFAULT.

**Multi-seat note.** `MULTI_SEAT_PLAN.md` runs after this plan and moves
`SeatState` (including `seat.ime: ImeState`) into per-seat state. This plan adds
state only inside the existing structures: `ZwpTextInputV3` (no new field; a
field is removed), `ImeState` (rule change only), `ZwpInputMethodV2` (two new
fields). They move with their owners; no new seat-global state is introduced.

---

## Audit result

| # | Checklist item | Result | Evidence | Phase |
|---|---|---|---|---|
| A1 | `enter`/`leave` on keyboard focus change | OK | `ime::keyboard_focus_changed` (`src/input/ime.rs:498`) is called from `set_keyboard_focus_with_snapshot` (`src/input/focus.rs:92`) only when focus really changes (early return at `focus.rs:36`). Old surface: `leave` + `done` to objects entered there; new surface: `enter` + `done` to every text input of that client (spec: "send this event to all of them"). | — |
| A2 | Focus between two surfaces of the same client | OK | Same path: leave then enter (test `focus_change_between_two_surfaces_leaves_then_enters`). | — |
| A3 | Subsurfaces, popups | OK | Text input follows the keyboard focus surface, whatever it is. xdg popups with a grab get keyboard focus through the normal path. Popup placement uses `pick::surface_global_origin` of the focus surface (test `a_subsurface_offset_moves_the_anchor`). | — |
| A4 | Session lock | OK (policy kept) | Focus moves to the lock surface through the same path; the input method may still be activated for it (needed by on-screen keyboards); `forward_hardware_key` bypasses the grab and `input_popup_visible` hides popups while `session_lock.input_gated()`. See Q3. | — |
| A4b | Popups across session lock/unlock | OK | No lock or unlock path calls `reposition_popups` (callers: `ime.rs` internal, `zwp_input_method_v2.rs:210`, `zwp_text_input_v3.rs:321`, `wl_surface.rs:3659`). It is covered: `collect_input_popup_render_items` (`src/drm.rs:10329`) checks `input_popup_visible` (which is false while `session_lock.input_gated()`) on every repaint, and lock, unlock and abandon all call `crate::drm::request_outputs` on every covered output (`src/wayland_objects/ext_session_lock_v1.rs:153`, `:235`), so the popup disappears on lock and reappears on unlock without new damage. Unlock also restores keyboard focus (`restore_keyboard_focus_after_unlock`), which repositions when focus changes. | — |
| A5 | Focus to no surface | OK | `new = None`: only leave + IME deactivate. Hyprland also resets `enabled` when the focused surface unmaps or is destroyed (`~/github/Hyprland/src/managers/input/TextInput.cpp:132-165`); in tema that case changes keyboard focus, and after Phase 2 the focus-change `leave` path resets the text input, so it is covered. | — |
| A6 | Consecutive `enable` requests ("compositor must be able to handle consecutive series of the same request"; "This request resets all state") | **GAP** | `commit_kind(true, true, enable_requested=true, disable_requested=false)` returns `Update` (`ime.rs:36-51`), so a committed `enable` on an already enabled object is treated as a plain update: no `activate`, no state reset sent to the IME. Concretely: client enabled, focus leaves (tema keeps `enabled`), focus returns, client sends `enable`+`commit` → `Update` → `note_commit` does not take the slot → the IME is never activated again. | 1 |
| A7 | After `leave`, requests are ignored until the next `enter`; after `enter`/`disable` all state is invalidated | **GAP** | Module doc `zwp_text_input_v3.rs:1-4` and `ime.rs:495-497` say the opposite on purpose ("Requests after `leave` are still applied"). `leave_text_inputs` only clears `entered`; `current` keeps `enabled`, surrounding text, content type and cursor rectangle; a commit without `enter` is applied. Phase 2 also covers the unmapped/destroyed focus surface case (see A5). | 2 |
| A8 | Double-buffering applied on commit only | OK | All setters write `pending`; `commit` copies `pending` to `current` (`zwp_text_input_v3.rs:272`). `set_text_change_cause` resets to `input_method` after commit (`:291`). | — |
| A9 | `done` serial = number of commits | OK | `commit_count` incremented on every commit (`:278`), used by `send_done` (`zwp_text_input_manager_v3.rs:116`). Phase 2 keeps counting ignored commits. | — |
| A10 | Pending state reset on `enable` | OK | `Enable` replaces `pending` with `TextInputState::default()` (`:205-212`), cursor rectangle included. | — |
| A11 | Only one enabled text input per seat ("Requests to enable a text input when another text input is enabled on the same seat must be ignored") | **GAP** | `ImeState::note_commit` (`ime.rs:188`): "A later one replaces the current one". The IME then gets a second `activate` without `deactivate`, and the old text input keeps its preedit. jay ignores (`do_enable`). | 3 |
| A12 | IME state (activate/deactivate/surrounding/cause/content type/done) only for the enabled + focused text input | OK | `relay_text_input_commit` (`ime.rs:259`) sends only when `is_active`/`was_active`; `note_commit` requires `entered == focused`. | — |
| A13 | Commits that change nothing the IME sees still send `done` | **GAP (minor)** | `Update if is_active` always pushes `ImEvent::Done` (`ime.rs:289-292`), e.g. for every cursor-rectangle-only commit (GTK sends one per keystroke). Each `done` bumps the IME serial and, with tema's strict serial check, makes in-flight IME commits stale (see A15). jay sends `done` only when it sent something. | 6 |
| A14 | IME `commit` → delete/preedit/commit string + `done` on the focused text input | OK | `ZwpInputMethodV2::on` `Commit` (`zwp_input_method_v2.rs:156`) → `TextInputClientEvent::ImeCommit` → `deliver_text_input_event` (`ime.rs:652`) re-checks the active slot and sends `delete_surrounding_text`, `preedit_string`, `commit_string`, `done(commit_count)`. | — |
| A15 | IME `commit` serial ("When the compositor receives a commit request with a serial different than the number of past done events, it must proceed as normal, except it should not change the current state") | **GAP** | tema drops the whole batch on any mismatch (`zwp_input_method_v2.rs:160-168`). With A13, an IME that commits key N+1 before reading the `done` caused by the client's reaction to key N loses the keystroke. wlroots/Hyprland never check; jay drops. **DEFAULT — Q1**: accept a commit whose serial is at or after the last `activate`/`deactivate` `done`, drop older ones. | 6 |
| A16 | `activate` resets the IME's pending `commit_string`/`set_preedit_string`/`delete_surrounding_text` | **GAP (minor)** | `deliver_input_method_event` `ImEvent::Activate` (`ime.rs:688`) only sets `active`. jay calls `self.pending.take()` on activate. | 6 |
| A17 | Multiple text inputs per client | OK after Phase 3 | `ImeState.text_inputs: BTreeMap<ClientId, Vec<…>>`, all entered. | 3 |
| A18 | IME arriving after a text input was enabled | OK | `GetInputMethod` calls `relay_existing_activation` (`zwp_input_method_manager_v2.rs:98`): `activate`, full state, `done` (test `an_input_method_that_binds_while_active_is_activated`). | — |
| A19 | IME leaving | OK | `ZwpInputMethodV2::clear_seat`: clears the seat slot, releases the grab, retires popups, clears the active text input's preedit. The slot stays, so a new IME is activated (A18). | — |
| A20 | Second IME (`unavailable` as only event, inert) | OK | `zwp_input_method_manager_v2.rs:90-96`; inert IME requests are ignored via `live` (`is_live`). | — |
| A21 | Inert IME: "Any further requests and events except for the destroy request must be ignored" | **GAP** | `grab_keyboard` on an inert IME disconnects the client with `InvalidMethod` (`zwp_input_method_v2.rs:214-222`). | 7 |
| A22 | Popup `text_input_rectangle` and placement relative to the cursor rectangle | OK | `reposition_popups`/`popup_placement` (`ime.rs:794-891`); event only on change (test `text_input_rectangle_follows_the_cursor_and_hides_when_focus_leaves`). | — |
| A23 | Popup hidden when no text input is active | **GAP** | Destroying the **active** text input (`zwp_text_input_v3.rs` `unregister`) clears the slot and deactivates the IME but never calls `reposition_popups`. `InputPopupRecord.global` stays `Some` and no damage is requested for it: `collect_input_popup_render_items` (`src/drm.rs:10329`) skips the popup on the next repaint, but nothing triggers a repaint of its rectangle, so its pixels stay on screen. Spec: popups "must be visible if and only if the input method is in the active state". | 4 |
| A24 | Popup follows the text input when the focused surface moves | **GAP (partial)** | Repositioning runs on text-input commit, popup surface commit, popup creation and focus change only. A client commit that moves/resizes the focused surface (tiled relayout → configure → commit) leaves the candidate window at the old caret position until the next text-input commit. Phase 4 adds the focused surface's commit as a trigger. Compositor-only moves without any client commit stay uncovered (Q4). | 4 |
| A25 | Keyboard grab forwarding | OK | `forward_hardware_key` (`ime.rs:381`) after compositor bindings (`src/seat.rs:2050`), press/release pairing via `grabbed_keys`, initial keymap + modifiers + repeat info (`deliver_keyboard_grab_event`). The hardware keymap is built once (`state.xkb`, no reload path), so no keymap re-send is needed. | — |
| A26 | Virtual keyboard interaction | OK | `zwp_virtual_keyboard_v1` keys are delivered straight to the focused client and never enter `handle_keyboard_key` (`zwp_virtual_keyboard_v1.rs:1-5`), so an IME's own virtual keyboard cannot loop through its grab. | — |
| A27 | Destroying objects mid-state | OK except A23 | Text input destroy/disconnect: `unregister` → IME `deactivate`+`done`. IME destroy/disconnect: `clear_seat`. Grab release: `release_keyboard_grab` re-sends modifiers. Popup destroy: `dismiss` damages its rectangle. | 4 |
| A28 | Surrounding text ≤ 4000 bytes; cursor/anchor on code point boundaries | OK | `check_surrounding` (`zwp_text_input_v3.rs`) disconnects with `wl_display.invalid_method` (version 1 has no error enum; jay errors too). IME strings > 4000 bytes: `reject_text`. Negative cursor rectangle size: `invalid_method` (jay errors too). | — |
| A29 | Child objects use the bound version | OK | `wl_registry.bind` clamps to the advertised 1 (`src/wayland_objects/wl_registry.rs:93-94`); `GetTextInput` passes `self.version` to `ZwpTextInputV3::new`. | — |
| A30 | Version 2 requests on a version 1 object | **GAP (minor)** | `SetAvailableActions`/`ShowInputPanel`/`HideInputPanel` are logged and ignored (`zwp_text_input_v3.rs:251-256`). tema's convention for a request newer than the object version is `wl_display.invalid_method` + disconnect (e.g. `wl_data_device_manager.rs:85-93`, `zwlr_layer_shell_v1.rs:166-174`), like libwayland's "invalid method" for an opcode above the version. | 5 |
| A31 | ARCHITECTURE.md documents text input | Yes | `ARCHITECTURE.md` "## 5.1 Input methods" (`:162-178`); the relay paragraph (`:170`) describes the behaviors changed by Phases 1, 2, 3 and 6. | 8 |

---

## What already exists (reuse, do not rebuild)

- `src/input/ime.rs`: `TextInputCommitKind` (`:29`), `commit_kind` (`:36`),
  `TextInputRelayChanges` (`:64`), `ImEvent` (`:91`), `ImeState` (`:101`) with
  `note_commit` (`:188`), `relay_text_input_commit` (`:259`), `push_state`
  (`:304`), `deactivate_input_method` (`:345`), `keyboard_focus_changed`
  (`:498`), `leave_text_inputs` (`:525`), `deliver_input_method_event` (`:677`),
  `RepositionInputPopups` (`:760`), `popup_placement` (`:794`),
  `reposition_popups(state: &mut State, dispatcher: &mut Dispatcher)` (`:851`,
  `pub(crate)`).
- `src/wayland_objects/zwp_text_input_v3.rs`: `ZwpTextInputV3` fields (`:39-52`),
  `unregister` (`:169`), `impl Object` (`:186`), `fn on` (`:191`), `commit` (`:272`), tests (`:342-343`) with
  helpers `new_fixture`, `insert_surface`, `dispatch`, `get_text_input`,
  `text_input`, `enable`, `disable`, `set_surrounding`, `commit`,
  `focus_surface`, `drain`, `opcodes` (= `crate::capture::test_sent_opcodes`).
- `src/wayland_objects/zwp_input_method_v2.rs`: `ZwpInputMethodV2` (`:28`),
  `increment_done_count` (`:55`), `Commit` arm (`:156`), `GrabKeyboard` arm
  (`:213`), tests (`:251-`) with helpers `new_fixture` (app client 1 focused on
  surface 5, text input **20** created; IME client 2 with manager 6),
  `string_words`, `drain`, `app_request(fixture, id, opcode, words)`,
  `ime_request(fixture, id, opcode, words)`, `bind_input_method(client, state,
  dispatcher, id)`, `opcodes(dispatcher, object)`, `first_args(dispatcher,
  object, opcode)`, `enable_with_state` (enable, surrounding "hi" 1 1, cause 1,
  content type 4 2, commit).
- `src/wayland_objects/zwp_input_popup_surface_v2.rs` tests (`:333-`): fixture
  with an 800x600 output, app client 1 with surface 5 mapped at (100, 200)
  80x40 and focused, text-input manager **3**, IME client 2 with input method
  **40** bound; helpers `call` (drains post actions), `drain`, `rectangles`,
  `popup_surface(fixture, id)`.
- `src/wayland_objects/zwp_input_method_keyboard_grab_v2.rs` tests (`:170-`):
  helpers `new_fixture` (IME 40 bound), `call`, `drain`, `grab` (grab id 50),
  `events`, `closed`.

Wire opcodes used by the tests:
- `zwp_text_input_v3` requests: destroy 0, enable 1, disable 2,
  set_surrounding_text 3, set_text_change_cause 4, set_content_type 5,
  set_cursor_rectangle 6, commit 7, set_available_actions 8, show_input_panel 9,
  hide_input_panel 10. Events: enter 0, leave 1, preedit_string 2,
  commit_string 3, delete_surrounding_text 4, done 5.
- `zwp_input_method_v2` requests: commit_string 0, set_preedit_string 1,
  delete_surrounding_text 2, commit 3, get_input_popup_surface 4,
  grab_keyboard 5, destroy 6. Events: activate 0, deactivate 1,
  surrounding_text 2, text_change_cause 3, content_type 4, done 5,
  unavailable 6.
- `wl_surface.commit` is request 6. `wl_display.error` is event 0 on object 1
  with args `(object_id, code, message)`.

---

## Phase 1 — A committed `enable` on an enabled text input is a reset

**Goal:** every committed `enable` resets the text input for the IME, as the
spec says ("This request resets all state"; consecutive `enable`s must be
handled). Fixes A6.

### Step 1. `src/input/ime.rs`

1a. Replace the doc comment and body of `TextInputCommitKind`/`commit_kind`
(`:24-51`) with:

```rust
/// How one `zwp_text_input_v3.commit` changed the enabled flag.
///
/// `Enable` and `Disable` are the edges. `Reset` is a committed `enable` on an
/// object that was already enabled, with or without a `disable` before it: the
/// spec makes every `enable` reset the state. Anything else is `Update`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TextInputCommitKind {
    Enable,
    Disable,
    Reset,
    Update,
}

pub(crate) fn commit_kind(
    was_enabled: bool,
    enabled: bool,
    enable_requested: bool,
) -> TextInputCommitKind {
    if !was_enabled && enabled {
        TextInputCommitKind::Enable
    } else if was_enabled && !enabled {
        TextInputCommitKind::Disable
    } else if enabled && enable_requested {
        TextInputCommitKind::Reset
    } else {
        TextInputCommitKind::Update
    }
}
```

1b. In `relay_text_input_commit` (`:259`), replace the `Reset` arm:

```rust
        TextInputCommitKind::Reset if is_active => {
            events.push(ImEvent::Deactivate);
            events.push(ImEvent::Activate);
            push_state(&mut events, relay, FULL_CHANGES);
            events.push(ImEvent::Done);
        }
```

with:

```rust
        TextInputCommitKind::Reset if is_active => {
            // The input method only knows this text input when it already held
            // the slot. Otherwise this is its first activation.
            if was_active {
                events.push(ImEvent::Deactivate);
            }
            events.push(ImEvent::Activate);
            push_state(&mut events, relay, FULL_CHANGES);
            events.push(ImEvent::Done);
        }
```

(DEFAULT — Q2: `deactivate` + `activate` like Hyprland, not `activate` alone
like jay.)

### Step 2. `src/wayland_objects/zwp_text_input_v3.rs`

2a. Remove the field `disable_requested: bool,` (`:46`) and its initializer
`disable_requested: false,` (`:62`).

2b. The `Disable` arm (`:213-216`) becomes:

```rust
            Disable => {
                self.pending.enabled = false;
            }
```

2c. In `fn commit` (`:272`), delete the line
`let disable_requested = self.disable_requested;` and the line
`self.disable_requested = false;`, and replace the `commit_kind` call

```rust
        let kind = ime::commit_kind(
            was_enabled,
            self.current.enabled,
            enable_requested,
            disable_requested,
        );
```

with

```rust
        let kind = ime::commit_kind(was_enabled, self.current.enabled, enable_requested);
```

Nothing else in `commit` changes.

### Tests

In `src/wayland_objects/zwp_text_input_v3.rs` tests, replace the body of
`commit_kinds_follow_the_enabled_edge` (`:504`) with:

```rust
        use crate::input::ime::commit_kind;
        assert_eq!(commit_kind(false, true, true), TextInputCommitKind::Enable);
        assert_eq!(commit_kind(true, false, false), TextInputCommitKind::Disable);
        assert_eq!(commit_kind(true, false, true), TextInputCommitKind::Disable);
        assert_eq!(commit_kind(true, true, true), TextInputCommitKind::Reset);
        assert_eq!(commit_kind(true, true, false), TextInputCommitKind::Update);
        assert_eq!(commit_kind(false, false, false), TextInputCommitKind::Update);
```

In the same module add:

```rust
    #[test]
    fn a_second_enable_while_enabled_keeps_the_slot_and_counts() {
        let mut fixture = new_fixture();
        let surface = fixture.surface;
        focus_surface(&mut fixture, surface);
        get_text_input(&mut fixture, 7).unwrap();
        enable(&mut fixture, 7);
        set_surrounding(&mut fixture, 7, "one", 0, 0);
        commit(&mut fixture, 7);
        enable(&mut fixture, 7);
        commit(&mut fixture, 7);

        let text_input = text_input(&fixture, 7);
        assert_eq!(fixture.state.seat.ime.active_text_input(), Some(text_input));
        assert_eq!(text_input.rref(&fixture.state).commit_count(), 2);
        // `enable` reset the pending state, so the old surrounding text is gone.
        assert!(text_input.rref(&fixture.state).surrounding().is_none());
    }
```

In `src/wayland_objects/zwp_input_method_v2.rs` tests add:

```rust
    #[test]
    fn enable_again_while_enabled_resets_the_input_method() {
        let mut fixture = new_fixture();
        bind_input_method(&mut fixture.ime, &mut fixture.state, &mut fixture.dispatcher, 40);
        enable_with_state(&mut fixture);
        drain(&mut fixture.ime, &mut fixture.state, &mut fixture.dispatcher);
        app_request(&mut fixture, 20, 1, &[]);
        let mut surrounding = string_words("again");
        surrounding.extend([0, 0]);
        app_request(&mut fixture, 20, 3, &surrounding);
        app_request(&mut fixture, 20, 7, &[]);
        drain(&mut fixture.ime, &mut fixture.state, &mut fixture.dispatcher);
        let opcodes = opcodes(&fixture.dispatcher, 40);
        assert_eq!(&opcodes[5..], &[1, 0, 2, 3, 5]);
    }

    #[test]
    fn refocus_with_a_plain_enable_activates_the_input_method_again() {
        let mut fixture = new_fixture();
        bind_input_method(&mut fixture.ime, &mut fixture.state, &mut fixture.dispatcher, 40);
        enable_with_state(&mut fixture);
        crate::input::set_keyboard_focus(&mut fixture.state, &mut fixture.dispatcher, None);
        drain(&mut fixture.app.client, &mut fixture.state, &mut fixture.dispatcher);
        focus(&mut fixture);
        app_request(&mut fixture, 20, 1, &[]);
        app_request(&mut fixture, 20, 7, &[]);
        drain(&mut fixture.ime, &mut fixture.state, &mut fixture.dispatcher);
        // enable batch, deactivate on focus loss, then a fresh activation.
        assert_eq!(opcodes(&fixture.dispatcher, 40), vec![0, 2, 3, 4, 5, 1, 5, 0, 3, 5]);
        assert_eq!(
            fixture
                .state
                .seat
                .ime
                .active_text_input()
                .map(|text_input| u32::from(text_input.wayland_id())),
            Some(20)
        );
    }
```

The existing `reset_deactivates_and_activates_with_one_done` must still pass
unchanged.

**Done when:** `cargo build` with no new warnings and `cargo test` pass; the
diff touches only `src/input/ime.rs` and `src/wayland_objects/zwp_text_input_v3.rs`,
`src/wayland_objects/zwp_input_method_v2.rs` (tests only).

Stage exactly: `git add src/input/ime.rs src/wayland_objects/zwp_text_input_v3.rs src/wayland_objects/zwp_input_method_v2.rs`

**Commit** (stage only this phase's files by name; message exactly):
```
Treat every committed text-input enable as a reset

A committed enable on an already enabled zwp_text_input_v3 was an
update, so a client that re-enabled after getting focus back never
activated the input method again. The spec makes every enable reset the
state, so it is now a reset. The input method only gets deactivate
first when that text input already held the slot. The unused
disable_requested flag is removed.
```

---

## Phase 2 — `leave` resets the text input; commits without `enter` are ignored

**Goal:** after `leave` the object is back to its initial state and every
request is ignored until the next `enter` ("After leave event, compositor must
ignore requests from any text input instances until next enter event"; "After
an enter event or disable request all state information is invalidated").
Commits are still counted (the `done` serial is "the number of commit requests
already issued"). Fixes A7.

### Step 1. `src/wayland_objects/zwp_text_input_v3.rs`

1a. Replace the module doc (`:1-4`) with:

```rust
//! `zwp_text_input_v3`.
//!
//! Requests double-buffer until `commit`. `done.serial` is how many commits this
//! object has received. `leave` resets the object to its initial state, and a
//! `commit` while the object has no `enter` only counts: the spec says requests
//! after `leave` are ignored until the next `enter`.
```

1b. In `impl ZwpTextInputV3`, right after `pub(crate) fn set_entered` (`:79-81`),
add:

```rust
    /// `leave` was queued for this object: back to the initial state. The commit
    /// count is kept, since `done` carries the number of commits ever received.
    pub(crate) fn reset_for_leave(&mut self) {
        self.discard_pending();
        self.current = TextInputState::default();
        self.entered = None;
    }

    fn discard_pending(&mut self) {
        self.pending = TextInputState::default();
        self.enable_requested = false;
        self.surrounding_set = false;
        self.cause_set = false;
        self.content_type_set = false;
    }
```

1c. In `fn commit` (`:272`), right after the line
`self.commit_count = self.commit_count.wrapping_add(1);` insert:

```rust
        if self.entered.is_none() {
            log::debug!(
                "text-input ignored commit without enter id={} count={}",
                u32::from(WaylandId::from(self.id)),
                self.commit_count
            );
            self.discard_pending();
            return;
        }
```

(`self` is `&mut GrabbedObject<Self>`; write `self.discard_pending();` exactly
as above. If it does not compile, **stop and report**.)

### Step 2. `src/input/ime.rs`

2a. In `leave_text_inputs` (`:525`), replace

```rust
            if object.entered() != Some(focus.surface) {
                false
            } else {
                object.set_entered(None);
                true
            }
```

with

```rust
            if object.entered() != Some(focus.surface) {
                false
            } else {
                object.reset_for_leave();
                true
            }
```

2b. Replace the doc comment of `keyboard_focus_changed` (`:492-497`) with:

```rust
/// Keyboard focus moved. Clear the active text input, `leave` objects entered
/// on the old surface, then `enter` every text input of the newly focused client.
///
/// `leave` resets each left object to its initial state (disabled, no
/// surrounding text, content type or cursor rectangle). Commits that arrive
/// before the next `enter` are counted and otherwise ignored, so the client's
/// next committed `enable` is always an `Enable` edge.
```

### Tests (`src/wayland_objects/zwp_text_input_v3.rs`)

1. In `focus_change_between_clients_leaves_the_old_client` (`:634`), replace
   `assert!(text_input(&fixture, 20).rref(&fixture.state).is_enabled());` with
   `assert!(!text_input(&fixture, 20).rref(&fixture.state).is_enabled());`.
2. Add:

```rust
    #[test]
    fn a_commit_without_enter_counts_but_is_ignored() {
        let mut fixture = new_fixture();
        get_text_input(&mut fixture, 7).unwrap();
        enable(&mut fixture, 7);
        set_surrounding(&mut fixture, 7, "x", 0, 0);
        commit(&mut fixture, 7);

        let text_input = text_input(&fixture, 7);
        assert_eq!(text_input.rref(&fixture.state).commit_count(), 1);
        assert!(!text_input.rref(&fixture.state).is_enabled());
        assert!(text_input.rref(&fixture.state).surrounding().is_none());
        assert!(fixture.state.seat.ime.active_text_input().is_none());

        let surface = fixture.surface;
        focus_surface(&mut fixture, surface);
        assert!(crate::capture::test_sent_arg(&fixture.dispatcher, 7, 5, 1));
        enable(&mut fixture, 7);
        commit(&mut fixture, 7);
        assert_eq!(fixture.state.seat.ime.active_text_input(), Some(text_input));
    }

    #[test]
    fn leave_resets_the_state_and_the_next_enable_is_an_edge() {
        let mut fixture = new_fixture();
        let first = fixture.surface;
        let other = insert_surface(&mut fixture.client, &mut fixture.state, 9);
        focus_surface(&mut fixture, first);
        get_text_input(&mut fixture, 7).unwrap();
        enable(&mut fixture, 7);
        set_surrounding(&mut fixture, 7, "abc", 1, 1);
        commit(&mut fixture, 7);

        focus_surface(&mut fixture, other);
        let text_input = text_input(&fixture, 7);
        assert!(!text_input.rref(&fixture.state).is_enabled());
        assert!(text_input.rref(&fixture.state).surrounding().is_none());
        assert_eq!(text_input.rref(&fixture.state).entered(), Some(other));
        assert_eq!(text_input.rref(&fixture.state).commit_count(), 1);

        enable(&mut fixture, 7);
        commit(&mut fixture, 7);
        assert_eq!(fixture.state.seat.ime.active_text_input(), Some(text_input));
    }
```

The Phase 1 test `refocus_with_a_plain_enable_activates_the_input_method_again`
must still pass unchanged (the commit is now an `Enable` edge instead of a
`Reset`, and produces the same `[0, 3, 5]` batch).

**Done when:** `cargo build` with no new warnings and `cargo test` pass; the
diff touches only `src/wayland_objects/zwp_text_input_v3.rs` and `src/input/ime.rs`.

Stage exactly: `git add src/wayland_objects/zwp_text_input_v3.rs src/input/ime.rs`

**Commit** (stage only this phase's files by name; message exactly):
```
Reset text inputs on leave and ignore commits until enter

The spec invalidates all text-input state on leave and asks the
compositor to ignore requests until the next enter. tema kept the
enabled flag and the surrounding text, and applied commits without an
enter. leave now resets the object to its initial state, and a commit
without an enter only increments the done serial.
```

---

## Phase 3 — Only one enabled text input per seat

**Goal:** "Requests to enable a text input when another text input is enabled
on the same seat must be ignored by compositor." An `Enable`/`Reset` commit
takes the slot only when it is free or already held by the same object. The
ignored object keeps `current.enabled = true` but is not active; it is not
promoted when the active one disables (jay behavior, DEFAULT — Q5). Its next
committed `enable` is a `Reset` (Phase 1) and takes the slot if it is free.
Fixes A11.

### Step 1. `src/input/ime.rs`, `ImeState::note_commit` (`:185-208`)

Replace the doc comment and the function with:

```rust
    /// `Enable` and `Reset` take the active slot when this object is entered on
    /// the keyboard focus and the slot is free (or already this object). An
    /// enable while another text input holds the slot is ignored, as the spec
    /// requires. `Disable` clears the slot only when this object holds it.
    pub(crate) fn note_commit(
        &mut self,
        text_input: Resolved<ZwpTextInputV3Id>,
        kind: TextInputCommitKind,
        entered: Option<Resolved<WlSurfaceId>>,
        focused_surface: Option<Resolved<WlSurfaceId>>,
    ) {
        let on_focus = entered.is_some() && entered == focused_surface;
        match kind {
            TextInputCommitKind::Enable | TextInputCommitKind::Reset if on_focus => {
                match self.active_text_input {
                    None => self.active_text_input = Some(text_input),
                    Some(active) if active == text_input => {}
                    Some(_) => {
                        log::debug!(
                            "text-input enable ignored: another text input is enabled id={}",
                            u32::from(text_input.wayland_id())
                        );
                    }
                }
            }
            TextInputCommitKind::Disable if self.active_text_input == Some(text_input) => {
                self.active_text_input = None;
            }
            TextInputCommitKind::Enable
            | TextInputCommitKind::Disable
            | TextInputCommitKind::Reset
            | TextInputCommitKind::Update => {}
        }
    }
```

Also update the module doc line 3 of `ime.rs`
(`//! One text input can be active. One input method receives its state and`)
to:

```rust
//! One text input can be active per seat; an enable from another one is
//! ignored. One input method receives its state and
```

so that the module doc reads as one paragraph (keep the rest of the lines).

### Tests

In `src/wayland_objects/zwp_text_input_v3.rs` replace the whole test
`disable_clears_only_the_active_text_input` (`:549-570`) with:

```rust
    #[test]
    fn a_second_enable_on_the_seat_is_ignored() {
        let mut fixture = new_fixture();
        let surface = fixture.surface;
        focus_surface(&mut fixture, surface);
        get_text_input(&mut fixture, 7).unwrap();
        get_text_input(&mut fixture, 8).unwrap();
        enable(&mut fixture, 7);
        commit(&mut fixture, 7);
        enable(&mut fixture, 8);
        commit(&mut fixture, 8);
        assert_eq!(fixture.state.seat.ime.active_text_input(), Some(text_input(&fixture, 7)));

        disable(&mut fixture, 8);
        commit(&mut fixture, 8);
        assert_eq!(fixture.state.seat.ime.active_text_input(), Some(text_input(&fixture, 7)));

        disable(&mut fixture, 7);
        commit(&mut fixture, 7);
        assert!(fixture.state.seat.ime.active_text_input().is_none());
        assert!(!text_input(&fixture, 7).rref(&fixture.state).is_enabled());

        enable(&mut fixture, 8);
        commit(&mut fixture, 8);
        assert_eq!(fixture.state.seat.ime.active_text_input(), Some(text_input(&fixture, 8)));
    }
```

In `src/wayland_objects/zwp_input_method_v2.rs` tests add:

```rust
    #[test]
    fn a_second_text_input_does_not_take_the_input_method() {
        let mut fixture = new_fixture();
        get_text_input(&mut fixture, 21);
        bind_input_method(&mut fixture.ime, &mut fixture.state, &mut fixture.dispatcher, 40);
        enable_with_state(&mut fixture);
        drain(&mut fixture.ime, &mut fixture.state, &mut fixture.dispatcher);
        let before = opcodes(&fixture.dispatcher, 40).len();

        app_request(&mut fixture, 21, 1, &[]);
        app_request(&mut fixture, 21, 7, &[]);
        drain(&mut fixture.ime, &mut fixture.state, &mut fixture.dispatcher);
        assert_eq!(opcodes(&fixture.dispatcher, 40).len(), before);
        assert_eq!(
            fixture
                .state
                .seat
                .ime
                .active_text_input()
                .map(|text_input| u32::from(text_input.wayland_id())),
            Some(20)
        );

        // The first one disables; the ignored one enables again and is activated
        // without a deactivate, since the input method never knew it.
        app_request(&mut fixture, 20, 2, &[]);
        app_request(&mut fixture, 20, 7, &[]);
        app_request(&mut fixture, 21, 1, &[]);
        app_request(&mut fixture, 21, 7, &[]);
        drain(&mut fixture.ime, &mut fixture.state, &mut fixture.dispatcher);
        assert_eq!(&opcodes(&fixture.dispatcher, 40)[before..], &[1, 5, 0, 3, 5]);
        assert_eq!(
            fixture
                .state
                .seat
                .ime
                .active_text_input()
                .map(|text_input| u32::from(text_input.wayland_id())),
            Some(21)
        );
    }
```

(`get_text_input(fixture, id)` is the existing helper of that module; it
creates the object on the focused app client, so 21 is entered.)

**Done when:** `cargo build` with no new warnings and `cargo test` pass; the
diff touches only `src/input/ime.rs`, `src/wayland_objects/zwp_text_input_v3.rs`
(tests) and `src/wayland_objects/zwp_input_method_v2.rs` (tests).

Stage exactly: `git add src/input/ime.rs src/wayland_objects/zwp_text_input_v3.rs src/wayland_objects/zwp_input_method_v2.rs`

**Commit** (stage only this phase's files by name; message exactly):
```
Ignore a text-input enable while another one is enabled

The spec says an enable must be ignored while another text input is
enabled on the seat. tema let the later one replace the active one,
which sent the input method a second activate without a deactivate.
The active slot is now taken only when it is free.
```

---

## Phase 4 — Input-method popups: hide after the active text input is destroyed, follow the focused surface

**Goal:** fixes A23 and the client-commit part of A24.

### Step 1. `src/wayland_objects/zwp_text_input_v3.rs`, `fn unregister` (`:169`)

Replace

```rust
        if state.seat.ime.unregister_text_input(text_input) {
            let skip = disconnecting.then_some(client.client_id());
            ime::deactivate_input_method(state, dispatcher, skip);
        }
```

with

```rust
        if state.seat.ime.unregister_text_input(text_input) {
            let skip = disconnecting.then_some(client.client_id());
            ime::deactivate_input_method(state, dispatcher, skip);
            // No active text input any more: hide the popups and damage where
            // they were drawn.
            ime::reposition_popups(state, dispatcher);
        }
```

(`dispatcher` is `&mut ClientDispatcher`; it is already passed to
`deactivate_input_method`, which takes `&mut Dispatcher`, so the same deref
works for `reposition_popups`.)

### Step 2. `src/wayland_objects/wl_surface.rs`, end of `fn apply_update` (`:3658`)

Replace

```rust
        if this.role == Role::InputPopup {
            dispatcher.dispatch_post_action(crate::input::ime::RepositionInputPopups);
        }
```

with

```rust
        if this.role == Role::InputPopup {
            dispatcher.dispatch_post_action(crate::input::ime::RepositionInputPopups);
        } else if !state.seat.ime.input_popups().is_empty()
            && state.seat.ime.active_text_input().is_some()
            && state
                .seat
                .keyboard_focus()
                .is_some_and(|focus| focus.surface == resolved_surface)
        {
            // The surface with the caret moved or resized: keep the candidate
            // window next to the cursor rectangle. Only while a text input is
            // active, and only for the focused surface: `reposition_popups`
            // always damages and refreshes outputs, and an input method such as
            // fcitx5 keeps a popup object alive from startup, so a looser test
            // would add that work to every commit of every surface.
            dispatcher.dispatch_post_action(crate::input::ime::RepositionInputPopups);
        }
```

All three conditions are required. `state.seat.ime.active_text_input()` is
`pub(crate)` (`ime.rs:152`).

`resolved_surface` is the `Resolved<WlSurfaceId>` bound at the top of
`apply_update` (`let resolved_surface = client.resolve_this(&this, state);`,
`:3313`). `state.seat.ime.input_popups()` is `pub(crate)` (`ime.rs:230`).

### Tests (`src/wayland_objects/zwp_input_popup_surface_v2.rs`, test module)

Add `fn popup_setup(fixture: &mut Fixture) -> Resolved<WlSurfaceId>` next to
`popup_surface`, copying the first eleven statements of
`text_input_rectangle_follows_the_cursor_and_hides_when_focus_leaves`:

```rust
    /// Popup 70 on IME surface 7 (40x30), text input 9 enabled on app surface 5
    /// with cursor (10, 20, 8, 16). The popup ends at (110, 236).
    fn popup_setup(fixture: &mut Fixture) -> Resolved<WlSurfaceId> {
        let popup = popup_surface(fixture, 7);
        call(&mut fixture.ime, &mut fixture.state, &mut fixture.dispatcher, 40, 4, &[70, 7])
            .unwrap();
        popup
            .ref_mut(&mut fixture.state)
            .test_map(ObjectId::from(7usize), 0, 0, 40, 30);
        call(&mut fixture.app, &mut fixture.state, &mut fixture.dispatcher, 3, 1, &[9, 4]).unwrap();
        call(&mut fixture.app, &mut fixture.state, &mut fixture.dispatcher, 9, 1, &[]).unwrap();
        call(&mut fixture.app, &mut fixture.state, &mut fixture.dispatcher, 9, 6, &[10, 20, 8, 16])
            .unwrap();
        call(&mut fixture.app, &mut fixture.state, &mut fixture.dispatcher, 9, 7, &[]).unwrap();
        drain(&mut fixture.ime, &mut fixture.state, &mut fixture.dispatcher);
        assert_eq!(
            fixture.state.seat.ime.popup_global(popup),
            Some(RectI { x: 110, y: 236, width: 40, height: 30 })
        );
        popup
    }
```

Then add:

```rust
    #[test]
    fn destroying_the_active_text_input_hides_the_popup() {
        let mut fixture = new_fixture();
        let popup = popup_setup(&mut fixture);
        call(&mut fixture.app, &mut fixture.state, &mut fixture.dispatcher, 9, 0, &[]).unwrap();
        assert_eq!(fixture.state.seat.ime.popup_global(popup), None);
    }

    #[test]
    fn a_commit_of_the_focused_surface_moves_the_popup() {
        let mut fixture = new_fixture();
        let popup = popup_setup(&mut fixture);
        let surface = fixture.surface;
        surface
            .ref_mut(&mut fixture.state)
            .test_map(ObjectId::from(5usize), 300, 200, 80, 40);
        // Nothing repositioned yet: the popup is still at the old caret.
        assert_eq!(
            fixture.state.seat.ime.popup_global(popup),
            Some(RectI { x: 110, y: 236, width: 40, height: 30 })
        );
        call(&mut fixture.app, &mut fixture.state, &mut fixture.dispatcher, 5, 6, &[]).unwrap();
        assert_eq!(
            fixture.state.seat.ime.popup_global(popup),
            Some(RectI { x: 310, y: 236, width: 40, height: 30 })
        );
        assert_eq!(rectangles(&fixture.dispatcher, 70).len(), 1);
    }
```

The last assertion checks that the caret did not move relative to the popup, so
no new `text_input_rectangle` was sent. Run this test right after Step 2. If it
fails, **stop and report**; do not modify the hook.

Also add a test that a commit from a surface that does not have keyboard focus
does not reposition:

```rust
    #[test]
    fn a_commit_of_another_surface_does_not_move_the_popup() {
        let mut fixture = new_fixture();
        let popup = popup_setup(&mut fixture);
        let (other, _) = fixture.app.insert_object(
            &mut fixture.state,
            WlSurface::new(WlSurfaceId::from(8), fixture.app.client_id(), 6),
        );
        fixture.state.register_root_surface(other);
        other
            .ref_mut(&mut fixture.state)
            .test_map(ObjectId::from(8usize), 0, 0, 10, 10);
        let surface = fixture.surface;
        surface
            .ref_mut(&mut fixture.state)
            .test_map(ObjectId::from(5usize), 300, 200, 80, 40);
        call(&mut fixture.app, &mut fixture.state, &mut fixture.dispatcher, 8, 6, &[]).unwrap();
        // Surface 8 is not the keyboard focus: the popup stays where it was.
        assert_eq!(
            fixture.state.seat.ime.popup_global(popup),
            Some(RectI { x: 110, y: 236, width: 40, height: 30 })
        );
    }
```

(`WlSurface` and `WlSurfaceId` are already imported by that test module.)

Do not modify the existing test
`text_input_rectangle_follows_the_cursor_and_hides_when_focus_leaves`.

**Done when:** `cargo build` with no new warnings and `cargo test` pass; the
diff touches only `src/wayland_objects/zwp_text_input_v3.rs`,
`src/wayland_objects/wl_surface.rs` and
`src/wayland_objects/zwp_input_popup_surface_v2.rs` (tests).

Stage exactly: `git add src/wayland_objects/zwp_text_input_v3.rs src/wayland_objects/wl_surface.rs src/wayland_objects/zwp_input_popup_surface_v2.rs`

**Commit** (stage only this phase's files by name; message exactly):
```
Keep input-method popups in step with the text input

Destroying the active text input left the candidate window's last
rectangle undamaged, so it stayed on screen. The popups are now
recomputed when that happens. They are also recomputed when the
keyboard-focused surface commits, so the popup follows a window that
moved or resized.
```

---

## Phase 5 — Version 2 requests on a version 1 text input are protocol errors

**Goal:** fixes A30, using tema's convention for requests newer than the
object version.

### Step 1. `src/wayland_objects/zwp_text_input_v3.rs`, `on` (`:251`)

Replace

```rust
            SetAvailableActions { .. } | ShowInputPanel | HideInputPanel => {
                log::debug!(
                    "text-input ignored version 2 request on version {} object",
                    self.version
                );
            }
```

with

```rust
            SetAvailableActions { .. } | ShowInputPanel | HideInputPanel => {
                // Version 2 requests. The manager is advertised at version 1, so
                // no text input reaches version 2.
                client.protocol_violation_disconnect(
                    dispatcher,
                    self.id.into(),
                    wl_display::Error::InvalidMethod as u32,
                    format!(
                        "zwp_text_input_v3 request needs version 2; this object is version {}",
                        self.version
                    ),
                );
                return Ok(());
            }
```

Also update the module doc of `src/wayland_objects/zwp_text_input_manager_v3.rs`
(`:1-4`) to:

```rust
//! `zwp_text_input_manager_v3`, advertised at version 1.
//!
//! The installed XML is version 2. Version 2 requests still parse, and the
//! text-input object answers them with `wl_display.invalid_method`.
```

### Tests (`src/wayland_objects/zwp_text_input_v3.rs`)

```rust
    #[test]
    fn a_version_two_request_on_a_version_one_object_disconnects() {
        let mut fixture = new_fixture();
        get_text_input(&mut fixture, 7).unwrap();
        let object = text_input(&fixture, 7).object_id();
        dispatch(&mut fixture, object, 7, 9, &[]).unwrap();
        assert!(fixture.dispatcher.test_has_queued_action(|action: &crate::clients::ClientManagerAction| {
            matches!(action, crate::clients::ClientManagerAction::Close { id } if *id == ClientId::from_raw(1))
        }));
        let mut code = None;
        fixture
            .dispatcher
            .test_for_each_queued_action::<crate::io_uring::model::IoUringAction>(|action| {
                if let crate::io_uring::model::IoUringAction::Sendmsg { buffer, .. } = action {
                    if buffer.len() >= 16
                        && u32::from_ne_bytes(buffer[0..4].try_into().unwrap()) == 1
                        && u32::from_ne_bytes(buffer[4..8].try_into().unwrap()) & 0xffff == 0
                    {
                        code = Some(u32::from_ne_bytes(buffer[12..16].try_into().unwrap()));
                    }
                }
            });
        assert_eq!(
            code,
            Some(crate::protocol_generated::wl_display::Error::InvalidMethod as u32)
        );
    }
```

**Done when:** `cargo build` with no new warnings and `cargo test` pass; the
diff touches only `src/wayland_objects/zwp_text_input_v3.rs` and
`src/wayland_objects/zwp_text_input_manager_v3.rs`.

Stage exactly: `git add src/wayland_objects/zwp_text_input_v3.rs src/wayland_objects/zwp_text_input_manager_v3.rs`

**Commit** (stage only this phase's files by name; message exactly):
```
Reject text-input version 2 requests on version 1 objects

zwp_text_input_v3 is advertised at version 1, but the generated parser
accepts set_available_actions, show_input_panel and hide_input_panel.
They were silently ignored. Like other requests newer than the bound
version, they now raise wl_display.invalid_method.
```

---

## Phase 6 — Input-method serials: accept commits that are only behind on state updates

**Goal:** fixes A13, A15, A16.

Decision (DEFAULT — Q1): an input-method `commit(serial)` is **current** when
`serial` lies between the `done` that completed the last `activate`/`deactivate`
batch (`activation_serial`) and the latest `done` (`done_count`), inclusive.
A current commit is forwarded even when `serial != done_count` (the IME only
missed surrounding-text/content-type updates; the spec says "proceed as
normal"). An older or future serial is dropped with its pending strings, as
today: the IME composed it for an activation that is gone. Wrapping-safe test:
`done_count - serial <= done_count - activation_serial` in `u32` wrapping
arithmetic.

### Step 1. `src/wayland_objects/zwp_input_method_v2.rs`

1a. Replace the module doc (`:1-5`) with:

```rust
//! `zwp_input_method_v2`.
//!
//! `done_count` is the number of `done` events sent. A `commit` is forwarded
//! when its serial is at or after the `done` that completed the last
//! `activate`/`deactivate`, even if later `done`s (state updates) were not seen
//! yet. An older serial drops the pending batch. `activate` drops pending
//! strings. The keyboard grab routes hardware keys. Popup surfaces take the
//! input-popup role.
```

1b. Add two fields to `ZwpInputMethodV2` after `done_count: u32,`:

```rust
    /// `done_count` after the `done` that applied the last activate/deactivate.
    activation_serial: u32,
    /// An activate/deactivate was sent and its `done` was not sent yet.
    activation_pending: bool,
```

and initialize them in `new` after `done_count: 0,`:

```rust
            activation_serial: 0,
            activation_pending: false,
```

1c. Replace `increment_done_count` (`:55-57`) with:

```rust
    pub(crate) fn increment_done_count(&mut self) {
        self.done_count = self.done_count.wrapping_add(1);
        if self.activation_pending {
            self.activation_pending = false;
            self.activation_serial = self.done_count;
        }
    }

    /// An `activate` or `deactivate` was sent; the next `done` applies it.
    pub(crate) fn note_activation_change(&mut self) {
        self.activation_pending = true;
    }

    /// `activate` resets the pending commit string, preedit and delete.
    pub(crate) fn reset_pending_text(&mut self) {
        self.pending = PendingText::default();
    }

    /// `serial` is at or after the last activation change and not in the future.
    fn commit_serial_current(&self, serial: u32) -> bool {
        self.done_count.wrapping_sub(serial)
            <= self.done_count.wrapping_sub(self.activation_serial)
    }
```

1d. In `on`, replace the start of the `Commit { serial }` arm

```rust
                if serial != self.done_count {
                    log::debug!(
                        "input-method dropped commit serial={} done_count={}",
                        serial,
                        self.done_count
                    );
                    self.pending = PendingText::default();
                    return Ok(());
                }
```

with

```rust
                if !self.commit_serial_current(serial) {
                    log::debug!(
                        "input-method dropped commit serial={} activation_serial={} done_count={}",
                        serial,
                        self.activation_serial,
                        self.done_count
                    );
                    self.pending = PendingText::default();
                    return Ok(());
                }
                if serial != self.done_count {
                    log::debug!(
                        "input-method forwarded commit behind on state serial={} done_count={}",
                        serial,
                        self.done_count
                    );
                }
```

The rest of the arm is unchanged.

### Step 2. `src/input/ime.rs`

2a. In `deliver_input_method_event` (`:677`), replace the `Activate` and
`Deactivate` arms with:

```rust
            ImEvent::Activate => {
                object.set_active(true);
                object.reset_pending_text();
                object.note_activation_change();
                object.send_activate(dispatcher);
            }
            ImEvent::Deactivate => {
                object.set_active(false);
                object.note_activation_change();
                object.send_deactivate(dispatcher);
            }
```

2b. In `relay_text_input_commit`, replace the `Update` arm

```rust
        TextInputCommitKind::Update if is_active => {
            push_state(&mut events, relay, changes);
            events.push(ImEvent::Done);
        }
```

with

```rust
        TextInputCommitKind::Update if is_active => {
            // A commit that changed nothing the input method sees (for example
            // only the cursor rectangle) sends no `done`.
            push_state(&mut events, relay, changes);
            if !events.is_empty() {
                events.push(ImEvent::Done);
            }
        }
```

### Tests (`src/wayland_objects/zwp_input_method_v2.rs`)

The existing `the_input_method_commit_serial_must_match_and_forwards_once`
(serial 99 is in the future → dropped; serial 1 forwarded) and
`a_commit_after_focus_loss_does_not_reach_the_text_input` must pass unchanged.
Add:

```rust
    #[test]
    fn a_commit_behind_only_on_state_updates_is_forwarded() {
        let mut fixture = new_fixture();
        bind_input_method(&mut fixture.ime, &mut fixture.state, &mut fixture.dispatcher, 40);
        enable_with_state(&mut fixture);
        app_request(&mut fixture, 20, 5, &[8, 3]);
        app_request(&mut fixture, 20, 7, &[]);
        drain(&mut fixture.ime, &mut fixture.state, &mut fixture.dispatcher);
        // Two dones sent; the input method answers the first one.
        let text = string_words("yo");
        ime_request(&mut fixture, 40, 0, &text);
        ime_request(&mut fixture, 40, 3, &[1]);
        drain(&mut fixture.app.client, &mut fixture.state, &mut fixture.dispatcher);
        assert_eq!(first_args(&fixture.dispatcher, 20, 3), vec![3]);
    }

    #[test]
    fn a_commit_from_before_a_reset_is_dropped() {
        let mut fixture = new_fixture();
        bind_input_method(&mut fixture.ime, &mut fixture.state, &mut fixture.dispatcher, 40);
        enable_with_state(&mut fixture);
        app_request(&mut fixture, 20, 2, &[]);
        app_request(&mut fixture, 20, 1, &[]);
        app_request(&mut fixture, 20, 7, &[]);
        drain(&mut fixture.ime, &mut fixture.state, &mut fixture.dispatcher);
        let text = string_words("yo");
        ime_request(&mut fixture, 40, 0, &text);
        ime_request(&mut fixture, 40, 3, &[1]);
        drain(&mut fixture.app.client, &mut fixture.state, &mut fixture.dispatcher);
        assert!(first_args(&fixture.dispatcher, 20, 3).is_empty());

        let text = string_words("ok");
        ime_request(&mut fixture, 40, 0, &text);
        ime_request(&mut fixture, 40, 3, &[2]);
        drain(&mut fixture.app.client, &mut fixture.state, &mut fixture.dispatcher);
        assert_eq!(first_args(&fixture.dispatcher, 20, 3), vec![3]);
    }

    #[test]
    fn a_cursor_rectangle_only_commit_sends_nothing_to_the_input_method() {
        let mut fixture = new_fixture();
        bind_input_method(&mut fixture.ime, &mut fixture.state, &mut fixture.dispatcher, 40);
        enable_with_state(&mut fixture);
        drain(&mut fixture.ime, &mut fixture.state, &mut fixture.dispatcher);
        let before = opcodes(&fixture.dispatcher, 40).len();
        app_request(&mut fixture, 20, 6, &[1, 2, 3, 4]);
        app_request(&mut fixture, 20, 7, &[]);
        drain(&mut fixture.ime, &mut fixture.state, &mut fixture.dispatcher);
        assert_eq!(opcodes(&fixture.dispatcher, 40).len(), before);
    }

    #[test]
    fn activate_drops_strings_queued_while_inactive() {
        let mut fixture = new_fixture();
        bind_input_method(&mut fixture.ime, &mut fixture.state, &mut fixture.dispatcher, 40);
        let text = string_words("zz");
        ime_request(&mut fixture, 40, 0, &text);
        enable_with_state(&mut fixture);
        drain(&mut fixture.ime, &mut fixture.state, &mut fixture.dispatcher);
        let dones = |dispatcher: &Dispatcher| {
            opcodes(dispatcher, 20)
                .into_iter()
                .filter(|opcode| *opcode == 5)
                .count()
        };
        let before = dones(&fixture.dispatcher);
        ime_request(&mut fixture, 40, 3, &[1]);
        drain(&mut fixture.app.client, &mut fixture.state, &mut fixture.dispatcher);
        assert!(first_args(&fixture.dispatcher, 20, 3).is_empty());
        // The empty commit still reaches the text input as a bare done.
        assert_eq!(dones(&fixture.dispatcher), before + 1);
    }
```

(In `a_commit_from_before_a_reset_is_dropped`, the reset batch is
`deactivate, activate, text_change_cause, done`, so `done_count` and
`activation_serial` are both 2 after the drain.)

**Done when:** `cargo build` with no new warnings and `cargo test` pass; the
diff touches only `src/wayland_objects/zwp_input_method_v2.rs` and
`src/input/ime.rs`.

Stage exactly: `git add src/wayland_objects/zwp_input_method_v2.rs src/input/ime.rs`

**Commit** (stage only this phase's files by name; message exactly):
```
Forward input-method commits that only missed state updates

The input method had to echo the very last done serial, and every
text-input commit sent a done, even for a cursor rectangle. A keystroke
committed while the client's surrounding-text update was in flight was
dropped. A commit is now forwarded when its serial is at or after the
last activate or deactivate. Commits that change nothing the input
method sees no longer send done, and activate drops strings queued
before it, as the spec says.
```

---

## Phase 7 — `grab_keyboard` on an inert input method is ignored

**Goal:** fixes A21. An input method that received `unavailable` must ignore
every request but `destroy`. The new id still needs an object.

### Step 1. `src/wayland_objects/zwp_input_method_v2.rs`, `GrabKeyboard` arm (`:213`)

Replace

```rust
                if !live {
                    client.protocol_violation_disconnect(
                        dispatcher,
                        self.id.into(),
                        wl_display::Error::InvalidMethod as u32,
                        "zwp_input_method_v2.grab_keyboard requires the seat's input method",
                    );
                    return Ok(());
                }
```

with

```rust
                if !live {
                    // `unavailable`: requests other than destroy are ignored.
                    // The grab object exists but is never registered, so it gets
                    // no events and its release changes nothing.
                    client.insert_object(state, ZwpInputMethodKeyboardGrabV2::new(keyboard));
                    log::debug!("input-method ignored grab_keyboard on an inert input method");
                    return Ok(());
                }
```

The "already has a grab" error below stays.

### Tests (`src/wayland_objects/zwp_input_method_keyboard_grab_v2.rs`)

Replace the test `a_second_grab_and_a_grab_on_an_inert_input_method_are_errors`
(`:437-463`) with two tests:

```rust
    #[test]
    fn a_second_grab_is_an_error() {
        let mut fixture = new_fixture();
        grab(&mut fixture);
        call(&mut fixture.ime, &mut fixture.state, &mut fixture.dispatcher, 40, 5, &[51]).unwrap();
        assert!(closed(&fixture.dispatcher, fixture.ime.client_id()));
        let code = events(&fixture.dispatcher, 1)
            .into_iter()
            .find_map(|(opcode, args)| (opcode == 0 && args.len() >= 2).then_some(args[1]));
        assert_eq!(code, Some(wl_display::Error::InvalidMethod as u32));
    }

    #[test]
    fn a_grab_on_an_inert_input_method_is_ignored() {
        let mut fixture = new_fixture();
        grab(&mut fixture);
        let mut other = Client::new_for_tests(ClientId::from_raw(3));
        let _ = other
            .insert_object(&mut fixture.state, WlSeat::new(WlSeatId::from(4)))
            .0;
        let _ = other
            .insert_object(
                &mut fixture.state,
                ZwpInputMethodManagerV2::new(ZwpInputMethodManagerV2Id::from(6), 1),
            )
            .0;
        call(&mut other, &mut fixture.state, &mut fixture.dispatcher, 6, 0, &[4, 41]).unwrap();
        call(&mut other, &mut fixture.state, &mut fixture.dispatcher, 41, 5, &[60]).unwrap();
        assert!(!closed(&fixture.dispatcher, other.client_id()));
        assert!(other.object_id_for_wayland(60).is_some());
        assert_eq!(
            fixture
                .state
                .seat
                .ime
                .keyboard_grab()
                .map(|grab| u32::from(grab.wayland_id())),
            Some(50)
        );

        crate::seat::handle_keyboard_key(&mut fixture.state, &mut fixture.dispatcher, 20, 1, 8);
        drain(&mut other, &mut fixture.state, &mut fixture.dispatcher);
        assert!(events(&fixture.dispatcher, 60).is_empty());

        call(&mut other, &mut fixture.state, &mut fixture.dispatcher, 60, 0, &[]).unwrap();
        assert!(fixture.state.seat.ime.keyboard_grab().is_some());
    }
```

**Done when:** `cargo build` with no new warnings and `cargo test` pass; the
diff touches only `src/wayland_objects/zwp_input_method_v2.rs` and
`src/wayland_objects/zwp_input_method_keyboard_grab_v2.rs` (tests).

Stage exactly: `git add src/wayland_objects/zwp_input_method_v2.rs src/wayland_objects/zwp_input_method_keyboard_grab_v2.rs`

**Commit** (stage only this phase's files by name; message exactly):
```
Ignore grab_keyboard on an unavailable input method

After unavailable, the spec says every request but destroy is ignored.
grab_keyboard on such an input method disconnected the client. It now
creates an inert grab object that never receives events.
```

---

## Phase 8 — Documentation

**Goal:** `ARCHITECTURE.md` section 5.1 describes the new behavior.

1. In `ARCHITECTURE.md`, replace the whole paragraph that starts with
   `The relay lives in \`src/input/ime.rs\`.` (`:170`) with:

   ```markdown
   The relay lives in `src/input/ime.rs`. One text input per seat is active. A committed `enable` on the focused surface takes that slot when it is free and sends `activate`, the current state, and `done` to the input method; an `enable` while another text input holds the slot is ignored, as the spec requires. Every committed `enable` resets the state: on an object that already holds the slot it sends `deactivate`, `activate`, the state, and `done`. Later commits send only the fields that changed, and no `done` when nothing the input method sees changed (a cursor rectangle alone). The input method's `commit` is forwarded when its serial is at or after the `done` that completed the last `activate` or `deactivate`, even if it missed later state updates; an older serial drops the pending strings. `activate` also drops strings queued before it. A forwarded commit reaches the active text input as delete, preedit, commit string, then `done`. A focus change clears the preedit, deactivates the input method, leaves the old client's text inputs, and enters every text input of the new client. `leave` resets a text input to its initial state, and its commits are counted but ignored until the next `enter`, so the client's next `enable` is a real edge.
   ```

2. In the same section, at the end of the `zwp_input_popup_surface_v2`
   paragraph (`:176`, ends with `never takes keyboard focus.`), append:
   ` It is recomputed when the text input commits, when the popup commits, when keyboard focus changes, when the keyboard-focused surface commits, and when the active text input is destroyed.`

3. In the `zwp_text_input_v3` bullet (`:166`), after
   `Tema advertises it at version 1.` insert
   ` Version 2 requests are \`wl_display.invalid_method\`.`

4. In the `zwp_input_method_v2` bullet (`:167`), append:
   ` Requests on it are ignored, \`grab_keyboard\` included.`

**Done when:** `cargo build` and `cargo test` pass (docs only); the diff touches
only `ARCHITECTURE.md`.

Stage exactly: `git add ARCHITECTURE.md`

**Commit** (stage only this phase's files by name; message exactly):
```
Document the text-input and input-method fixes

ARCHITECTURE.md section 5.1 now describes the single enabled text input
per seat, enable as a reset, the state reset on leave, the input-method
serial window, popup repositioning, and the version and inert-object
rules.
```

---

## Open questions (implement the DEFAULT; answers may change it later)

- **Q1 — Input-method commit serial.** The spec
  (`protocols/input-method-unstable-v2.xml:304-307`) says: "When the compositor
  receives a commit request with a serial different than the number of past
  done events, it must proceed as normal, except it should not change the
  current state of the zwp_input_method_v2 object." Read literally, that means
  every commit is forwarded; the DEFAULT below is stricter than the literal
  text. DEFAULT: forward a commit whose serial is
  between the last activation-change `done` and the latest `done`; drop older
  or future serials. Alternatives: wlroots/Hyprland ignore the serial entirely
  (forward everything, risk: text composed for the previous field lands in the
  new one after a fast focus change); jay drops any mismatch (risk: lost
  keystrokes, the bug Phase 6 fixes). The spec sentence ("proceed as normal,
  except it should not change the current state") does not say which.
- **Q2 — Reset relay.** Hyprland sends `deactivate` + `activate` only when one
  commit carries both a pending `enable` and a pending `disable`
  (`~/github/Hyprland/src/protocols/TextInputV3.cpp:31-32`; a lone re-enable is
  an ordinary commit there). jay sends `activate` alone for any committed
  re-enable (`~/github/jay/src/ifs/wl_seat/text_input/zwp_text_input_v3.rs:241-249`).
  Phase 1 combines jay's trigger (every committed `enable` on an enabled object)
  with Hyprland's relay (`deactivate` + `activate` + state + `done` when the
  object already held the slot). Risk: a client that re-sends `enable` with
  every commit would make the input method see `deactivate`/`activate` on each
  commit, which can drop its preedit. Worth checking with fcitx5 and common
  toolkits (GTK, Qt, Chromium); the fallback is jay's `activate`-only relay.
- **Q3 — Session lock.** Kept as is: the lock screen's text inputs can activate
  the input method (on-screen keyboards need it), the hardware grab is bypassed
  and popups are hidden while locked. Not settled from code: whether a desktop
  IME (fcitx5) should receive the lock screen's surrounding text / content type
  at all.
- **Q4 — Compositor-only window moves.** Not fixed: a floating-window drag or an
  animation that moves the focused surface without any client commit leaves the
  candidate window at the old place until the next text-input or popup commit.
  Fixing it needs a hook in the window-geometry paths; none was chosen here.
- **Q5 — Ignored enable is not promoted.** DEFAULT (jay): when the active text
  input disables, a second text input whose `enable` was ignored stays inactive
  until it sends `enable` again.
- **Q6 — Version 2 requests.** DEFAULT: `wl_display.invalid_method` (tema
  convention, libwayland behavior for an opcode above the version). The old code
  ignored them.
- **Q7 — Inert input method popups.** Not changed: `get_input_popup_surface` on
  an inert input method still assigns the role (and raises the `role` error on a
  surface that has one). The spec's "ignored" would argue for skipping the role
  check too, but the object must exist and the role is harmless.
