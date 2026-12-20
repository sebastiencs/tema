# Firefox tab drag: lag and missing drag icon — implementation plan

Work directly on the `xdg-protos` branch in `/home/sebastien/travaux/xdg-protos`
(starting commit `bb1a1aa`). Do the phases **in order, one commit per phase**.
Each phase must build and keep `cargo test` green before moving on.
Do not touch anything outside the files a phase names unless the phase says so.
Commit subjects follow the repo style: short, imperative, no prefix
(e.g. "Send drag target only when the accepted MIME type changes").

Line numbers below are from `bb1a1aa`; they will drift as phases land. Search by
the function names given.

---

## Background (read once)

While Firefox drags a tab (`wl_data_device.start_drag` with a 170×108 icon
surface), tema's main loop saturates: libinput reports `SYN_DROPPED`, the
pointer lags, and the output flip watchdog discards frames, so the icon is
never seen. A 4-second drag produced:

| What | Count |
|---|---|
| `wl_data_device.motion` sent to Firefox | ~1,500 |
| `wl_data_offer.set_actions` / `accept` received | ~8,000 each |
| `wl_data_offer.action`, `wl_data_source.target`, `wl_data_source.action` sent | ~7,000 each |
| full `refresh_surface_outputs` walks of every Firefox surface | ~2,300 |

Two causes, fixed separately:

1. **Action/target ping-pong.** tema answers every `set_actions` / `accept`
   with `action` / `target` events even when nothing changed. Firefox is both
   the drag source and the target, reacts to each event by sending
   `set_actions` / `accept` again → ~5 round trips per motion. jay and wlroots
   only emit these events when the value changes
   (jay: `src/ifs/ipc/wl_data_source.rs`, `update_selected_action`,
   `if selected_action.replace(action) != action`).
2. **Whole-client output refresh on every pointer motion.** Each motion
   dispatches `ClientAction::RefreshSurfaceOutputs` to the drag-icon owner
   (and to the owner of a client cursor surface, and to the window being
   moved/resized). That walks *every* root surface of the client and does
   output math, capture sync, scale resend and dmabuf feedback per surface,
   just to place one small icon. Fix: (A) a targeted per-tree refresh action,
   and (B) skip dispatching it for the icon/cursor when the set of outputs it
   overlaps did not change (what wlroots does for its cursor:
   `types/output/cursor.c`, `output_cursor_update_visible`).

Important fact for cause 2: surface output membership only drives protocol
events (`wl_surface.enter/leave`, preferred scale, dmabuf feedback, capture
outputs). Rendering and frame callbacks do **not** depend on it
(frame callbacks come from `frame_callback_surfaces` built by the renderer in
`src/drm.rs`). So refreshing membership less often cannot hide the icon.

---

## Phase 0 — Baseline

1. `cd /home/sebastien/travaux/xdg-protos && git status` must be clean
   (except this untracked plan file). `git log -1` should be `bb1a1aa` or a
   descendant the user approved.
2. Run `cargo build` and `cargo test`. Record any tests that already fail;
   they are not yours to fix. Report them in your summary.

No commit.

---

## Phase 1 — Send `wl_data_source.target` / `.action` only on change

**Files:** `src/wayland_objects/wl_data_offer.rs` (and `src/seat.rs` only if
you change a setter signature).

### Current code
In `impl ... for WlDataOffer` request handling (`fn on`, match on
`wl_data_offer::Request`):

- `Accept { serial: _, mime_type }` (≈ line 236): calls
  `state.seat.set_active_drag_accepted_mime(...)`, ignores its `bool` result
  (`let _ =`), then **always** dispatches
  `ClientAction::DataSourceEvent { event: DataSourceClientEvent::Target(accepted_mime) }`
  to the source client.
- `SetActions { dnd_actions, preferred_action }` (≈ line 389): computes
  `chosen_action` with `choose_dnd_action`, calls
  `state.seat.set_active_drag_negotiation_actions(...)` ignoring the result,
  sends `action` to this offer and to every other active offer (Phase 2 deals
  with those), then **always** dispatches
  `DataSourceClientEvent::Action { dnd_action: chosen_action }` to the source.

Seat setters (`src/seat.rs`, `impl SeatState`):
- `set_active_drag_accepted_mime` (≈ line 917) returns `true` only when
  `drag.negotiation.accepted_mime` actually changed. Use it as is.
- `set_active_drag_negotiation_actions` (≈ line 940) returns `true` when any of
  `destination_actions`, `preferred_action`, `chosen_action` changed. That is
  broader than what we need (we care about `chosen_action` only).

### Changes
1. **Accept:** dispatch `DataSourceClientEvent::Target(...)` only when
   `set_active_drag_accepted_mime` returned `true`.
2. **SetActions:** before calling the setter, read the previous value:
   `let previous_chosen = state.seat.active_drag().map(|d| d.negotiation.chosen_action);`
   After calling the setter, compute
   `let chosen_changed = previous_chosen != Some(chosen_action);`
   (keep calling the setter unconditionally so destination/preferred actions
   are still recorded). Dispatch `DataSourceClientEvent::Action` to the source
   only when `chosen_changed`.
   Leave the per-offer `send_action` calls exactly as they are in this phase.
3. Do **not** change these other senders; they are one-shot and must keep
   working:
   - `src/input/focus.rs` (≈ line 685–700): on target change sends
     `Target(None)` and `Action { dnd_action: 0 }` to the source. Together with
     `SeatState::set_active_drag_target` resetting `negotiation` to default
     (`chosen_action = 0`, `accepted_mime = None`), this keeps "what the source
     was last told" equal to the negotiation state, which is why comparing
     against the negotiation state is correct.
   - drop path in `src/clients.rs` (≈ line 1935–1950), legacy-destroy path
     (`wl_data_offer.rs` ≈ line 160–175) and `Finish` (≈ line 370–380).
   - `set_active_drag_chosen_action` call in `src/clients.rs` (≈ line 1842,
     legacy data device fallback): leave as is.

### Why this is safe
The source's view (`target`, `action`) always equals `drag.negotiation`
(`accepted_mime`, `chosen_action`) because every reset of the negotiation
(target change) is accompanied by `Target(None)` + `Action(0)`. So "negotiation
unchanged" ⇒ "source already has this value".

### Tests (in the `tests` module at the bottom of `wl_data_offer.rs`)
Reuse the existing helpers there (`set_drag_with_offers`,
`insert_sourced_drag_offer`, `accept_request`, `queued_actions_for`, and look
at `accept_allows_unadvertised_mime_for_compatibility` for a full example of
driving `offer.on(...)` and asserting with
`dispatcher.test_has_queued_action_for::<ClientAction, ClientId>`). If there is
no helper to build a `SetActions` raw request, add one next to
`accept_request`, modelled on it.

Add:
1. `repeated_accept_with_same_mime_sends_target_once`: accept `"text/plain"`
   → one `DataSourceEvent::Target(Some("text/plain"))` queued for the source.
   Fresh dispatcher, accept `"text/plain"` again → no `Target` queued. Accept
   `""` → `Target(None)` queued.
2. `repeated_set_actions_sends_source_action_once`: source with
   `Copy | Move` actions; `set_actions(Copy|Move, Move)` → one
   `DataSourceEvent::Action { dnd_action: Move }`. Repeat identical → none.
   `set_actions(Copy, Copy)` → `Action { Copy }` queued.
3. `set_actions_changing_only_mask_does_not_resend_source_action`: two calls
   whose `dnd_actions` differ but whose `chosen_action` is the same → second
   call queues no source `Action`.

Existing tests asserting a `Target`/`Action` after the first request must keep
passing; if one asserts a resend of an unchanged value, update it and say so in
your summary.

Commit: "Send drag target and action to the source only when they change".

---

## Phase 2 — Send `wl_data_offer.action` only on change, per offer

**Files:** `src/wayland_objects/wl_data_offer.rs`, `src/clients.rs`.

### Current code
- `WlDataOffer` struct (≈ line 18) has no memory of the last action sent.
- `WlDataOffer::send_action(&self, dnd_action, dispatcher)` (≈ line 119)
  sends unconditionally (if the offer version ≥ `ACTION_SINCE`).
- Callers:
  - `wl_data_offer.rs` `SetActions` handler: `self.send_action(chosen_action, …)`
    for this offer, then a loop over
    `state.seat.active_drag_offer_ids(client.client_id())` calling
    `other_offer.rref(state).send_action(chosen_action, …)` for the others.
  - `src/clients.rs` ≈ line 1611, in `create_data_offer_for_device`: on a new
    drag offer, sends `source_actions`, then `send_action(chosen_action)` if
    `chosen_action != 0`.

### Changes
1. Add a field `last_sent_action: Option<u32>` to `WlDataOffer`, initialised to
   `None` in `WlDataOffer::new` (and in any other constructor / test builder
   such as `fake_offer`).
2. Change `send_action` to `&mut self` and make it dedupe:
   ```rust
   pub fn send_action(&mut self, dnd_action: u32, dispatcher: &mut ClientDispatcher) {
       if self.version < wl_data_offer::ACTION_SINCE {
           return;
       }
       if self.last_sent_action == Some(dnd_action) {
           return;
       }
       self.last_sent_action = Some(dnd_action);
       self.send_event(wl_data_offer::Event::Action { dnd_action }, dispatcher);
   }
   ```
   `None` means "never sent", so the first `set_actions` on a new offer always
   gets an answer even if the action is `0`.
3. Update callers to get a mutable reference:
   - In the `SetActions` handler `self` is already the grabbed offer, so
     `self.send_action(...)` works once the method takes `&mut self`.
   - In the "other offers" loop use `other_offer.ref_mut(state)` (or
     `try_grab`, mirroring how other code in this file obtains a mutable
     offer) instead of `rref`. The loop already skips `other_offer == offer`,
     so the grabbed `self` is never re-borrowed.
   - In `clients.rs` offer creation, `self.ref_object_mut(offer_id, state)` is
     already mutable; keep it.

### Tests
1. `repeated_set_actions_sends_offer_action_once`: one offer; identical
   `set_actions` twice → exactly one `wl_data_offer.action` written. Use a
   fresh dispatcher per call and check
   `test_has_queued_action::<IoUringAction>(|a| matches!(a, IoUringAction::Sendmsg { .. }))`
   like `refresh_surface_outputs_resends_fractional_scale_when_output_scale_changes`
   in `clients.rs` does, and/or read `last_sent_action` on the offer.
2. `first_set_actions_with_none_still_answers`: fresh offer, `set_actions(0, 0)`
   → one `action(0)` sent; repeat → nothing sent.
3. `sibling_offer_gets_action_only_on_change`: two offers on the same drag
   (`set_drag_with_offers`), `set_actions` on offer A twice with the same
   values → offer B's `last_sent_action` is set after the first call and the
   second call sends nothing to B.

Commit: "Send wl_data_offer.action only when it changes for that offer".

### Manual check after Phase 2 (ask the user to do it; you cannot)
Run tema with Firefox, drag a tab for a few seconds, then on the log:
```bash
grep -c 'wl_data_offer::SetActions' LOG.txt
grep -c 'wl_data_source::Action' LOG.txt
grep -c 'wl_data_device::Motion' LOG.txt
```
Expected: `SetActions` roughly ≤ the number of motions (not ~5×), and
`wl_data_source::Action` a handful, not thousands.

---

## Phase 3 — Extract the per-root body of `refresh_surface_outputs` (no behaviour change)

**File:** `src/clients.rs`.

### Current code
`Client::refresh_surface_outputs` (≈ line 2412) does:
```
roots = state.root_surfaces()
active_cursor_surface = active_cursor_surface_refresh_params(state, self.id)
active_dnd_icon_surface = active_dnd_icon_surface_refresh_params(state, self.id)
for root in roots:
    skip if not ours / not root
    skip if state.is_popup_root_surface(root)       // popups refreshed via parent
    if cursor role      -> refresh tree at cursor base if it is the active cursor, else clear
    if input-popup role -> refresh at ime::popup_output_base, else clear
    if dnd-icon role    -> refresh tree at icon base if it is the active icon, else clear
    if !root_has_protocol_visibility -> clear
    else refresh_surface_tree_outputs(root, 0, 0)
```
Helpers: `refresh_surface_tree_outputs` (≈ line 2711),
`clear_surface_tree_outputs`, `active_cursor_surface_refresh_params`
(≈ line 2843), `active_dnd_icon_surface_refresh_params` (≈ line 2862).

### Changes
1. Move the loop body into a new method:
   ```rust
   fn refresh_root_surface_outputs(
       &mut self,
       state: &mut State,
       dispatcher: &mut ClientDispatcher,
       root_surface: Resolved<WlSurfaceId>,
       active_cursor_surface: Option<(Resolved<WlSurfaceId>, i32, i32)>,
       active_dnd_icon_surface: Option<(Resolved<WlSurfaceId>, i32, i32)>,
   )
   ```
   It contains everything from `let Some(surface) = root_surface.try_ref(state)`
   to the final `refresh_surface_tree_outputs(..., 0, 0)`, including the
   ownership, `is_root` and popup-root checks (they become early `return`s
   instead of `continue`s).
2. `refresh_surface_outputs` keeps computing `root_surface_ids` and both
   param tuples once, then calls `refresh_root_surface_outputs` per root.
3. Keep the existing `log::debug!` lines (one in the outer function, the
   "root candidate" one inside the new method).

No new tests: existing ones (e.g.
`refresh_surface_outputs_resends_fractional_scale_when_output_scale_changes`)
cover this. `cargo test` must pass unchanged.

Commit: "Split the per-root body out of refresh_surface_outputs".

---

## Phase 4 — Add a targeted `RefreshSurfaceTreeOutputs { root }` action

**File:** `src/clients.rs` (plus any exhaustive `ClientAction` match elsewhere).

### Changes
1. In `pub enum ClientAction` (≈ line 678, next to `RefreshSurfaceOutputs`) add:
   ```rust
   /// Recompute output membership for one root surface tree of this client
   /// (root, subsurfaces, popups). Cheaper than `RefreshSurfaceOutputs` when
   /// only one tree moved, e.g. the drag icon or cursor on pointer motion.
   RefreshSurfaceTreeOutputs { root: Resolved<WlSurfaceId> },
   ```
   Search the crate for other `match`es on `ClientAction` that list
   `RefreshSurfaceOutputs` (e.g. `src/wayland_objects/zwp_input_popup_surface_v2.rs`
   ≈ line 430) and give the new variant the same treatment there.
2. Handle it in `Client`'s `ClientAction` match (≈ line 3156, next to
   `RefreshSurfaceOutputs => …`):
   ```rust
   RefreshSurfaceTreeOutputs { root } => {
       self.refresh_surface_tree_outputs_for_root(state, &mut dispatcher, root);
   }
   ```
   with
   ```rust
   pub(crate) fn refresh_surface_tree_outputs_for_root(
       &mut self,
       state: &mut State,
       dispatcher: &mut ClientDispatcher,
       root: Resolved<WlSurfaceId>,
   ) {
       if root.client_id() != self.id || !root.exists(state) {
           return;
       }
       let cursor = active_cursor_surface_refresh_params(state, self.id);
       let dnd_icon = active_dnd_icon_surface_refresh_params(state, self.id);
       self.refresh_root_surface_outputs(state, dispatcher, root, cursor, dnd_icon);
   }
   ```
   `refresh_root_surface_outputs` already returns early for non-root surfaces
   and popup roots, so a stale or wrong `root` is harmless.

### Tests (in `clients.rs` tests, next to
`refresh_surface_outputs_resends_fractional_scale_when_output_scale_changes`,
which shows how to build a state, an output, a mapped root surface with
`test_map`, and a `ClientDispatcher` via `client.test_dispatcher`)
1. `targeted_refresh_updates_only_that_root`: one output
   (`test_output_drm1(0, 0, 200, 120)`), two mapped root surfaces A and B of
   the same client, both registered with `state.register_root_surface`.
   Call `refresh_surface_tree_outputs_for_root(A)`. Assert A
   `contains_output(output_id)` and B does not. Then call the full
   `refresh_surface_outputs` and assert B now does.
2. `targeted_refresh_ignores_other_clients_root`: root owned by client 10,
   call on client 9 → membership unchanged, no `Sendmsg` queued.

Commit: "Add a per-tree surface output refresh action".

---

## Phase 5 — Use the targeted action on the per-motion paths

**Files:** `src/seat.rs`, `src/input/grab.rs`.

### Changes
1. `src/seat.rs`, `fn refresh_visible_cursor_surface_outputs` (≈ line 2256):
   dispatch `ClientAction::RefreshSurfaceTreeOutputs { root: cursor.surface }`
   to `cursor.surface.client_id()` instead of `RefreshSurfaceOutputs`.
2. `src/seat.rs`, `fn refresh_visible_dnd_icon_surface_outputs` (≈ line 2265):
   take `state.seat.active_drag()`, its `icon_surface` (return if `None`), and
   dispatch `RefreshSurfaceTreeOutputs { root: icon }` to
   `drag.source.initiator_client_id()` (same target client as today; the
   handler also checks `root.client_id() == self.id`).
3. `src/input/grab.rs`, the two interactive move/resize spots that dispatch
   `RefreshSurfaceOutputs` to `root_surface.client_id()` right after
   `interactive_damage_rect` (≈ lines 190–200 and 843–850): dispatch
   `RefreshSurfaceTreeOutputs { root: root_surface }` instead.
4. `src/input/grab.rs` has its own `fn refresh_visible_cursor_surface_outputs`
   (≈ line 985): switch it the same way as step 1.

### Do NOT change (they need the whole client, or are rare)
- `update_visible_cursor_for_grab_change`, `update_idle_pointer_cursor`,
  `wl_pointer.rs` set_cursor, `wp_cursor_shape_device_v1.rs`: they refresh the
  *previous* cursor owner so its old cursor surface gets cleared.
- `finish_active_drag`, `cancel_active_drag`, `wl_data_device.rs` start_drag.
- `wl_surface.rs` commit, `input/ime.rs`, `zwp_input_popup_surface_v2.rs`.
- `OutputStateChanged`, `OutputRemoved`, `WorkspaceStateChanged`, wire scale
  paths in `clients.rs`.

### Tests
- Update any existing test that asserts `RefreshSurfaceOutputs` after a
  pointer motion or interactive grab motion to expect
  `RefreshSurfaceTreeOutputs { root }` with the right root. The test
  `cancelling_drag_with_icon_refreshes_source_outputs` (`seat.rs`) is about
  cancel and must stay unchanged.
- Add in `seat.rs` tests `drag_motion_refreshes_only_icon_tree`: active drag
  with `icon_surface: Some(icon)` (copy the `DragState` setup from
  `cancelling_drag_with_icon_refreshes_source_outputs`), call
  `refresh_visible_dnd_icon_surface_outputs`, assert
  `RefreshSurfaceTreeOutputs { root }` with `root == icon` is queued for the
  initiator and `RefreshSurfaceOutputs` is not.
  (Phase 6 adds a gate that needs a mapped icon on an output; when you reach
  Phase 6, adapt this test so the icon is mapped and on an output.)

Commit: "Refresh only the moved surface tree on pointer motion".

---

## Phase 6 — Skip the icon/cursor refresh when its outputs did not change

**Files:** `src/clients.rs`, `src/seat.rs`, `src/wayland_objects/wl_data_device.rs`.

Goal: on a single monitor, after the drag starts, pointer motion dispatches
**no** refresh; one is dispatched only when the icon (or cursor) starts or
stops overlapping an output, or its primary output changes.

Precision decision (from the user): compare using the **root surface bounds
only** (the same rectangle `collect_dnd_render_items` in `src/drm.rs` uses for
the icon). Accepted limitation: a subsurface of the icon/cursor that sticks
out of the root could get `enter`/`leave` late, until its next commit
(commits already trigger a full refresh). Write this in a comment on the gate.

### Changes
1. **Output key helper** in `src/clients.rs` (near
   `active_dnd_icon_surface_refresh_params`):
   ```rust
   /// Ordered outputs (primary first) that `root`'s own bounds overlap when
   /// placed at `base`. Same ordering as `surface_intersecting_outputs`, so it
   /// matches what `refresh_surface_tree_outputs` stores for the root.
   pub(crate) fn root_surface_outputs_at(
       state: &State,
       root: Resolved<WlSurfaceId>,
       base_x: i32,
       base_y: i32,
   ) -> Vec<OutputId>
   ```
   Implementation: `root.try_ref(state)` → `render_state_at(base_x, base_y)` →
   `surface_intersecting_outputs(state, &render_state)`; return an empty `Vec`
   if any step yields `None`. Keep the order: the first entry is the primary
   output, which drives preferred scale, so a primary-output change counts as
   a change.
2. Make `active_cursor_surface_refresh_params` and
   `active_dnd_icon_surface_refresh_params` `pub(crate)` so `seat.rs` computes
   exactly the same base position. Call them with the owner's client id
   (`cursor.surface.client_id()` / `drag.source.initiator_client_id()`).
3. **Hint storage** in `SeatState` (`src/seat.rs` ≈ line 321):
   ```rust
   /// Last (surface, outputs) for which an icon/cursor tree refresh was
   /// dispatched on pointer motion. Lets motion skip the refresh when the
   /// outputs are unchanged.
   cursor_outputs_hint: Option<(Resolved<WlSurfaceId>, Vec<OutputId>)>,
   dnd_icon_outputs_hint: Option<(Resolved<WlSurfaceId>, Vec<OutputId>)>,
   ```
   Initialise to `None` wherever `SeatState` is constructed. Add methods
   `replace_cursor_outputs_hint(&mut self, hint: Option<…>) -> bool` and
   `replace_dnd_icon_outputs_hint(&mut self, hint: Option<…>) -> bool`
   (return `true` if the stored value changed), plus
   `clear_dnd_icon_outputs_hint(&mut self)`.
4. **Gate** in `src/seat.rs`:
   - Change `refresh_visible_cursor_surface_outputs` and
     `refresh_visible_dnd_icon_surface_outputs` to take `state: &mut State`
     (their callers in `handle_pointer_motion` /
     `handle_pointer_motion_absolute` already hold `&mut State`).
   - Cursor: if `state.seat.visible_cursor_source()` is not
     `CursorSourceRef::Surface { cursor }` → set the cursor hint to `None` and
     return. Otherwise get `(surface, base_x, base_y)` from
     `active_cursor_surface_refresh_params(state, cursor.surface.client_id())`
     (return if `None`), build
     `key = (surface, root_surface_outputs_at(state, surface, base_x, base_y))`.
     If `replace_cursor_outputs_hint(Some(key))` returned `false` → return
     without dispatching. Else dispatch
     `RefreshSurfaceTreeOutputs { root: surface }` as in Phase 5.
   - Dnd icon: same with `active_dnd_icon_surface_refresh_params(state,
     drag.source.initiator_client_id())` and the dnd hint. No active drag or
     no icon → hint `None`, return.
   - The `grab.rs` copy of `refresh_visible_cursor_surface_outputs` is not on
     the motion path; leave it ungated.
5. **Reset points for the dnd hint** (so a new drag never inherits an old
   hint): call `state.seat.clear_dnd_icon_outputs_hint()` in
   `wl_data_device.rs` start_drag just before `state.seat.set_active_drag(...)`
   (≈ line 290), and in `seat::finish_active_drag` and
   `seat::cancel_active_drag` right after `clear_active_drag()` succeeds.
   The cursor hint needs no extra reset: the key contains the surface, and the
   "not a surface cursor" branch clears it.
6. Do **not** change the `request_outputs_for_points(...)` calls in the motion
   handlers: the icon still has to be redrawn on every motion. Only the
   membership refresh is gated.

### Why the hint cannot go stale in a harmful way
- The key is recomputed from current state on every motion, against the
  current output layout, so a moved icon, changed hotspot, new cursor surface
  or changed layout produces a different key and a refresh.
- Everything else that changes membership (commit, output/scale/workspace
  change, cursor set/unset, drag start/end) already dispatches a full
  `RefreshSurfaceOutputs`, which computes the membership the key describes,
  so "key unchanged" still means "membership already correct".
- A full refresh clears the icon/cursor tree only when it stops being the
  active icon/cursor; that ends the drag or changes the visible cursor
  source, which resets the hint.

### Tests (`seat.rs` tests; see the `clients.rs` test above for mapping
surfaces with `test_map`, `test_support::test_output_drm1` for outputs;
`state.seat.pointer_pos` can be set directly in tests)
1. `dnd_icon_refresh_skipped_while_outputs_unchanged`: one output
   `(0,0,200,120)`, drag with a mapped 20×20 icon. Pointer at (50,50) → call
   `refresh_visible_dnd_icon_surface_outputs` → one
   `RefreshSurfaceTreeOutputs` queued. Fresh dispatcher, pointer (60,60) →
   none queued.
2. `dnd_icon_refresh_when_crossing_outputs`: outputs `(0,0,200,120)` and
   `(200,0,200,120)`. Pointer (50,50) → refresh. Pointer (190,50) (icon
   straddles both) → refresh. Pointer (300,50) → refresh. Pointer (310,50) →
   none.
3. `new_drag_does_not_reuse_previous_icon_hint`: first step of test 1,
   `cancel_active_drag`, start a new `DragState` with the same icon at the
   same position (and call `clear_dnd_icon_outputs_hint` as start_drag would,
   or go through the start_drag path) → refresh queued again.
4. `cursor_refresh_skipped_while_outputs_unchanged`: same as test 1 for a
   surface cursor set with `state.seat.set_cursor_surface(...)`.

Commit: "Skip drag icon and cursor output refresh when their outputs are unchanged".

---

## Phase 7 — Final verification

1. `cargo build` (no new warnings in touched files), `cargo test`.
2. Summarise for the user: commits made, tests added, any pre-existing
   failures from Phase 0.
3. Ask the user to run tema, drag a Firefox tab for a few seconds on one
   monitor (and across monitors if they have two), and check:
   - the tab thumbnail follows the pointer and the pointer is smooth;
   - in the log:
     ```bash
     grep -c 'refresh_surface_outputs client=' LOG.txt
     grep -c 'flip watchdog fired' LOG.txt
     grep -c 'SYN_DROPPED' LOG.txt
     grep -c 'wl_data_offer::SetActions' LOG.txt
     ```
     Expected: full refreshes only at drag start/end and on commits (tens,
     not thousands), no watchdog fires, no `SYN_DROPPED`, `SetActions` close
     to the number of motions.
   Note: tema logs at TRACE level synchronously (`src/logger.rs`,
   `log::set_max_level(LevelFilter::Trace)`), which slows everything; if lag
   remains, test once with a lower level before blaming these paths.

Out of scope (do not do): flip watchdog changes, motion coalescing, logging
changes, targeted refresh on commit, skipping side effects inside
`refresh_surface_tree_outputs`.
