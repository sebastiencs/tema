# Fullscreen focus, `activated` state, and click-to-focus consistency

This plan has four phases. Each phase is meant to be implemented by a fresh
agent, one at a time, in order. Every phase must leave the tree building and all
tests passing. Read the whole document before starting any phase: later phases
use names introduced by earlier ones.

Line numbers below are hints taken when this plan was written. Always locate code
by the function or type name; if a quoted snippet is not found exactly, stop and
report instead of guessing.

Do **not** edit `ARCHITECTURE.md` in any phase. Do add the unit tests listed.

Definition of done for every phase:

1. `cargo build` succeeds.
2. `cargo test` passes (all tests, not only the new ones).
3. `cargo clippy --all-targets` reports no warning in code this phase touched.
4. Only the files listed in the phase were changed (plus test code in those files).
5. Do not commit unless the user asks.

---

## 0. Background: what is broken and the focus policy

### 0.1 The observed bug

Firefox in a tiled window, YouTube, press the fullscreen button: Firefox
immediately leaves fullscreen. The trace (`~/tmp/LOG.txt`, first occurrence at
line 451809) shows, every time:

1. Firefox sends `xdg_toplevel.set_fullscreen`.
2. The `SetFullscreen` arm of `XdgToplevel::on` (`src/wayland_objects/xdg_surface.rs`,
   around line 2408) calls `state.set_window_fullscreen(window, true)`. The layout
   now places the window at the output origin, but its buffer is still the old
   tile-sized one (1421×1596).
3. The same arm calls `crate::seat::refresh_scene_focus`. That function does
   `refresh_pointer_focus` **and** `refresh_keyboard_focus`. The pointer
   (x=2822) is now outside the 1421-wide buffer, so pointer focus becomes `None`.
   `refresh_keyboard_focus` (`src/input/focus.rs`, `refresh_keyboard_focus_with_snapshot`)
   derives keyboard focus from pointer focus, so keyboard focus becomes `None` and
   Firefox receives `wl_keyboard.leave`.
4. The fullscreen configure is sent while Firefox has no keyboard focus.
5. Firefox treats the focus loss as window deactivation and sends
   `xdg_toplevel.unset_fullscreen` ~100 ms later. Focus only comes back when the
   2880×1620 buffer is committed, too late.

A second defect makes Firefox depend entirely on `wl_keyboard.leave/enter`: tema
never sends the `xdg_toplevel` `activated` state (value 4). The only code that
emits it is the copy of `current_states` in `XdgToplevel::shell_states`, and
`current_states` comes from acked configures that never contained it.

### 0.2 The focus policy this plan enforces (decided by the user)

tema is **click-to-focus**. Keyboard focus changes only because of:

- a click on a window (existing code, unchanged),
- a keybinding (existing code, unchanged),
- a newly mapped window taking focus (existing `FocusNewToplevel`, unchanged),
- the focused window/surface going away (existing close/destroy code, unchanged),
- an explicit activation request (foreign-toplevel activate, xdg-activation; unchanged),
- **new:** a window that requests fullscreen takes focus (Phase 1),
- **new:** after a workspace switch, the target workspace's last focused window
  gets focus (Phase 3),
- exclusive layer-shell surfaces (existing normalization, unchanged).

Keyboard focus must **never** be re-derived from "whatever is under the pointer"
as a side effect of a layout or scene change. Today `refresh_scene_focus` /
`refresh_keyboard_focus` do exactly that. Phases 1, 3 and 4 remove those side
effects from the call sites that matter.

Decisions taken:

| Question | Decision |
| --- | --- |
| A non-focused window requests fullscreen | It takes keyboard focus. |
| A window leaves fullscreen | Keyboard focus does not change. |
| `activated` xdg state | Sent to exactly the toplevel whose root holds keyboard focus (popups of that toplevel count as that toplevel). |
| Keyboard focus is on a layer-shell surface | No toplevel is `activated`. |
| Workspace switch (keybinding, ext-workspace, foreign-toplevel) | Focus the workspace's most-recently-focused window, else its topmost window, else the window under the pointer, else today's behaviour. |
| Docs | Tests only. Do not touch `ARCHITECTURE.md`. |

### 0.3 Out of scope (do not do these)

- X11 (Xwayland) windows requesting fullscreen through `_NET_WM_STATE`
  (`src/xwayland/xwm/window.rs`, around line 322). Leave as is.
- Making the pointer hit-test treat a pending fullscreen window as covering the
  output. Pointer focus being `None` until the client commits is fine once
  keyboard focus no longer follows it.
- The `ToggleFullscreen` keybinding path (`finish_root_mode_change` in
  `src/config.rs`). It already keeps keyboard focus.
- Pointer-motion focus. Hover never changes keyboard focus today; keep it that way.

---

## Phase 1: fullscreen requests stop re-deriving keyboard focus

Fixes the reported bug on its own.

Files: `src/input/focus.rs`, `src/wayland_objects/xdg_surface.rs`,
`src/wayland_objects/zwlr_foreign_toplevel_handle_v1.rs`.

### 1.1 New focus helper in `src/input/focus.rs`

Add, next to `refresh_scene_focus` (around line 173):

```rust
/// Pointer refresh after a fullscreen layout change. Keyboard focus is not touched.
pub(crate) fn refresh_pointer_focus_only(state: &mut State, dispatcher: &mut Dispatcher) {
    crate::seat::refresh_pointer_focus(state, dispatcher, monotonic_time_msec(), false);
}
```

Use `crate::seat::refresh_pointer_focus` (in `src/seat.rs`, around line 2200), not
`crate::input::refresh_pointer_focus` directly, because the seat wrapper also
updates the idle pointer cursor. `monotonic_time_msec` already exists in
`focus.rs` (private fn near line 913); use it.

Add the focus-on-fullscreen logic as a plain function so it can be unit-tested:

```rust
/// A window that just became fullscreen takes keyboard focus.
///
/// Does nothing when: the session lock gates input; the window has no root
/// surface; the window is no longer fullscreen; the window's workspace is not
/// active; a popup grab is active; or the window's root already holds keyboard
/// focus (including through one of its popups).
pub(crate) fn focus_fullscreen_window(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    window: crate::window::WindowId,
) {
    if state.session_lock.input_gated() {
        return;
    }
    let Some(root) = state.window_root_surface(window) else {
        return;
    };
    if !state.window_is_fullscreen(window) {
        return;
    }
    let Some(workspace_id) = state.root_surface_workspace(root) else {
        return;
    };
    if !state.workspace_is_active(workspace_id) {
        return;
    }
    if state.seat.popup_grab_client().is_some() {
        return;
    }
    if state.focused_root_surface() == Some(root) {
        return;
    }
    set_keyboard_focus(state, dispatcher, Some(SurfaceFocus::new(root)));
}
```

Check the exact path of `WindowId` (`grep -rn "pub struct WindowId" src`) and
use it. `window_is_fullscreen`, `window_root_surface`, `root_surface_workspace`,
`workspace_is_active`, `focused_root_surface` and `seat.popup_grab_client()`
all exist on `State` / `Seat`; if one does not compile, stop and report.

Add a post-action wrapper so request handlers can run it after their grabbed
object is released (same pattern as `RefreshLockFocus` in the same file):

```rust
/// Runs `focus_fullscreen_window` after the request handler releases its object.
pub(crate) struct FocusFullscreenWindow {
    pub window: crate::window::WindowId,
}

impl PostAction for FocusFullscreenWindow {
    fn execute(
        self: Box<Self>,
        _client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        focus_fullscreen_window(state, dispatcher, self.window);
    }
}
```

### 1.2 `xdg_toplevel.set_fullscreen` / `unset_fullscreen`

In `src/wayland_objects/xdg_surface.rs`, in `impl ... for XdgToplevel`, request
arms `SetFullscreen { output: _ }` and `UnsetFullscreen` (around lines 2408–2450).
Each arm currently contains:

```rust
                    if state.set_window_fullscreen(window, true) {   // `false` in UnsetFullscreen
                        if !affected_outputs.is_empty() {
                            request_outputs(state, affected_outputs.into_iter(), dispatcher);
                        }
                        crate::seat::refresh_scene_focus(state, dispatcher);
                        dispatcher.dispatch(ClientManagerAction::WorkspaceStateChanged);
                    }
```

Change both arms:

- Replace `crate::seat::refresh_scene_focus(state, dispatcher);` with
  `crate::input::focus::refresh_pointer_focus_only(state, dispatcher);`.
- In the `SetFullscreen` arm only, after the `WorkspaceStateChanged` dispatch and
  still inside the `if`, add:
  `dispatcher.dispatch_post_action(crate::input::focus::FocusFullscreenWindow { window });`
- The `UnsetFullscreen` arm gets no post-action: leaving fullscreen keeps focus.

`window` is already a local (`let window = self.window;`). If
`crate::input::focus` is not reachable from this file, check how
`src/wayland_objects/wl_surface.rs` refers to `crate::input::focus::refocus_after_surface_destroy`
and use the same path; if the module is private, make `focus` `pub(crate)` in
`src/input/mod.rs` and say so in your report.

### 1.3 Foreign-toplevel fullscreen

In `src/wayland_objects/zwlr_foreign_toplevel_handle_v1.rs`, method
`fn fullscreen(&self, state, dispatcher, fullscreen: bool)` (around line 185),
apply the same change:

- Replace `crate::seat::refresh_scene_focus(state, dispatcher);` with
  `crate::input::focus::refresh_pointer_focus_only(state, dispatcher);`.
- After `dispatcher.dispatch(ClientManagerAction::WorkspaceStateChanged);`, inside
  the same `if`, add:

```rust
            if fullscreen {
                dispatcher.dispatch_post_action(crate::input::focus::FocusFullscreenWindow {
                    window,
                });
            }
```

Do not change any other `refresh_scene_focus` call site in this phase.

### 1.4 Tests (in the `tests` module of `src/input/focus.rs`)

Reuse the existing helpers in that module (`place_window`, `insert_root`,
`state_for_tests`, `test_output_with_crtc_name`). Put a window into the tiled
layout with `state.workspaces.try_get_mut(ws).unwrap().layout.insert_tiled(window)`
and `state.relayout_dirty_workspaces()` when needed, as in
`tiled_size_answer_pending_*` tests in `xdg_surface.rs`.

1. `fullscreen_window_takes_keyboard_focus`: two mapped windows A and B on the
   active workspace; focus A with `set_keyboard_focus`; `state.set_window_fullscreen(window_b, true)`;
   call `focus_fullscreen_window(&mut state, &mut dispatcher, window_b)`; assert
   keyboard focus surface is B.
2. `focus_fullscreen_window_ignores_a_non_fullscreen_window`: same setup without
   making B fullscreen; call it; focus stays on A.
3. `focus_fullscreen_window_keeps_focus_already_on_the_window`: focus B, make B
   fullscreen, call `focus_fullscreen_window` for B; assert keyboard focus is
   still B.
4. `pointer_only_refresh_keeps_keyboard_focus`: focus A; set
   `state.seat.pointer_pos` to a point covered by no window (e.g. `(90.0, 90.0)`
   with the `three_windows` layout); call `refresh_pointer_focus_only`; assert
   keyboard focus is still A. Then call the old `refresh_scene_focus` in the same
   setup and assert it **does** drop focus to `None` — this documents why the
   change was needed. If the second assertion does not hold in the test fixture,
   drop only that second assertion and mention it in your report.

### 1.5 Manual check for the user

Firefox tiled, YouTube, fullscreen button: video stays fullscreen; Esc leaves it;
the tile keeps keyboard focus afterwards. Repeat with the pointer resting outside
the area the fullscreen window initially occupies (right half of the screen).

---

## Phase 2: send the `activated` xdg_toplevel state

Files: `src/wayland_objects/xdg_surface.rs`, `src/clients.rs`, `src/input/focus.rs`.

### 2.1 Store the flag on `XdgToplevel`

In `src/wayland_objects/xdg_surface.rs`, struct `XdgToplevel` (fields around
line 1015):

- Add a field `activated: bool,` with doc comment
  `/// Compositor-side activation: this toplevel's root holds keyboard focus.`
- Initialise it to `false` in the constructor `XdgToplevel::new` (around line 1090,
  where `current_states: BTreeSet::default()` is set).
- In `reset_on_unmap` (around line 1912) add `self.activated = false;`.
- Add:

```rust
        /// Set the compositor activation flag. The next configure carries it.
        pub(crate) fn set_activated(&mut self, activated: bool) {
            self.activated = activated;
        }
```

### 2.2 Emit it from `shell_states`

In `fn shell_states(&self, fullscreen: bool, resizing: bool) -> Vec<u32>`
(around line 1146):

- After the `resizing` block, add:

```rust
            if self.activated {
                states.insert(proto_xdg_toplevel::State::Activated);
            }
```

- Change the loop over `self.current_states` so it only copies `Suspended`:

```rust
            for state in self.current_states.iter().cloned() {
                if state == proto_xdg_toplevel::State::Suspended {
                    states.insert(state);
                }
            }
```

  (If `proto_xdg_toplevel::State` does not implement `PartialEq`, keep a
  `matches!(state, proto_xdg_toplevel::State::Suspended)`.)

Rationale: `Activated` is now driven only by the compositor flag. Copying it
from acked configures would keep a stale `Activated` after focus left.

### 2.3 Update the flag when a toplevel is reconfigured

In `src/clients.rs`, `fn reconfigure_mapped_toplevel` (around line 2610):

- After `let window = toplevel_ref.window();` add
  `let activated = state.focused_window() == Some(window);`
  (`State::focused_window` is in `src/state.rs` around line 3638; it resolves
  popups to their root and returns `None` for layer surfaces and lock surfaces.)
- Inside the block, right after `let mut toplevel = toplevel.grab(state);`, add
  `toplevel.set_activated(activated);`.

Every compositor-driven configure path (`send_tiled_layout_configure_if_changed`,
`send_tiled_resize_configure_throttled`, `send_interactive_resize_configure`,
`schedule_configure_if_changed`) goes through `shell_states`, so they all pick it
up. The `_if_changed` variants compare the state list, so a changed flag sends a
configure and an unchanged one sends nothing.

### 2.4 Trigger a reconfigure when keyboard focus changes

In `src/input/focus.rs`, `fn set_keyboard_focus_with_snapshot`, on the change path
only (after the line `state.seat.keyboard_focus = new_focus;`), add:

```rust
    reconfigure_activation_roots(state, dispatcher, old_focus, new_focus);
```

and add this function in the same file:

```rust
/// Ask each affected client to reconfigure the toplevel whose `activated` state changed.
///
/// A root that has no xdg toplevel (layer surface, X window, destroyed surface)
/// matches nothing in `ReconfigureToplevelsForRoots`, so it is harmless.
fn reconfigure_activation_roots(
    state: &State,
    dispatcher: &mut Dispatcher,
    old_focus: Option<SurfaceFocus>,
    new_focus: Option<SurfaceFocus>,
) {
    let mut by_client: std::collections::BTreeMap<ClientId, Vec<Resolved<WlSurfaceId>>> =
        std::collections::BTreeMap::new();
    for focus in [old_focus, new_focus].into_iter().flatten() {
        let root = state
            .root_surface_for_surface(focus.surface)
            .unwrap_or(focus.surface);
        if state.window_for_root(root).is_none() {
            continue;
        }
        let roots = by_client.entry(root.client_id()).or_default();
        if !roots.contains(&root) {
            roots.push(root);
        }
    }
    for (client_id, roots) in by_client {
        crate::seat::dispatch_client_action(
            dispatcher,
            client_id,
            ClientAction::ReconfigureToplevelsForRoots { roots },
        );
    }
}
```

Notes:
- `ClientAction` and `Resolved` are already imported at the top of `focus.rs`;
  `ClientId` and `WlSurfaceId` are already imported there too (check the `use`
  block; add only what is missing).
- `old_focus` is the local already defined in that function
  (`let old_focus = state.seat.keyboard_focus;` just before the assignment).
  Place the new call **after** `state.seat.keyboard_focus = new_focus;` so that
  `focused_window()` already reports the new focus when the action runs.
- The unchanged-focus early return at the top of the function must not call it.
- The action is queued and runs later in the client's context, so it never runs
  while a toplevel object is grabbed.

### 2.5 Fix the existing test that relied on copying `Activated`

`effective_states_drop_stale_fullscreen_from_acked_state` (around line 2700 in
`xdg_surface.rs`) asserts that `Activated` from an acked configure appears in
`effective_states()`. Change it: call `toplevel.set_activated(true);` before
`let states = toplevel.effective_states();` and keep every assertion as is.

### 2.6 New tests

In `src/wayland_objects/xdg_surface.rs` tests:

1. `acked_activated_is_not_copied_without_the_flag`: build a toplevel the same
   way as the test in 2.5, `apply_acked_configure` with `[Activated]`, do **not**
   call `set_activated`; assert `effective_states()` does not contain `Activated`.
2. `activated_flag_adds_the_state`: fresh toplevel, `set_activated(true)`; assert
   `effective_states()` contains `Activated`; `set_activated(false)`; assert it
   does not.
3. `reset_on_unmap_clears_activated`: `set_activated(true)`, `reset_on_unmap()`,
   assert `effective_states()` has no `Activated`.

In `src/input/focus.rs` tests:

4. `keyboard_focus_change_reconfigures_old_and_new_roots`: two windows A and B
   (use `insert_root`; both get client id 1 there, so give B a different client by
   writing a local variant of `insert_root` that takes a `ClientId`). Focus A,
   then clear the dispatcher (`Dispatcher::default()` again), focus B; assert with
   `dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(client, |a| matches!(a, ClientAction::ReconfigureToplevelsForRoots { roots } if roots.contains(&root)))`
   that one action was queued for A's client containing A, and one for B's client
   containing B. (See the test near line 4990 of `src/clients.rs` for the exact
   helper usage.)
5. `unchanged_keyboard_focus_queues_no_reconfigure`: focus A twice; after the
   second call (with a fresh dispatcher) assert no `ReconfigureToplevelsForRoots`
   is queued.

In `src/wayland_objects/wl_surface.rs` tests (next to
`reconfigure_mapped_toplevels_sends_when_state_changes`, around line 5550):

6. `reconfigure_sends_activated_for_the_focused_toplevel`: same fixture
   (`mapped_xdg_toplevel`, `test_reconfigure_mapped_toplevels`,
   `pending_toplevel_configures`). After the first reconfigure, set keyboard focus
   on the root with `crate::input::set_keyboard_focus(&mut state, &mut dispatcher, Some(SurfaceFocus::new(root)))`,
   reconfigure again, assert one more pending configure, and assert that the
   newest pending configure's states contain `4` (read it through
   `XdgSurface::latest_toplevel_configure()`; if no test accessor exposes the
   states, add a `#[cfg(test)]` accessor in `xdg_surface.rs`). Reconfigure a third
   time without changes and assert the count did not grow.

### 2.7 Manual check

`WAYLAND_DEBUG=1 gtk4-demo` (or any GTK app): its `xdg_toplevel.configure`
contains state 4 when clicked, and loses it when another window is clicked. GTK
title bars render inactive when unfocused. Firefox fullscreen still works.

---

## Phase 3: workspace switches restore the workspace's last focused window

Files: `src/input/focus.rs`, `src/wayland_objects/ext_workspace_manager_v1.rs`.

### 3.1 Why

`publish_workspace_state_changed` (`src/wayland_objects/ext_workspace_manager_v1.rs`,
around line 31) ends with `seat::refresh_scene_focus(state, dispatcher);`. It is
called for every workspace switch: the `WorkspaceIndex` keybinding
(`select_workspace_index` → `publish_workspace_group` → `publish_workspace_outputs`
in `src/config.rs`), ext-workspace `commit`, foreign-toplevel `activate`,
`ClientManagerAction::PublishWorkspaceStateChanged` (`src/clients.rs`), and the
end of a workspace slide (`publish_completed_workspace_transitions` in
`src/drm.rs`). So after a switch, keyboard focus goes to whatever is under the
pointer, or to `None` when the pointer is over a bar or empty space.

### 3.2 New helper in `src/input/focus.rs`

Add a public-in-crate function. It is also used by Phase 4.

```rust
/// Keep keyboard focus when it is still usable, otherwise restore it on a visible workspace.
///
/// "Usable" means: the focus surface still exists and is mapped
/// (`keyboard_focus_is_restorable`), and
/// - for a managed window root: its workspace is active;
/// - for a layer-shell root: its keyboard interactivity is not `none`.
/// Any other root kind (popup child, unmanaged X root) only needs to be restorable.
///
/// Usable focus is re-applied through `set_keyboard_focus`, so normalization still lets an
/// exclusive layer take over. Otherwise the target workspace is the active workspace of the
/// output that showed the old focused window, or of `State::active_output_id()` when the old
/// focus was not a window. On it: history (MRU), then topmost, then the window under the
/// pointer. With no candidate, `refresh_keyboard_focus` keeps today's behaviour.
pub(crate) fn keep_or_restore_keyboard_focus(state: &mut State, dispatcher: &mut Dispatcher) {
    if state.session_lock.input_gated() {
        refresh_keyboard_focus(state, dispatcher);
        return;
    }
    let current = state.seat.keyboard_focus();
    if let Some(focus) = current.filter(|focus| keyboard_focus_is_usable(state, *focus)) {
        set_keyboard_focus(state, dispatcher, Some(focus));
        return;
    }
    let old_window_workspace = current.and_then(|focus| {
        let root = state.root_surface_for_surface(focus.surface).unwrap_or(focus.surface);
        state.window_for_root(root)?;
        state.root_surface_workspace(root)
    });
    let output_id = old_window_workspace
        .and_then(|workspace_id| state.workspace_output_ids(workspace_id).into_iter().next())
        .or_else(|| state.active_output_id());
    let Some(workspace_id) =
        output_id.and_then(|output_id| state.active_workspace_for_output(output_id))
    else {
        refresh_keyboard_focus(state, dispatcher);
        return;
    };
    if let Some(candidate) = mru_focus_candidate_for_workspace(state, workspace_id, None)
        .or_else(|| topmost_focus_candidate_for_workspace(state, workspace_id, None))
        .or_else(|| pointer_focus_candidate_for_workspace(state, workspace_id, None))
    {
        set_keyboard_focus(state, dispatcher, Some(candidate));
        return;
    }
    refresh_keyboard_focus(state, dispatcher);
}

fn keyboard_focus_is_usable(state: &State, focus: SurfaceFocus) -> bool {
    if !keyboard_focus_is_restorable(state, focus) {
        return false;
    }
    let root = state.root_surface_for_surface(focus.surface).unwrap_or(focus.surface);
    if state.window_for_root(root).is_some() {
        return state
            .root_surface_workspace(root)
            .is_some_and(|workspace_id| state.workspace_is_active(workspace_id));
    }
    !matches!(
        layer_surface_keyboard_focus_with_snapshot(state, root, None),
        Some(LayerKeyboardFocus::None)
    )
}
```

Everything used here already exists in `focus.rs` or on `State`:
`keyboard_focus_is_restorable` (~line 205), `mru_focus_candidate_for_workspace`,
`topmost_focus_candidate_for_workspace`, `pointer_focus_candidate_for_workspace`
(~lines 410–465), `refresh_keyboard_focus`, `set_keyboard_focus`,
`layer_surface_keyboard_focus_with_snapshot` and `LayerKeyboardFocus` (already
imported at the top). `layer_surface_keyboard_focus_with_snapshot` returns
`None` for a non-layer surface, which makes the `matches!` false → usable.

**Review change (already applied):** `keyboard_focus_is_usable` no longer calls
`keyboard_focus_is_restorable`. It repeats those checks minus the "X role without
a window" rejection, so focus on an open override-redirect X menu is kept (this
helper also runs on `PublishWorkspaceStateChanged` from tiled size-constraint
changes). Test: `focus_on_an_unmanaged_x_root_is_kept`.

### 3.3 Use it in `publish_workspace_state_changed`

In `src/wayland_objects/ext_workspace_manager_v1.rs`, function
`publish_workspace_state_changed`, replace

```rust
    seat::refresh_scene_focus(state, dispatcher);
```

with

```rust
    crate::input::focus::refresh_pointer_focus_only(state, dispatcher);
    crate::input::focus::keep_or_restore_keyboard_focus(state, dispatcher);
```

Pointer focus is refreshed first because the last fallback
(`pointer_focus_candidate_for_workspace`) reads it. Remove the `seat` import only
if it becomes unused.

Behaviour notes the implementer must preserve (no extra code needed, just do not
"fix" these):

- Foreign-toplevel `activate` calls `publish_workspace_state_changed` and then
  focuses its target itself; the final focus is still the activated window.
- When the slide animation is running, candidates on the new workspace may not
  yet participate in input; the helper then falls back to
  `refresh_keyboard_focus`. `publish_completed_workspace_transitions` (in
  `src/drm.rs`) calls `publish_workspace_state_changed` again at the end of the
  slide, which then restores the MRU window. This is acceptable.
- A switch on output A while focus is on a visible window of output B keeps the
  focus on B (B's workspace is still active).

### 3.4 Tests (in `src/input/focus.rs` tests)

Use two workspaces on one output. Get the second workspace the same way other
tests in the crate do (search `grep -rn "activate_workspace(" src --include=*.rs`
for a test that creates/activates a second workspace and copy its setup). Map
windows with `place_window`.

1. `workspace_switch_restores_the_target_workspace_history`: workspace 1 has A;
   workspace 2 has B and C. Activate ws2, focus B, focus C, focus B (history: B, C).
   Activate ws1, focus A. Activate ws2 (`state.activate_workspace(ws2)`), set the
   pointer over C, call `keep_or_restore_keyboard_focus`. Assert focus is B (MRU
   wins over the pointer).
2. `workspace_switch_uses_topmost_without_history`: ws2 has B and C, never focused;
   focus A on ws1; activate ws2; pointer over empty space; call the helper; assert
   focus is the topmost of B/C (set the floating stack order explicitly like
   `three_windows` does).
3. `usable_focus_is_kept`: focus A on the active workspace, pointer over another
   window; call the helper; focus stays A.

### 3.5 Manual check

Focus a window on workspace 1, Super+2, click a window, Super+1: the first
window has focus regardless of where the pointer is. Same using a waybar
workspace click with the pointer on the bar: focus is not lost.

---

## Phase 4: closing or unmapping a layer-shell surface restores the previous focus

Files: `src/wayland_objects/zwlr_layer_surface_v1.rs` (and tests there or in
`src/input/focus.rs`).

### 4.1 Why

Three places in `src/wayland_objects/zwlr_layer_surface_v1.rs` call
`refresh_keyboard_focus(state, dispatcher);` after a layer surface goes away:
the destroy path (around line 660), the missing-output path in `apply_layout`
(around line 681), and `on_client_disconnect` (around line 1340). When a launcher
with exclusive/on-demand keyboard closes, keyboard focus therefore goes to the
window under the pointer, or to `None` when the pointer is over a bar, instead of
returning to the window that had it.

### 4.2 Change

Replace `refresh_keyboard_focus(state, dispatcher);` with
`crate::input::focus::keep_or_restore_keyboard_focus(state, dispatcher);` at
exactly those three sites. Do not change the `refresh_keyboard_focus_with_snapshot`
call(s) in this file (they run while a new layer layout is applied and must keep
seeing that snapshot). Remove the `refresh_keyboard_focus` import only if it
becomes unused.

Why this works: the closing layer surface is no longer restorable, so the helper
picks the MRU window of the active workspace of the pointer's output. Layer
surfaces are never in a workspace, so MRU skips them and lands on the window that
was focused before the launcher opened.

### 4.3 Tests

Look at the existing tests in `zwlr_layer_surface_v1.rs` (`mod tests`, after
line 1345) for how a layer surface with `keyboard_interactivity` exclusive or
on_demand is created and destroyed. Add:

1. `destroying_a_focused_layer_restores_the_previous_window`: map window A on the
   active workspace, focus it; create an on-demand (or exclusive) layer surface
   and focus it; place the pointer over empty space; destroy the layer surface
   through the same path an existing test uses; assert keyboard focus is A.

If no existing test creates a focusable layer surface, write the test directly
against `keep_or_restore_keyboard_focus` in `src/input/focus.rs` instead: focus A,
then set `state.seat.keyboard_focus` to a surface that no longer exists (remove
it from `state.objects` the way existing destroy tests do), call the helper,
assert focus is A. Say which variant you wrote in your report.

### 4.4 Manual check

Focus a terminal, open the launcher (fuzzel/wofi), press Esc with the pointer
over the bar or another window: the terminal still receives typing.
