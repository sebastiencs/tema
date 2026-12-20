# focus-grab review fix-up (one phase)

Runs on branch `plan/r4-input` after `GLOBAL_SHORTCUTS_PLAN.md`. From the
implementation review of `FOCUS_GRAB_PLAN.md` Phases 1–4 (findings F1–F3).
Start state: HEAD is the last `GLOBAL_SHORTCUTS_PLAN.md` commit (subject of its
Phase 4 commit message): `git log --oneline -1` shows
`df3c9cd Document global shortcuts`, and `git status --short | grep -v '^??'`
prints nothing.

Every Find text below occurs exactly once in its file at that HEAD. If one does
not (0 or 2+ matches), STOP and report. Apply the steps in order. Indentation
inside the code blocks is exact (spaces, no tabs).

Count checks use `grep -c` (one file per command). A hook may rewrite `grep`
output; if the output is not a bare number, rerun the same command as
`rtk proxy grep -c ...`.

## Why (settled, do not revisit)

- **F1 (major).** `end_for_press` gave keyboard focus to the raw picked surface
  through `set_keyboard_focus`. A layer surface with `keyboard_interactivity =
  none` normalizes to `None`, so clicking a bar or wallpaper while a grab is
  active cleared seat0's keyboard focus. Fix: use the normal click rules
  (`apply_pointer_press_keyboard_focus` in `src/input/interaction.rs`: root
  surface, layer `none` and focus-refusing windows keep the current focus),
  then `keep_or_restore_keyboard_focus`. Hyprland `SeatManager::setGrab(nullptr)`
  (`SeatManager.cpp:756-816`) refocuses by its focus policy, which never focuses
  a non-interactive layer surface.
- **F2.** Hyprland `LayerSurface.cpp:430-434`: a mapped layer surface that
  turns exclusive calls `setGrab(nullptr)` unconditionally; only the map path
  (`:217-221`) checks `accepts()`. tema exempted whitelisted surfaces in both.
  Fix: the turned-exclusive branch calls `focus_grab::end` directly.
- **F3.** Hyprland skips the grab filter while drag-and-drop runs
  (`InputManager.cpp:562`, `!PROTO::data->dndActive()`). A button event during
  a drag reaches `refresh_pointer_focus_at` (`handle_pointer_button_at`, before
  its `active_drag()` early return), where `pointer_focus_within_grab` forced
  the pointer onto the whitelist. Fix: return `pick` while a drag is active.

`GLOBAL_SHORTCUTS_PLAN.md` touched none of the code anchors below (it changed
`src/seat.rs` only in `handle_keyboard_key_at`, and `ARCHITECTURE.md` only by
adding section 5.15 above `## 6.`). The new tests call `handle_pointer_button`
and `handle_pointer_motion_absolute` from `src/seat.rs` but do not edit it.

## Phase 1: click focus, turned-exclusive layers and drags during a focus grab

### Step 1 — `src/input/focus_grab.rs`, `pointer_focus_within_grab` (F3)

Find (exactly once):
```rust
    let whitelisted = |focus: &SurfaceFocusPick| grab.surfaces.contains(&focus.target.surface);
```
Insert these lines directly ABOVE it:
```rust
    // Drag-and-drop is exempt (Hyprland `InputManager.cpp:562`, `dndActive()`).
    if state.seats[seat].active_drag().is_some() {
        return pick;
    }
```

### Step 2 — `src/input/focus_grab.rs`, doc comment of `end_for_press` (F1)

Replace exactly:
```rust
/// End the grab for a press outside: `cleared`, the pointer enters what is under
/// it, and keyboard focus goes to that surface (or stays where it is when there is
/// none). For `GrabPress::EndBefore` the caller then delivers the press to the new
/// pointer focus; for `EndAfter` the press was delivered already and the release
/// goes to the new pointer focus. Both as in Hyprland.
```
with:
```rust
/// End the grab for a press outside: `cleared`, the pointer enters what is under
/// it, and keyboard focus follows the normal click rules
/// (`apply_pointer_press_keyboard_focus`: a layer surface without keyboard
/// interactivity or a window that refuses focus keeps the current focus), or
/// stays where it is when nothing is under the pointer. For `GrabPress::EndBefore`
/// the caller then delivers the press to the new pointer focus; for `EndAfter` the
/// press was delivered already and the release goes to the new pointer focus.
/// Both as in Hyprland.
```

### Step 3 — `src/input/focus_grab.rs`, body of `end_for_press` (F1)

Replace exactly:
```rust
    match state.seats[seat].pointer_focus.map(|focus| focus.target) {
        Some(target) => super::focus::set_keyboard_focus(state, dispatcher, seat, Some(target)),
        None => super::focus::keep_or_restore_keyboard_focus(state, dispatcher, seat),
    }
```
with:
```rust
    let pointer_focus = state.seats[seat].pointer_focus;
    if pointer_focus.is_some() {
        // Same click-to-focus rules as a press without a grab.
        super::interaction::apply_pointer_press_keyboard_focus(
            state,
            dispatcher,
            seat,
            pointer_focus,
        );
    }
    super::focus::keep_or_restore_keyboard_focus(state, dispatcher, seat);
```

### Step 4 — `src/input/focus_grab.rs`, doc comment of `layer_takes_keyboard` (F2)

Replace exactly:
```rust
/// A layer surface takes the keyboard: it mapped with exclusive or on-demand
/// interactivity, or a mapped one became exclusive (Hyprland
/// `LayerSurface.cpp`). seat0's grab ends with `cleared` unless it whitelists
/// that surface.
```
with:
```rust
/// A layer surface mapped with exclusive or on-demand interactivity (Hyprland
/// `LayerSurface.cpp:211-224`). seat0's grab ends with `cleared` unless it
/// whitelists that surface.
```

### Step 5 — `src/input/focus_grab.rs`, test module (F3 test)

Find the two lines (4-space indentation, exactly once):
```rust
    #[test]
    fn a_cleared_grab_drops_its_pending_changes() {
```
Insert the following block directly ABOVE that `#[test]` line, followed by
one empty line (so the two tests are separated by one blank line):
```rust
    #[test]
    fn a_button_during_a_drag_ignores_the_whitelist() {
        let mut scene = scene();
        let (lower, upper) = (scene.lower, scene.upper);
        move_pointer(&mut scene, 75.0, 75.0);
        change(&mut scene, &[lower], true);
        move_pointer(&mut scene, 10.0, 10.0);
        assert_eq!(pointer_target(&scene), Some(lower));
        scene
            .state
            .seats
            .seat0
            .set_active_drag(crate::state::DragState {
                source: crate::state::DragSource::None {
                    initiator_client_id: ClientId::from_raw(1),
                },
                origin_surface: lower,
                icon_surface: None,
                target: None,
                negotiation: crate::state::DragNegotiationState::default(),
                phase: crate::state::DragPhase::Dragging,
            });
        button(&mut scene, 1);
        assert_eq!(pointer_target(&scene), Some(upper));
        assert!(scene.state.seats.seat0.focus_grab.is_some());
    }
```
Every helper it uses (`scene`, `move_pointer`, `change`, `pointer_target`,
`button`, `ClientId`) is already in this test module; the `DragState` types are
named by full path (`crate::state::…`). If the build says one is missing, STOP.

### Step 6 — `src/wayland_objects/zwlr_layer_surface_v1.rs`, `apply_commit` comment (F2)

Replace exactly:
```rust
        // Hyprland (`LayerSurface.cpp`): mapping a layer surface that takes the
        // keyboard, or turning a mapped one exclusive, ends a focus grab that
        // does not whitelist it. On-demand only counts while the pointer is free.
```
with:
```rust
        // Hyprland (`LayerSurface.cpp`): mapping a layer surface that takes the
        // keyboard ends a focus grab that does not whitelist it (on-demand only
        // counts while the pointer is free); turning a mapped one exclusive ends
        // any focus grab.
```

### Step 7 — `src/wayland_objects/zwlr_layer_surface_v1.rs`, `apply_commit` (F2)

Replace exactly:
```rust
        if takes_keyboard_on_map || turned_exclusive {
            crate::input::focus_grab::layer_takes_keyboard(state, dispatcher, self.surface);
        }
```
with:
```rust
        if takes_keyboard_on_map {
            crate::input::focus_grab::layer_takes_keyboard(state, dispatcher, self.surface);
        } else if turned_exclusive {
            // Hyprland `LayerSurface.cpp:434`: unconditional, even for a whitelisted surface.
            crate::input::focus_grab::end(state, dispatcher, crate::seats::SeatId::SEAT0, true);
        }
```
(`takes_keyboard_on_map` needs `capture.map` and `turned_exclusive` needs
`was_mapped`, so at most one is true.)

### Step 8 — `src/wayland_objects/zwlr_layer_surface_v1.rs`, test module (F1 and F2 tests)

Find the two lines (4-space indentation, exactly once):
```rust
    #[test]
    fn an_exclusive_layer_mapped_before_the_grab_does_not_end_it() {
```
Insert the following block directly ABOVE that `#[test]` line, followed by
one empty line (so the tests are separated by one blank line):
```rust
    #[test]
    fn a_whitelisted_layer_turning_exclusive_clears_the_focus_grab() {
        let (mut state, mut dispatcher, mut client, _) = map_layer_during_focus_grab(
            zwlr_layer_surface_v1::KeyboardInteractivity::OnDemand,
            true,
        );
        assert!(state.seats.seat0.focus_grab.is_some());
        let layer_id = ZwlrLayerSurfaceV1Id::from(10u32);
        let surface_id = WlSurfaceId::from(3u32);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let mut interactivity = RawEvent::new(layer_id.into(), 4, 1);
        interactivity.uint(zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive as u32);
        let mut layer = client.grab_object(layer_id, &mut state);
        layer
            .on(
                &mut client,
                &mut state,
                crate::test_support::raw_request_from_event(interactivity),
                &mut client_dispatcher,
            )
            .unwrap();
        let mut surface = client.grab_object(surface_id, &mut state);
        surface
            .on(
                &mut client,
                &mut state,
                crate::test_support::raw_request_from_event(RawEvent::new(surface_id.into(), 6, 0)),
                &mut client_dispatcher,
            )
            .unwrap();
        client_dispatcher.drain_post_actions(&mut client, &mut state);
        drop(client_dispatcher);
        assert!(state.seats.seat0.focus_grab.is_none());
        assert!(focus_grab_cleared(&dispatcher));
    }

    #[test]
    fn a_press_on_a_layer_without_keyboard_ends_the_focus_grab_and_keeps_the_keyboard() {
        let (mut state, mut dispatcher, mut client, layer_root) =
            map_layer_during_focus_grab(zwlr_layer_surface_v1::KeyboardInteractivity::None, false);
        let output_id = state.outputs.iter().next().unwrap().0;
        let workspace_id = state.active_workspace_for_output(output_id).unwrap();
        let (window_root, _) = client.insert_object(
            &mut state,
            WlSurface::new(WlSurfaceId::from(40u32), client.client_id(), 6),
        );
        state.register_root_surface(window_root);
        insert_window(&mut state, window_root);
        let _ = state.assign_root_surface_to_workspace(window_root, workspace_id);
        window_root
            .ref_mut(&mut state)
            .test_map(ObjectId::from(540usize), 600, 400, 100, 100);
        state.managed_window_mut(window_root).unwrap().mapped = true;
        focus_grab_on(&mut state, window_root);
        crate::input::set_keyboard_focus(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            Some(crate::input::SurfaceFocus::new(window_root)),
        );
        crate::seat::handle_pointer_motion_absolute(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            1.0,
            1.0,
            90,
        );
        assert_eq!(
            crate::input::scene_pick_for_pointer(&state, crate::seats::SeatId::SEAT0)
                .surface_focus
                .map(|pick| pick.target.surface),
            Some(layer_root)
        );
        crate::seat::handle_pointer_button(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            0x110,
            1,
            100,
        );
        assert!(state.seats.seat0.focus_grab.is_none());
        assert!(focus_grab_cleared(&dispatcher));
        assert_eq!(
            state.seats.seat0.keyboard_focus(),
            Some(crate::input::SurfaceFocus::new(window_root))
        );
    }
```
Every helper and name it uses (`map_layer_during_focus_grab`, `focus_grab_on`,
`focus_grab_cleared`, `RawEvent`, `WlSurface`, `WlSurfaceId`,
`ZwlrLayerSurfaceV1Id`, `ObjectId`, `insert_window`,
`crate::test_support::raw_request_from_event`) is already used in this test
module. Request 4 of `zwlr_layer_surface_v1` is `set_keyboard_interactivity`;
request 6 of `wl_surface` is `commit`. If the build says a name is missing, STOP.

### Step 9 — `ARCHITECTURE.md`, section 5.14 (F1, F3)

Replace exactly these four lines:
```markdown
  coordinates outside the surface. Drag-and-drop targets are not restricted;
- a button press outside ends the grab with `cleared`, and the pointer and the
  keyboard move to what was clicked. When the press lands on a window other
  than the grab's focused window (and the pointer is not constrained) the grab
```
with:
```markdown
  coordinates outside the surface. Drag-and-drop targets, and the pointer focus
  while a drag runs, are not restricted;
- a button press outside ends the grab with `cleared`; the pointer moves to what
  was clicked and the keyboard follows the normal click-to-focus rules (a layer
  surface without keyboard interactivity keeps the current focus). When the
  press lands on a window other than the grab's focused window (and the pointer
  is not constrained) the grab
```

### Step 10 — `ARCHITECTURE.md`, section 5.14 (F2)

Replace exactly these three lines:
```markdown
A session lock, a new xdg_popup grab, and a layer surface that maps with
exclusive (or, with the pointer free, on-demand) keyboard interactivity or turns
exclusive end the grab with `cleared`, unless that layer surface is whitelisted.
```
with:
```markdown
A session lock, a new xdg_popup grab, a layer surface that maps with exclusive
(or, with the pointer free, on-demand) keyboard interactivity unless it is
whitelisted, and a mapped layer surface that turns exclusive (even a whitelisted
one, as in Hyprland) end the grab with `cleared`.
```

**Done when:**
- `cargo fmt -- --check` passes (the snippets are already rustfmt-formatted; if
  it reports a diff, STOP and report it);
- `cargo build` and `cargo test --no-run` have no warnings;
- `cargo test a_button_during_a_drag_ignores_the_whitelist`,
  `cargo test a_whitelisted_layer_turning_exclusive_clears_the_focus_grab` and
  `cargo test a_press_on_a_layer_without_keyboard_ends_the_focus_grab_and_keeps_the_keyboard`
  each show 1 passed;
- `cargo test input::focus_grab` shows 24 passed;
  `cargo test wayland_objects::zwlr_layer_surface_v1::tests` shows 36 passed;
  `cargo test focus_grab` shows 52 passed;
- full `cargo test` shows only the known failures (the 10
  `x11::gen::xml::tests`, plus the known `xwayland` / `process::` flakes, which
  pass when rerun alone);
- counts (each command prints the number given):
  - `grep -cF 'active_drag().is_some()' src/input/focus_grab.rs` → 2
  - `grep -cF 'super::interaction::apply_pointer_press_keyboard_focus(' src/input/focus_grab.rs` → 1
  - `grep -cF 'Some(target) => super::focus::set_keyboard_focus' src/input/focus_grab.rs` → 0
  - `grep -cF 'fn a_button_during_a_drag_ignores_the_whitelist()' src/input/focus_grab.rs` → 1
  - `grep -cF 'crate::input::focus_grab::layer_takes_keyboard(' src/wayland_objects/zwlr_layer_surface_v1.rs` → 1
  - `grep -cF 'LayerSurface.cpp:434' src/wayland_objects/zwlr_layer_surface_v1.rs` → 1
  - `grep -cF 'if takes_keyboard_on_map || turned_exclusive {' src/wayland_objects/zwlr_layer_surface_v1.rs` → 0
  - `grep -cF 'fn a_whitelisted_layer_turning_exclusive_clears_the_focus_grab()' src/wayland_objects/zwlr_layer_surface_v1.rs` → 1
  - `grep -cF 'fn a_press_on_a_layer_without_keyboard_ends_the_focus_grab_and_keeps_the_keyboard()' src/wayland_objects/zwlr_layer_surface_v1.rs` → 1
  - `grep -cF 'even a whitelisted' ARCHITECTURE.md` → 1
  - `grep -cF 'unless that layer surface is whitelisted' ARCHITECTURE.md` → 0
  - `grep -cF 'normal click-to-focus rules' ARCHITECTURE.md` → 1
- `git status --short | grep -v '^??'` lists exactly `ARCHITECTURE.md`,
  `src/input/focus_grab.rs` and `src/wayland_objects/zwlr_layer_surface_v1.rs`.

Each new test fails without its fix (checked when this plan was written):
reverting Step 3 makes the `a_press_on_a_layer_…` test fail (keyboard focus is
cleared), reverting Step 7 makes `a_whitelisted_layer_turning_exclusive_…`
fail, and reverting Step 1 makes `a_button_during_a_drag_…` fail. You do not
need to repeat this check.

**Commit** (stage exactly `ARCHITECTURE.md src/input/focus_grab.rs src/wayland_objects/zwlr_layer_surface_v1.rs`; message exactly):
```
Apply click focus rules when a press ends a focus grab

A press outside a focus grab now moves keyboard focus by the normal
click rules, so clicking a layer surface without keyboard interactivity
keeps the current focus instead of clearing it. A mapped layer surface
that turns exclusive ends the grab even when whitelisted, as in
Hyprland, and button events during a drag no longer pull the pointer
focus back into the whitelist.
```

## Risks

- `GLOBAL_SHORTCUTS_PLAN.md` ran before this plan; none of its edits overlap
  the anchors above (verified against `df3c9cd`). If HEAD is not `df3c9cd`, or
  any Find text is missing or appears twice, STOP.
- The F1 test relies on the layer surface from `map_layer_during_focus_grab`
  being picked at (1, 1) (asserted before the press) and on window 40 at
  (600, 400) not being under the pointer, so the press is classified
  `EndAfter`. If that pick assertion fails, STOP and report; do not move the
  pointer elsewhere.
