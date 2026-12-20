# Resize configure throttle: implementation plan

Plan for two fixes to resize lag, done one phase at a time, one commit per
phase, by someone who has not seen the investigation:

- **A.** During an interactive resize (tiled or floating), send a window at
  most one resize configure at a time. Wait until the client commits that
  configure, or until 50 ms pass, before sending the next. Sizes asked for in
  between are not lost: once the window is ready, it gets the newest one.
- **C.** A surface commit refreshes output membership only for that surface's
  tree, not for every root of the client.

## Where to work

- Repository: `/home/sebastien/travaux/tema` (the main checkout), branch `wip`.
- Start from commit `a5d4b7f` ("Send only the narrow tiled resize step while
  dragging a tiled border."). Commit each phase directly on `wip`. Do not
  push.
- The tree has untracked files (`.cursor/`, `*_PLAN.md`, `NOTES.txt`, …).
  Leave them alone and never `git add -A`; add only the files you changed.
- Line numbers below are from `a5d4b7f`. They drift as phases land; search for
  the function names instead of trusting the numbers.
- End every commit message with:
  `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`

## The problem

A release session log (`~/tmp/LOG.txt`) of two tiled resize drags between two
Alacritty windows shows:

- tema handles every pointer event within 0-2 ms of its libinput timestamp.
  The compositor is not behind. The pauses of 150-400 ms seen in the log are
  pauses in the mouse's own events, not stalls.
- tema sent about 4,500 `xdg_toplevel.configure` events (about 260 a second
  per window). Alacritty acked all of them but committed only 539 frames: it
  handles about 8 sizes for each frame it paints, so the window falls behind
  the pointer.
- Each changed commit dispatches `ClientAction::RefreshSurfaceOutputs`
  (`src/wayland_objects/wl_surface.rs:2585-2596`), which walks every root of
  that client. All of those walks found no output change.

## What jay does (the model to follow)

`~/github/jay/src/configurable.rs`:

- After a configure is flushed, the surface is "not idle". New configure
  requests queue up and are merged.
- `ready()` makes it idle again. It is called when the client commits with a
  serial at least as new as the one requested (`~/github/jay/src/ifs/wl_surface.rs:1361-1366`),
  or after a 50 ms timeout (`DEFAULT_TIMEOUT_NS`), or when the surface is
  hidden or destroyed.
- When ready, the merged request is flushed as one configure.

tema's version is simpler. The next size is always computed again when it is
sent (from the tiled layout, or from the floating grab's `last_size`), so
nothing needs to be queued: a single "deferred" flag per surface is enough.
The 50 ms timeout is checked on the next resize step, so no new timer is
needed.

## Decisions already made (by the user)

- Throttle both **tiled** resize (configures sent while the window's root is
  in `tiled_resize_active_root_surfaces`) and **floating** interactive resize
  (`ClientAction::InteractiveResizeConfigure` with `resizing == true`).
- Timeout: **50 ms**, like jay, checked when the next configure is attempted.
- Never throttle:
  - the configure sent when a resize ends (tiled: the `WorkspaceStateChanged`
    sent on release, which reconfigures with `resizing == false`; floating:
    the `interactive_resize(.., false)` sent by `settle_pointer_interactive_grab`);
  - any configure that is not part of an interactive resize (client request
    replies, initial configure, workspace switch, fullscreen, …).
- C: the commit path uses the existing per-tree refresh
  (`ClientAction::RefreshSurfaceTreeOutputs { root }`). No extra check of
  whether the bounds changed.
- Out of scope: configure groups and transactions (jay sends both resized
  windows their sizes together and draws the new layout once both have
  committed); the release-build log level.

## Design summary for A

State on `XdgSurface` (it owns the configure serials):

- `resize_throttle: Option<ResizeThrottle>`, where
  `ResizeThrottle { serial: u32, sent_at: Instant }` is the last throttled
  resize configure sent and not yet committed.
- `deferred_resize_configure: bool`: a throttled resize configure was skipped
  while waiting.

Rules:

1. **Attempting a throttled resize configure** at time `now`. First the
   existing "unchanged" check (tiled only). Then, if `resize_throttle` is
   `Some` and `now - sent_at < 50 ms`: set `deferred_resize_configure = true`
   and send nothing. Otherwise: send, then set
   `resize_throttle = Some({ serial: <serial just queued>, sent_at: now })` and
   `deferred_resize_configure = false`.
2. **On every commit** of the xdg surface: if `resize_throttle` is `Some(t)`
   and `last_acked` has a serial `>= t.serial`, clear `resize_throttle`. If
   `deferred_resize_configure` was set, clear it too and dispatch
   `ClientAction::FlushDeferredResizeConfigure { xdg_toplevel }` to the
   owning client.
3. **`FlushDeferredResizeConfigure`** works out the newest size again and
   sends it through the throttled path, which is now open:
   - if a floating `ActiveGrabState::Resize` grab is active for this window:
     send `InteractiveResizeConfigure { width, height } = last_size`,
     `resizing: true`;
   - else if the window is tiled: `reconfigure_toplevels_for_roots(vec![root])`;
     the "unchanged" check makes this a no-op when nothing changed;
   - else: nothing (the resize ended, and its final configure already went
     out unthrottled).
4. **`reset_configure_state`** (null-buffer unmap) clears both fields.

---

## General rules for every phase

- Run `cargo build` and `cargo test` before committing. Compare against the
  phase 0 baseline: no new failures, no new warnings in files you touched.
- Run `cargo fmt` on touched files only if phase 0 found the repo formatted.
- Do not change behaviour outside what the phase describes. If a phase turns
  out to need something not described here, stop and report instead of
  improvising.
- Commit message subject in the repo style: one sentence, capital letter,
  ending with a period (see `git log --oneline -10`).

---

## Phase 0: baseline (no commit)

1. `cd /home/sebastien/travaux/tema && git branch --show-current && git log --oneline -1 && git status --short`.
   The branch must be `wip`, HEAD `a5d4b7f`, and `git status` must show no
   modified tracked files (untracked ones are expected). Otherwise stop and
   report.
2. `cargo build 2>&1 | tail -5` and `cargo test 2>&1 | tail -30`. Write down
   the number of passing tests and the names of failing tests. Those failures
   are not yours to fix.
3. `cargo fmt --check` and note whether the tree is formatted.
4. Read (no edits):
   - `src/wayland_objects/xdg_surface.rs`:
     - `XdgSurface` struct and `new` (lines 65-105);
     - `latest_toplevel_configure`, `queue_toplevel_configure`,
       `reset_configure_state` (300-360);
     - `apply_commit_role_changes` (406-470);
     - the `AckConfigure` arm (773-810);
     - `schedule_configure_if_changed` (1090), `send_tiled_layout_configure_if_changed` (1198),
       `configure_is_current` (1332);
     - `send_interactive_resize_configure` (1606);
     - `interactive_resize` (1883).
   - `src/clients.rs`:
     - `TiledResizeStep` handling (506-525);
     - the `ClientAction` enum (around 700-760);
     - `refresh_surface_outputs` and `refresh_surface_tree_outputs_for_root` (around 2450-2560);
     - `reconfigure_mapped_toplevel` (2582) and `reconfigure_toplevels_for_roots` (2664);
     - the client `process` arms for `RefreshSurfaceTreeOutputs` (around 3210)
       and `InteractiveResizeConfigure` (3391).
   - `src/input/grab.rs` 106-245 (`apply_pointer_interactive_grab`, both
     resize arms) and 265-295 (`settle_pointer_interactive_grab`).
   - `src/wayland_objects/wl_surface.rs` 2405-2600 (`on_commit`).
   - `src/state.rs` 3008-3035 (`root_surface_for_surface`).

## Phase 1: throttle state and helpers on `XdgSurface`

Goal: add the state and pure helpers. No caller yet, no behaviour change.

### Changes in `src/wayland_objects/xdg_surface.rs`

1. Near the top (after the configure state structs):

   ```rust
   /// How long a window may sit on a resize configure it has not committed
   /// before the next one is sent anyway. Same as jay's configure timeout.
   pub(crate) const RESIZE_CONFIGURE_TIMEOUT: std::time::Duration =
       std::time::Duration::from_millis(50);

   /// The last throttled resize configure sent and not yet committed.
   #[derive(Clone, Copy, Debug)]
   struct ResizeThrottle {
       serial: u32,
       sent_at: std::time::Instant,
   }
   ```

2. Fields on `XdgSurface`, initialised in `new` (and in every test helper
   that builds an `XdgSurface` with a struct literal: search for
   `pending_configures: VecDeque::new()`, about four places in the test
   module):

   ```rust
   /// Set while a throttled resize configure waits for its commit.
   resize_throttle: Option<ResizeThrottle>,
   /// A throttled resize configure was skipped while waiting; send the
   /// newest size once the window commits.
   deferred_resize_configure: bool,
   ```

   `None` and `false` initially.

3. In `reset_configure_state`, set both back (`None`, `false`).

4. New methods on `XdgSurface`:

   ```rust
   /// Whether a throttled resize configure may go out at `now`. When it
   /// may not, remembers that one was skipped.
   pub(crate) fn resize_configure_allowed(&mut self, now: std::time::Instant) -> bool {
       match self.resize_throttle {
           Some(throttle)
               if now.saturating_duration_since(throttle.sent_at) < RESIZE_CONFIGURE_TIMEOUT =>
           {
               self.deferred_resize_configure = true;
               false
           }
           _ => true,
       }
   }

   /// Record that a throttled resize configure was just queued.
   /// Call right after the configure was queued.
   pub(crate) fn note_resize_configure_sent(&mut self, now: std::time::Instant) {
       let Some(serial) = self.pending_configures.back().map(|configure| configure.serial) else {
           return;
       };
       self.resize_throttle = Some(ResizeThrottle { serial, sent_at: now });
       self.deferred_resize_configure = false;
   }

   /// Called on each commit. Ends the wait once the client has acked the
   /// throttled configure (or a newer one) and committed. Returns true when
   /// a skipped resize configure should now be sent.
   fn release_resize_throttle_on_commit(&mut self) -> bool {
       let Some(throttle) = self.resize_throttle else {
           return false;
       };
       let acked = self.last_acked.as_ref().map(|configure| configure.serial);
       if !acked.is_some_and(|serial| serial >= throttle.serial) {
           return false;
       }
       self.resize_throttle = None;
       std::mem::take(&mut self.deferred_resize_configure)
   }
   ```

   Adjust field and type names to the real ones (`PendingConfigure.serial`).
   `release_resize_throttle_on_commit` is used in phase 2; add
   `#[allow(dead_code)]` only if the build warns, and remove it in phase 2.

### Tests (in the `mod tests` of `xdg_surface.rs`)

Use the existing `XdgSurface` test setup (the struct literals or helper used
by the `configure_is_current_*` tests around line 2930). Use a fixed
`let t0 = Instant::now();` and add durations to it; never sleep.

- `resize_configure_allowed_when_nothing_in_flight`: fresh surface → `true`,
  and `deferred_resize_configure` stays `false`.
- `resize_configure_deferred_while_in_flight`: queue one toplevel configure,
  `note_resize_configure_sent(t0)`, then `resize_configure_allowed(t0 + 10ms)`
  → `false`, and the deferred flag is `true`.
- `resize_configure_allowed_after_timeout`: same, then
  `resize_configure_allowed(t0 + 50ms)` → `true`.
- `release_on_commit_needs_ack_of_throttled_serial`: queue configure A
  (`note_resize_configure_sent`), defer once, then:
  - with no ack → `release_resize_throttle_on_commit()` is `false` and the
    throttle stays;
  - ack A (use the same way the `configure_is_current_falls_back_to_last_acked`
    test acks) → `release_resize_throttle_on_commit()` is `true`, the throttle
    is cleared, the deferred flag is cleared; a second call returns `false`.
- `release_on_commit_accepts_newer_ack`: throttle on serial A, queue a newer
  configure B (not throttled), ack B → release returns `true` if deferred,
  and clears the throttle.
- `reset_clears_resize_throttle`: throttle + deferred, `reset_configure_state()`
  → both cleared, `resize_configure_allowed(t0)` is `true`.

### Commit

`Track an in-flight resize configure per xdg surface.`

---

## Phase 2: release the throttle on commit and flush the deferred configure

Goal: when a window commits after acking the throttled configure, send the
newest size if one was skipped. Nothing sets the throttle yet, so no
behaviour change.

### Change in `src/clients.rs`, `ClientAction`

Add next to `InteractiveResizeConfigure`:

```rust
/// A throttled resize configure was skipped while the window was busy, and
/// the window has now committed. Work out the newest size and send it.
FlushDeferredResizeConfigure {
    xdg_toplevel: Resolved<XdgToplevelId>,
},
```

Handler in the client `process` match, as a method
`flush_deferred_resize_configure(&mut self, state, dispatcher, xdg_toplevel)`:

1. If `xdg_toplevel.try_ref(state)` is `None`, return. Get `window` and the
   root surface (`state.root_surface_for_surface(xdg_surface.wl_surface())`,
   return if `None`).
2. If `state.seat.pointer_interactive_grab` is
   `Some(ActiveGrabState::Resize { window: grab_window, last_size, .. })` with
   `grab_window == window` (find the right path for the grab type: it is
   `crate::input::types::ActiveGrab`, aliased as `ActiveGrabState` and
   `PointerInteractiveGrab`), dispatch to this client
   `ClientAction::InteractiveResizeConfigure { xdg_toplevel, width: last_size.0, height: last_size.1, resizing: true }`
   (`dispatcher.dispatch_to(self.id, ...)` or however other client-side code
   dispatches to its own client), and return.
3. Else if `state.tiled_window_geometry(window).is_some()`, call
   `self.reconfigure_toplevels_for_roots(state, dispatcher, vec![root])` and
   return. (Restricting this to tiled windows matters:
   `reconfigure_mapped_toplevel` can consume a floating window's
   `take_window_floating_restore` at an unexpected time.)
4. Else do nothing.

### Change in `src/wayland_objects/xdg_surface.rs`, `apply_commit_role_changes`

At the end of the function, **after** the `reset_on_unmap` block:

```rust
if self.release_resize_throttle_on_commit() {
    if let RoleObject::Toplevel(xdg_toplevel) = self.role_object {
        dispatcher.dispatch_to(
            client.client_id(),
            ClientAction::FlushDeferredResizeConfigure { xdg_toplevel },
        );
    }
}
```

Check how `ClientDispatcher` dispatches a `ClientAction` to a client
(`src/wayland_objects/wl_surface.rs:2592` does
`dispatcher.dispatch_to(client.client_id(), crate::clients::ClientAction::RefreshSurfaceOutputs)`)
and do the same. Check that `RoleObject::Toplevel` holds a
`Resolved<XdgToplevelId>`; if it holds something else, convert it the way
other code in the file does.

Why a dispatched action and not a direct call: the commit runs with the
surface and xdg surface grabbed, and the flush needs `&mut Client` and
`&mut State` freely.

### Tests

- In `xdg_surface.rs` tests or the `wl_surface.rs` tests that drive a real
  commit (the ones that call `client.test_reconfigure_mapped_toplevels`, near
  `wl_surface.rs:4749` and `5498`): set a throttle and the deferred flag on a
  mapped toplevel's `XdgSurface` (add a `#[cfg(test)]` setter if needed), ack
  the throttled serial, commit, and assert
  `FlushDeferredResizeConfigure` is queued for that client
  (`dispatcher.test_has_queued_action_for`, see `src/runner.rs:381`).
  Commit again: nothing new is queued.
- Same without the ack: commit queues nothing.
- `flush_deferred_resize_configure` for a tiled window not being resized and
  whose layout did not change sends no configure (pending configure count
  unchanged). If building a tiled window in a test needs helpers that do not
  exist, skip this one and say so in the commit message.

### Commit

`Send a deferred resize configure once the window commits the last one.`

---

## Phase 3: throttle tiled resize configures

Goal: while a tiled window is being resized, at most one resize configure is
in flight for it.

### Change in `src/wayland_objects/xdg_surface.rs`

Add next to `send_tiled_layout_configure_if_changed`:

```rust
/// Tiled configure during an interactive resize: skipped when unchanged,
/// and held back while the previous resize configure is not committed yet
/// (up to `RESIZE_CONFIGURE_TIMEOUT`).
pub fn send_tiled_resize_configure_throttled(
    &mut self,
    client: &Client,
    state: &State,
    xdg_surface: &mut XdgSurface,
    geometry: crate::root_geometry::CommittedRootGeometry,
    configure_geometry: crate::root_geometry::ConfigureGeometry,
    now: std::time::Instant,
    dispatcher: &mut ClientDispatcher,
) {
    let (width, height) = configure_geometry.size;
    let states = self.layout_states(geometry.fullscreen, true);
    if self.configure_is_current(xdg_surface, width, height, &states, Some(configure_geometry.size)) {
        return;
    }
    if !xdg_surface.resize_configure_allowed(now) {
        return;
    }
    self.send_tiled_layout_configure(
        client, state, xdg_surface, geometry, configure_geometry, true, dispatcher,
    );
    xdg_surface.note_resize_configure_sent(now);
}
```

The "unchanged" check must come **before** the throttle check, so an
unchanged step does not mark a deferred configure.

### Change in `src/clients.rs`, `reconfigure_mapped_toplevel`

In the tiled branch: if `resizing` is true, call
`send_tiled_resize_configure_throttled(..., std::time::Instant::now(), ...)`;
otherwise keep `send_tiled_layout_configure_if_changed` as today. Leave the
other two branches unchanged.

`resizing` is false for the reconfigure sent on release (the grab is already
cleared then), so the final size and the removal of the `Resizing` state are
never throttled.

To make this testable, take `now` as a parameter of `reconfigure_mapped_toplevel`
if that is simple (callers pass `Instant::now()`); otherwise call
`Instant::now()` inside and test the throttled method directly.

### Tests

Reuse the mapped-toplevel setup from the phase 2 tests, with the window tiled
and in a `ResizeTiled` grab if existing helpers allow it (see
`tiled_resize_grab_is_cleared_on_client_removal` in `src/seat.rs`). If they
do not, test `send_tiled_resize_configure_throttled` directly on an
`XdgToplevel` and `XdgSurface` built like the `configure_is_current_*` tests.

- First call with size A at `t0` → one configure queued.
- Second call with size B at `t0 + 10ms` → nothing queued, deferred flag set.
- Third call with size A again at `t0 + 10ms`… (unchanged compared with the
  last one sent) → nothing queued.
- Call with size B at `t0 + 60ms` → sent (timeout).
- After acking and the commit release (phase 2 helper), a call with size C at
  `t0 + 1ms` → sent.

### Commit

`Throttle tiled resize configures to one in flight per window.`

---

## Phase 4: throttle floating interactive resize configures

Goal: same for floating interactive resize.

### Change in `src/wayland_objects/xdg_surface.rs`

Add next to `send_interactive_resize_configure`:

```rust
/// Floating configure during an interactive resize: held back while the
/// previous resize configure is not committed yet (up to
/// `RESIZE_CONFIGURE_TIMEOUT`). The grab keeps the newest size in
/// `last_size`; the deferred flush reads it from there.
pub fn send_interactive_resize_configure_throttled(
    &mut self,
    client: &Client,
    state: &State,
    configure_bounds: Option<(i32, i32)>,
    xdg_surface: &mut XdgSurface,
    width: i32,
    height: i32,
    now: std::time::Instant,
    dispatcher: &mut ClientDispatcher,
) {
    if !xdg_surface.resize_configure_allowed(now) {
        return;
    }
    self.send_interactive_resize_configure(
        client, state, configure_bounds, xdg_surface, width, height, true, dispatcher,
    );
    xdg_surface.note_resize_configure_sent(now);
}
```

No "unchanged" check is needed: the grab only calls `interactive_resize`
when `last_size` changed (`src/input/grab.rs`, `Resize` arm, `if last_size != (width, height)`).

### Change in `src/clients.rs`, `InteractiveResizeConfigure` handler (around line 3391)

If `resizing` is true, call `send_interactive_resize_configure_throttled(..., Instant::now(), ...)`.
If `resizing` is false, keep calling `send_interactive_resize_configure` as
today: that is the final configure of the resize, and it must always go out.
Keep the `capture::note_window_state` call after both.

### Check the flush path

Phase 2's `flush_deferred_resize_configure` sends
`InteractiveResizeConfigure { resizing: true }` with the grab's `last_size`.
Confirm by reading the grab code that `last_size` is updated on every step
even when the configure is held back (it is set right after the
`interactive_resize` call, independently of what the client side does). If
not, stop and report.

Also confirm the X11 path is untouched: `XwmToplevel::interactive_resize`
(`src/xwayland/xwm/toplevel.rs:183`) dispatches `WmEvent::Resize` and does
not use `ClientAction::InteractiveResizeConfigure`.

### Tests

Same pattern as phase 3, on `send_interactive_resize_configure_throttled`:
first call sends, second within 50 ms is held back and sets the deferred flag,
after the timeout it sends, and after ack + commit release it sends. Plus:
the plain `send_interactive_resize_configure` with `resizing == false` still
sends while a throttle is active.

### Commit

`Throttle floating interactive resize configures to one in flight.`

---

## Phase 5 (C): refresh only the committed surface's tree on commit

Goal: a changed commit refreshes output membership for its own surface tree
instead of every root of the client.

### Audit first (write the result in the commit message)

Compare `refresh_surface_outputs` with `refresh_root_surface_outputs` /
`refresh_surface_tree_outputs_for_root` in `src/clients.rs`. List everything
the full refresh does besides calling the per-root body for each root (for
example: clearing the outputs of surfaces that are no longer roots, cursor or
drag icon handling, sending `done`/flushes, preferred-scale updates). If the
full refresh does something that a commit of one surface could need for
**other** trees, stop and report.

Also check what the walk from a root covers. `State::root_surface_for_surface`
(`src/state.rs:3008`) maps popups to their parent toplevel's root and
subsurfaces to their parent root. Confirm that the per-root walk covers that
root's subsurfaces and popups, so that for any surface `S`, refreshing
`root_surface_for_surface(S)` includes `S`. If it does not, stop and report.

### Change in `src/wayland_objects/wl_surface.rs`, `on_commit` (around 2585-2596)

Replace the `RefreshSurfaceOutputs` dispatch inside `if changed { ... }` with:

1. Compute `root` for `resolved_surface`. `this` is grabbed at that point, and
   `root_surface_for_surface` may `try_ref` the surface itself (see the
   comment at `src/state.rs:3013`), so do it with the surface ungrabbed:
   `client.with_ungrabbed(this, state, |state| state.root_surface_for_surface(resolved_surface))`,
   following the pattern used elsewhere in `on_commit`.
2. If `Some(root)`: dispatch
   `ClientAction::RefreshSurfaceTreeOutputs { root }` to this client.
   If `None`: dispatch `RefreshSurfaceOutputs` as today.
3. Update the `log::debug!` line to name the action and root.

Leave the second `RefreshSurfaceOutputs` in `force_unmap_for_role_dismissal`
(around line 3116) as it is: it is rare, and dismissal may change other trees.

### Tests

- A changed commit of a mapped toplevel queues `RefreshSurfaceTreeOutputs`
  with that toplevel's root, and does not queue `RefreshSurfaceOutputs`. Use
  the commit test setup from earlier phases and
  `dispatcher.test_has_queued_action_for`.
- If an existing test asserts `RefreshSurfaceOutputs` after a commit, update
  it and mention it in the commit message.
- Optional, if a popup or subsurface test setup exists: a commit of the
  child queues `RefreshSurfaceTreeOutputs` with the parent toplevel's root.

### Commit

`Refresh only the committed surface's tree on commit.`

---

## Phase 6: final verification (no commit unless a fix is needed)

1. `cargo build --release` and `cargo test`. Compare with the phase 0
   baseline.
2. `git log --oneline a5d4b7f..HEAD` shows five commits (phases 1-5).
3. Report to the user, who will test by hand:
   - **Tiled:** two or three Alacritty windows tiled side by side, drag the
     border quickly for several seconds. The windows should follow the
     pointer closely. In the log, the number of `xdg_toplevel::Configure`
     events sent to each window should be close to its number of commits
     (instead of about 8 per commit).
   - Stop moving mid-drag: within a frame or two the windows reach the
     pointer's size (the deferred configure is sent on commit).
   - Release and cancel: the final size is right and the `Resizing` state is
     gone.
   - **Floating:** resize a floating window from a corner, quickly. Same
     expectations. Also resize a client that is slow to redraw (for example a
     big browser window): it may lag, but should get a new size at least
     every 50 ms and the right size on release.
   - An X11 window, tiled and floating, still resizes (X11 is not
     throttled).
   - Phase 5: move windows between outputs, open popups and menus near an
     output edge, scale changes still reach clients (`wl_surface.enter`/
     `leave`, preferred scale), and the cursor and drag icon still update.

## Out of scope

- Configure groups and transactions: sending both resized windows their
  sizes together and drawing the new layout only once both have committed.
  Worth doing if the two halves of a split still look uneven after this.
- Throttling configures outside interactive resize.
- The release build logging at TRACE.
