# Tiled resize lag: implementation plan

Plan for making a tiled window resize (dragging the border between two tiled
windows) smooth. Written to be done one phase at a time, one commit per phase,
by someone who has not seen the investigation.

## Where to work

- Repository: `/home/sebastien/travaux/xdg-protos`, branch `xdg-protos`.
- Start from commit `4a5a2d6` ("Assert in debug builds that every scene item is
  painted."). Commit each phase directly on `xdg-protos`. Do not push.
- Line numbers below are from `4a5a2d6`. They drift as phases land; search for
  the function names instead of trusting the numbers.
- End every commit message with:
  `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`

## The problem

`~/tmp/LOG.txt` (a release session) shows that while a tiled border is dragged,
each pointer motion event:

1. Calls `State::resize_tiled_window_from_state` (`src/state.rs:3477`), which
   calls `WorkspaceLayout::resize_tiled_window_from_state`
   (`src/tiling.rs:608`). That function returns `true` on every call, even when
   the pointer is on the same pixel or the size is already clamped, so nothing
   downstream is ever skipped.
2. Because of that `true`, the grab code (`src/input/grab.rs:229-236`, the
   `ActiveGrabState::ResizeTiled` arm of `apply_pointer_interactive_grab`)
   dispatches `ClientManagerAction::WorkspaceStateChanged`.
3. The client manager (`src/clients.rs:490`) marks IPC dirty, records a session
   change, refreshes idle inhibit, and sends `ClientAction::WorkspaceStateChanged`
   to **every** client.
4. Each client (`src/clients.rs:3199`) then:
   - runs `reconfigure_mapped_toplevels` (`src/clients.rs:2530`), which sends a
     new `xdg_toplevel.configure` + `xdg_surface.configure` (new serial) to
     **every** visible toplevel, tiled or floating, whether or not anything
     changed, and dispatches `XwaylandAction::Reconfigure` (once per client, so
     N times per motion);
   - runs `refresh_surface_outputs` (walks every root; a resize never changes
     output membership);
   - runs `refresh_workspace_protocols` (ext-workspace sync + `done`; no
     workspace changed).

In the log that is about 58 full updates per client per 0.1 s, against 62
pointer motions, with zero output membership changes.

## What jay does (the model to follow)

- `ContainerNode::pointer_move` (`~/github/jay/src/tree/container.rs:882`)
  returns early when the rounded pointer position did not change.
- It only recomputes the weights of the two children being resized and calls
  `schedule_layout()`, which lays out that one container at most once per
  event-loop pass.
- `XdgToplevel::tl_change_extents_impl`
  (`~/github/jay/src/ifs/wl_surface/xdg_surface/xdg_toplevel.rs:734`) sends a
  configure only when the size changed.
- Nothing else is broadcast during the drag: no IPC, no workspace protocol, no
  session save, no idle-inhibit refresh. Only per-window work (configure,
  screencast buffer size) and one coalesced pointer-focus recheck.

tema's Xwayland WM already behaves like jay for X11 windows:
`Wm::reconfigure_window` (`src/xwayland/xwm/window.rs:1034`) compares the target
with `managed.configured` and skips the X configure when it is unchanged.

## Decisions already made (by the user)

- Fix with three changes: skip no-op resize steps (phase 1), skip configures
  that repeat the last one sent (phase 2), and a narrow per-step action that
  only touches the resized windows (phase 3). Not in scope: batching motion
  per event-loop pass, waiting for client acks, release-build log level.
- The configure dedupe applies **only to compositor-driven configures**, that
  is, the ones sent from `reconfigure_mapped_toplevels`. Replies to client
  requests (`set_maximized`, `set_fullscreen`, `unset_*`, `set_minimized`…),
  the initial configure, interactive floating resize
  (`send_interactive_resize_configure`) and the floating-restore branch must
  keep sending every time. The xdg-shell spec expects a configure in reply to
  those requests even when nothing changes.
- During the drag, only the resized windows are reconfigured. Everything else
  (IPC snapshot, session save, idle inhibit, ext-workspace sync, output
  membership) waits until the mouse is released. The release path already
  dispatches a full `WorkspaceStateChanged` (`settle_pointer_interactive_grab`,
  `src/input/grab.rs:288-290`), for both drop and cancel. This matches jay.

## General rules for every phase

- Run `cargo build` and `cargo test` before committing. Compare against the
  phase 0 baseline: no new failures, no new warnings in files you touched.
- Run `cargo fmt` on touched files only if the repo is already formatted
  (check in phase 0 with `cargo fmt --check`).
- Do not change behaviour outside what the phase describes. If a phase turns
  out to need a change not described here, stop and report instead of
  improvising.
- Keep the commit message subject in the repo style: one sentence, capital
  letter, ending with a period (see `git log --oneline -10`).

---

## Phase 0: baseline (no commit)

1. `cd /home/sebastien/travaux/xdg-protos && git status && git log --oneline -1`.
   The tree must be clean and HEAD must be `4a5a2d6`. If not, stop and report.
2. `cargo build 2>&1 | tail -5` and `cargo test 2>&1 | tail -30`.
   Write down the number of passing tests and the names of any failing tests.
   Those failures are not yours to fix.
3. `cargo fmt --check` and note whether the tree is formatted.
4. Read, to get familiar (no edits):
   - `src/input/grab.rs` lines 106-245 (`apply_pointer_interactive_grab`),
     265-295 (`settle_pointer_interactive_grab`), 390-415
     (`tiled_resize_active_root_surfaces`).
   - `src/tiling.rs` 520-680 (`begin_tiled_resize`,
     `resize_tiled_window_from_state`, `resize_affected_windows`) and the test
     around line 3125-3160 that calls `resize_tiled_window_from_state` twice.
   - `src/clients.rs` 470-500 (client manager `WorkspaceStateChanged`),
     660-700 (`ClientAction` enum), 2530-2630 (`reconfigure_mapped_toplevels`),
     3190-3210 (client `WorkspaceStateChanged` handler).
   - `src/wayland_objects/xdg_surface.rs` 30-110 (`ToplevelConfigureState`,
     `XdgSurface` fields), 300-345 (`queue_toplevel_configure`,
     `reset_configure_state`), 755-780 (ack handling), 833-1200
     (`XdgToplevel`, `shell_states`, `schedule_configure`,
     `send_tiled_layout_configure`, `send_layout_configure`).

## Phase 1: report a resize step only when the weights changed

Goal: `WorkspaceLayout::resize_tiled_window_from_state` returns `false` when
the step leaves both weights unchanged (same pixel as last time, or still
clamped at the limit). The caller chain already skips everything on `false`:
`State::resize_tiled_window_from_state` only relayouts on `true`, and the grab
only dispatches on `true`.

### Change

In `src/tiling.rs`, `WorkspaceLayout::resize_tiled_window_from_state`:

- After computing `updated_leaf_weight` and `updated_neighbor_weight`, and after
  re-borrowing `container` mutably, read the current
  `container.children[resize_state.leaf_index].weight` and
  `container.children[resize_state.neighbor_index].weight`.
- If both are equal (`==` on `f64` is right here: the values come from the
  same deterministic formula with the same inputs, so a repeat step yields
  bit-identical results) to the updated values, return `false` without writing
  and **without** calling `self.mark_dirty()`.
- Otherwise write both, call `self.mark_dirty()`, return `true` (as today).
- Update the doc comment (add one if missing): "Returns `true` when the step
  changed the split; `false` when it was a no-op or the window is not in a
  resizable split."

Do not touch `src/state.rs` or `src/input/grab.rs` in this phase.

### Tests (in `src/tiling.rs` `mod tests`)

- The existing test around line 3125-3160 calls the function twice with
  `(10, 0)` and asserts `true` both times, then that the weights are equal.
  Change the second assertion to `assert!(!layout.resize_tiled_window_from_state(left, resize_state, 10, 0));`
  and keep the weight-equality check. If the test name says something like
  "is idempotent", keep the name; otherwise rename it to describe the new
  behaviour (for example `repeated_resize_step_is_reported_once`).
- New test `clamped_resize_step_is_not_reported_again`: same setup (two tiled
  windows, `apply_workspace_layout` with a 100x50 bounds, `begin_tiled_resize(left, EDGE_RIGHT)`).
  Call with `dx = 10_000` → `true`. Call again with `dx = 20_000` → `false`
  (both clamp to `pair_weight - MIN_CHILD_WEIGHT`).
- New test `resize_step_back_to_start_is_reported`: call with `dx = 10` → `true`,
  then with `dx = 0` → `true` (weights go back to the initial ones, which
  differ from the current ones).

### Commit

`Report a tiled resize step only when it changes the split.`

---

## Phase 2: remember the last toplevel configure sent

Goal: give `XdgToplevel` a way to answer "would this configure be identical to
the last one I sent?". No behaviour change yet.

### What "last sent" means

`XdgSurface` already records every toplevel configure it sends in
`pending_configures` (until acked) and keeps the last acked one in
`last_acked`. The most recent configure sent is therefore:
`pending_configures.back()` if any, else `last_acked`. Using these (rather than
a new copy) means `reset_configure_state` (null-buffer unmap) automatically
forgets it, so a remapped window always gets a fresh configure.

`configure_bounds` is not part of `ToplevelConfigureState`; store it on the
toplevel.

### Changes in `src/wayland_objects/xdg_surface.rs`

1. Add `PartialEq` to `ToplevelConfigureState`'s derive
   (`#[derive(Clone, Debug, PartialEq)]`). If
   `xdg_toplevel::ToplevelDecorationMode` does not implement `PartialEq`,
   compare the field by `as u32` in the helper below instead, and say so in
   the commit message.
2. Add to `impl XdgSurface`:

   ```rust
   /// The toplevel configure most recently sent: the newest unacked one, or
   /// the last acked one. `None` before the first configure, after a reset,
   /// or when the newest configure is not a toplevel configure.
   fn latest_toplevel_configure(&self) -> Option<&ToplevelConfigureState> {
       let latest = self.pending_configures.back().or(self.last_acked.as_ref())?;
       match &latest.state {
           ConfigureState::Toplevel(toplevel) => Some(toplevel),
           _ => None,
       }
   }
   ```

   Adjust names to the real ones (`PendingConfigure.state`, `ConfigureState::Toplevel`)
   if they differ. Visibility: private is enough if `XdgToplevel` lives in a
   nested module of the same file and can reach it; otherwise `pub(super)`.
3. Add a field to `XdgToplevel`:
   `last_configure_bounds: Option<(i32, i32)>,` initialised to `None` in
   `XdgToplevel::new`, with a doc comment: "`configure_bounds` passed with the
   last configure, sent or not (old clients do not get the event)."
4. In `send_configure_bounds`, set `self.last_configure_bounds = configure_bounds;`
   as the **first** line, before the version check and the `None` early
   return. It takes `&self` today: change it to `&mut self` and fix callers
   (they all hold `&mut self` already). If that turns out to be awkward, set
   the field in each configure-sending method right where
   `send_configure_bounds` is called instead.
5. Add to `impl XdgToplevel`:

   ```rust
   /// True when a configure with these values would repeat the last one
   /// sent, so it can be skipped.
   fn configure_is_current(
       &self,
       xdg_surface: &XdgSurface,
       width: i32,
       height: i32,
       states: &[u32],
       configure_bounds: Option<(i32, i32)>,
   ) -> bool {
       let Some(latest) = xdg_surface.latest_toplevel_configure() else {
           return false;
       };
       latest.width == width
           && latest.height == height
           && latest.states == states
           && latest.decoration_mode == self.decoration_mode_for_configure()
           && self.last_configure_bounds == configure_bounds
   }
   ```

   `states` is built from a `BTreeSet` in `shell_states`, so its order is
   stable and a plain slice comparison is correct.

### Tests (in the existing `mod tests` of `xdg_surface.rs`)

Look at how existing tests build an `XdgSurface` and an `XdgToplevel` (search
for `pending_configures: VecDeque::new()` around lines 2690-3140 and for
`test_latest_pending_toplevel_states`). Reuse that setup.

- `configure_is_current_is_false_before_any_configure`.
- `configure_is_current_matches_last_pending_configure`: queue one toplevel
  configure (call `queue_toplevel_configure` with a test dispatcher), set
  `last_configure_bounds`, then check `true` for the same values and `false`
  when width, height, one state, or bounds differ.
- `configure_is_current_falls_back_to_last_acked`: queue, ack (use the
  existing ack path or set `last_acked` the way other tests do), check `true`.
- `configure_is_current_is_false_after_reset`: queue, call
  `reset_configure_state`, check `false`.

### Commit

`Remember the last toplevel configure sent so repeats can be detected.`

---

## Phase 3: skip repeated configures in `reconfigure_mapped_toplevels`

Goal: compositor-driven reconfigures no longer send a configure that repeats
the last one. All other configure paths are unchanged.

### Changes in `src/wayland_objects/xdg_surface.rs`

Add two methods next to the ones they wrap. Both compute exactly what the
wrapped method would send, return early if `configure_is_current(...)`, and
otherwise call the wrapped method unchanged.

1. `send_tiled_layout_configure_if_changed(...)`, same parameters as
   `send_tiled_layout_configure`. Values to compare:
   - width/height: `configure_geometry.size`;
   - states: `self.layout_states(geometry.fullscreen, resizing)`;
   - bounds: `Some(configure_geometry.size)` (that is what
     `send_tiled_layout_configure` passes to `send_layout_configure`).
2. `schedule_configure_if_changed(...)`, same parameters as
   `schedule_configure`. Values to compare:
   - width/height: `self.current_width`, `self.current_height`;
   - states: `self.effective_states()`;
   - bounds: the `configure_bounds` argument.

Doc comment on both: "Compositor-driven reconfigure: skips the configure when
it would repeat the last one sent. Replies to client requests must use the
plain method, which always sends."

Note on decoration: `reconfigure_mapped_toplevels` calls
`toplevel.schedule_decoration_mode(mode)` before configuring. That updates what
`decoration_mode_for_configure()` returns, which `configure_is_current`
compares, so a decoration mode change is never skipped. Check this is true by
reading `schedule_decoration_mode` and `decoration_mode_for_configure`; if it
is not, stop and report.

### Change in `src/clients.rs`, `reconfigure_mapped_toplevels`

- In the tiled branch, call `send_tiled_layout_configure_if_changed` instead
  of `send_tiled_layout_configure`.
- In the last `else` branch, call `schedule_configure_if_changed` instead of
  `schedule_configure`.
- Leave the `scheduled_floating_restore` branch (`send_interactive_resize_configure`)
  as is: the restore is taken (`take_window_floating_restore`) and must be
  sent.
- Leave `capture::note_window_state` and the `XwaylandAction::Reconfigure`
  dispatch as they are.

Do not change any other caller of `schedule_configure` or
`send_tiled_layout_configure` (initial configure, client request handlers,
`handle_output_removed`'s path goes through `reconfigure_mapped_toplevels` and
so gets the dedupe, which is intended).

### Tests

Find the tests that call `client.test_reconfigure_mapped_toplevels`
(`src/wayland_objects/wl_surface.rs` around lines 4749 and 5498) and reuse
their setup (a mapped xdg toplevel). Add, in the same test module:

- `reconfigure_mapped_toplevels_skips_unchanged_configure`: map a toplevel,
  call `test_reconfigure_mapped_toplevels` once, record the number of pending
  configures on its `XdgSurface` (there is a `pending_configures.len()`
  accessor around `xdg_surface.rs:200`; use it or its test wrapper), call
  `test_reconfigure_mapped_toplevels` again, and assert the count did not
  grow.
- `reconfigure_mapped_toplevels_sends_when_state_changes`: same, but between
  the two calls change something the configure includes (for example make the
  window fullscreen through `State`, or for a tiled window change its tiled
  geometry). Assert the count grew by one. Pick whichever change the existing
  test helpers make easy; say which in the commit message.

Then run the full test suite. Existing tests that counted configures after
repeated reconfigures may now fail because fewer configures are sent. For
each such failure: if the test was asserting the old redundant behaviour,
update the expected count and explain in the commit message; if it looks like
the test needs the configure for a real reason, stop and report.

### Commit

`Skip compositor reconfigures that repeat the last configure sent.`

---

## Phase 4: extract the per-toplevel reconfigure step (refactor only)

Goal: make the body of the loop in `reconfigure_mapped_toplevels` callable for
a single toplevel, so phase 5 can reconfigure only some windows. No behaviour
change.

### Change in `src/clients.rs`

1. Move the body of `for toplevel in toplevels { ... }` into a new method:

   ```rust
   /// Send the compositor-driven configure for one toplevel, and publish its
   /// shell state to capture. Skips toplevels without protocol visibility.
   fn reconfigure_mapped_toplevel(
       &mut self,
       state: &mut State,
       dispatcher: &mut ClientDispatcher,
       toplevel: Resolved<XdgToplevelId>,
       tiled_resize_surfaces: &BTreeSet<Resolved<WlSurfaceId>>,
   )
   ```

   The `continue` statements become `return`. Use the real type of
   `tiled_resize_surfaces` (whatever `crate::seat::tiled_resize_active_root_surfaces`
   returns).
2. `reconfigure_mapped_toplevels` keeps: the `relayout_dirty_workspaces` call
   and animation kick, computing `tiled_resize_surfaces`, collecting
   `toplevels`, the loop (now one call per toplevel), and the final
   `XwaylandAction::Reconfigure` dispatch.

### Tests

None new. All existing tests must pass unchanged.

### Commit

`Split the per-toplevel step out of reconfigure_mapped_toplevels.`

---

## Phase 5: add a narrow tiled-resize-step action

Goal: an action that reconfigures only the windows of given root surfaces,
nothing else. Not used by the grab yet.

### Change in `src/clients.rs`, `ClientAction`

Add, next to `RefreshSurfaceTreeOutputs`:

```rust
/// Reconfigure only the toplevels whose root surface is in `roots`. Used for
/// each step of a tiled resize, where only the two resized subtrees change
/// size. Does not refresh output membership or workspace protocols.
ReconfigureToplevelsForRoots {
    roots: Vec<Resolved<WlSurfaceId>>,
},
```

Handler in the client's `process` match (next to `WorkspaceStateChanged` at
around line 3199), as a new method `reconfigure_toplevels_for_roots`:

1. Call `state.relayout_dirty_workspaces()` and kick the animation pump if it
   returned surfaces, exactly as `reconfigure_mapped_toplevels` does (the
   layout was already relaid out by the grab, so this normally returns
   nothing; it is there so the action is safe on its own).
2. Compute `tiled_resize_surfaces` as in `reconfigure_mapped_toplevels`.
3. Collect this client's `XdgToplevelId`s
   (`self.iter_resolved_of::<XdgToplevelId>(state)`), keep those whose root
   surface (`state.root_surface_for_surface(xdg_surface.wl_surface())`) is in
   `roots`, and call `reconfigure_mapped_toplevel` for each.
4. Do **not** dispatch `XwaylandAction::Reconfigure` here (the client manager
   does it once, see below).

### Change in `src/clients.rs`, `ClientManagerAction`

Add, next to `WorkspaceStateChanged`:

```rust
/// One step of a tiled resize: reconfigure the windows of `roots` only.
/// IPC, session, idle inhibit, output membership and workspace protocols
/// are left for the `WorkspaceStateChanged` sent when the grab ends.
TiledResizeStep {
    roots: Vec<Resolved<WlSurfaceId>>,
},
```

Handler in `ClientManager::process`:

1. If `roots` is empty, return.
2. Group `roots` by `root.client_id()` (a `BTreeMap<ClientId, Vec<_>>` is
   fine). For each client in `self.set` that has an entry, dispatch
   `ClientAction::ReconfigureToplevelsForRoots { roots }` with
   `dispatcher.dispatch_to(client_id, ...)`, like the `WorkspaceStateChanged`
   arm does. Skip client ids not in `self.set`.
3. Dispatch `crate::xwayland::XwaylandAction::Reconfigure` once. X11 tiled
   windows are configured by the Xwayland WM, which already skips unchanged
   windows (`Wm::reconfigure_window`). Check that `dispatcher.dispatch(...)`
   with that action compiles from the client manager (it is a `Dispatcher`,
   the same type the client side uses through `ClientDispatcher`); if it does
   not, look at how other client-manager arms reach Xwayland and copy that.

### Tests

- Client manager routing (pick the test module where other
  `ClientManagerAction` handling is tested; search for
  `test_has_queued_action_for` in `src/runner.rs` and its users). Build a
  client manager with two clients, process
  `TiledResizeStep { roots: vec![root_of_client_a] }`, and assert:
  - a `ReconfigureToplevelsForRoots` is queued for client A only;
  - none is queued for client B;
  - one `XwaylandAction::Reconfigure` is queued.
  If building a `ClientManager` with clients in a test is not supported by
  existing helpers, skip this test, say so in the commit message, and rely on
  the next test plus the manual check.
- Client handler: reuse the mapped-toplevel setup from phase 3. With two
  mapped toplevels on one client, give both a change that needs a configure,
  call the new `reconfigure_toplevels_for_roots` with only the first root,
  and assert only the first toplevel's pending configure count grew.

### Commit

`Add a tiled resize step action that reconfigures only the given roots.`

---

## Phase 6: use the narrow action for tiled resize steps

Goal: the grab sends `TiledResizeStep` on each changed step instead of
`WorkspaceStateChanged`. The release still sends `WorkspaceStateChanged`.

### Change in `src/input/grab.rs`, `apply_pointer_interactive_grab`, `ResizeTiled` arm

Today:

```rust
if state.resize_tiled_window_from_state(window, resize_state, dx, dy) {
    dispatcher.dispatch(ClientManagerAction::WorkspaceStateChanged);
    request_active_output(state, dispatcher);
}
state.seat.pointer_interactive_grab = Some(ActiveGrabState::ResizeTiled { ... });
```

Change to:

1. Store `changed = state.resize_tiled_window_from_state(...)`.
2. Put the grab back (`state.seat.pointer_interactive_grab = Some(...)`) first.
   `tiled_resize_active_root_surfaces` reads the grab from `state.seat`; the
   grab is `Copy` and is not taken out at the top of the function, so it is
   probably still there, but restoring it first removes the doubt.
3. If `changed`:
   - `let roots = crate::seat::tiled_resize_active_root_surfaces(state).into_iter().collect::<Vec<_>>();`
     (use the path the rest of the file uses for this function);
   - `dispatcher.dispatch(ClientManagerAction::TiledResizeStep { roots });`
   - `request_active_output(state, dispatcher);` (unchanged: the frame still
     needs repainting).

`tiled_resize_active_root_surfaces` returns the roots of every leaf under the
two resized children (`resize_affected_windows`), which is exactly the set of
windows whose size can change.

Do not touch `settle_pointer_interactive_grab`: its
`if was_tiled_resize { dispatcher.dispatch(ClientManagerAction::WorkspaceStateChanged); }`
is what brings IPC, session, idle inhibit, output membership and workspace
protocols up to date on release and cancel, and also sends the configure that
drops the `Resizing` state (the grab is already cleared at that point, so
`resizing` is false and the phase 3 dedupe sees a changed state).

### Tests

- Search the test modules of `src/input/grab.rs` and `src/seat.rs` for a test
  that sets up two tiled windows and drives `apply_pointer_interactive_grab`
  or pointer motion during a `ResizeTiled` grab. If one exists (or setting one
  up takes only existing helpers), add
  `tiled_resize_step_dispatches_narrow_action`: start the grab, move the
  pointer by 10 px, run the grab, assert a `TiledResizeStep` with both roots
  is queued and **no** `WorkspaceStateChanged` is queued. Then move by 0 px
  more (same position) and assert nothing is queued (phase 1).
- If no such setup exists, skip the test and say so in the commit message;
  the manual check in phase 7 covers it.
- Check that an existing test still asserts `WorkspaceStateChanged` on grab
  release for tiled resize; if none does, add
  `tiled_resize_release_dispatches_workspace_state_changed` using the same
  setup as `tiled_resize_grab_is_cleared_on_client_removal`
  (`src/seat.rs:6166`) plus a call to `finish_pointer_interactive_grab`.

### Commit

`Send only the narrow tiled resize step while dragging a tiled border.`

---

## Phase 7: final verification (no commit unless a fix is needed)

1. `cargo build --release`, `cargo test`. Compare with the phase 0 baseline.
2. `git log --oneline 4a5a2d6..HEAD` should show six commits (phases 1-6).
3. Report to the user, who will test by hand:
   - **Main check:** three or more clients on one workspace, tiled. Drag the
     border between two windows quickly for several seconds. It should follow
     the pointer without lag. With trace logging, during the drag there
     should be no `refresh_surface_outputs` bursts and configures only for the
     two resized windows (or every window in the two resized subtrees);
     after release, one full update.
   - Hold the pointer still mid-drag: no new configures.
   - Drag past the minimum size: no new configures once clamped.
   - Release, and cancel (whatever cancels a grab: Escape or the session
     lock): the windows keep (or go back to) the right size and lose the
     `Resizing` state.
   - An X11 window in the tiled split resizes correctly.
   - Phase 3 touches every `WorkspaceStateChanged`, so also check: workspace
     switch, fullscreen toggle, float/tile toggle, a window opening and
     closing, output hot-plug if possible, the ext-workspace bar (e.g.
     waybar) still updates, a floating window still gets resized by the
     compositor when its output changes.

## Out of scope

- Batching pointer motion so the layout runs at most once per event-loop pass
  (jay's `schedule_layout`).
- Waiting for the client to ack before sending the next resize configure.
- The release build logging at TRACE (`log` level is hard-coded); worth its
  own change, since it slows every hot path.
- Interactive floating resize (`ActiveGrabState::Resize`) and tiled move
  (`MoveTiled`); they have their own paths.
