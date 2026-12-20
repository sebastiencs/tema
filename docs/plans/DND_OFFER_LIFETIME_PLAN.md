# Keep drag `wl_data_offer` objects alive until the client destroys them

## The bug

Firefox crashed during a tab drag (`application/x-moz-tabbrowser-tab`, plain
`wl_data_device.start_drag`). When the pointer left Firefox for Alacritty, tema
sent `wl_data_device.leave` and then, in the same handler, **removed the drag
offer from Firefox's object map** (`Client::destroy_data_offer` → `Client::delete_id`).

The offer has a server-allocated id (`0xff000000`, `MIN_SERVER_ID` in
`src/clients.rs:543`). For server ids tema correctly does **not** send
`wl_display.delete_id`, so Firefox never learns the object is gone. Firefox had
not processed `leave` yet and kept sending `set_actions` / `accept` on the
offer. tema answered with `wl_display.error` "invalid object id" (the
`MsgReceived` branch in `src/clients.rs`, around line 3271), which is fatal.

**Rule:** a server-created object stays in the client's map until the client
sends its destructor request (`wl_data_offer.destroy`). `leave` only means the
drag is no longer over that client. Requests already in flight stay valid and
must be accepted and ignored.

## What jay and Hyprland do (reference)

- **jay** (`~/github/jay/src/ifs/ipc.rs`, `src/ifs/ipc/wl_data_source.rs`):
  `dnd_surface_leave` sends `leave`, then `WlDataSource::on_leave` →
  `cancel_offers` → `cancel_offer`, which takes the source off the offer and
  clears bookkeeping. The Wayland object is removed only in the offer's
  `Destroy` handler (`remove_obj`). Requests on an offer with no source are no-ops.
- **Hyprland** (`~/github/Hyprland/src/protocols/core/DataDevice.cpp`):
  `sendLeave()` only sends the event. `CWLDataOfferResource` lives until the
  client destroys it. `accept`/`receive` on an offer with no source or with
  `m_dead` set log "Possible bug" and return.

tema already does this for **selection** offers:
`WlDataOffer::make_selection_offer_inert` (`src/wayland_objects/wl_data_offer.rs:67`).
This plan does the same for **drag** offers.

## Decisions already made

- Scope: only the drag `wl_data_offer` paths. Do **not** touch primary
  selection, wlr/ext data-control, or other protocols.
- Requests on a detached drag offer are ignored, with a `log::debug!` line.
- Add a generic `log::warn!` (never a panic) when a server-allocated id is
  removed by anything other than that object's own request.
- Each phase ends with `cargo test` and `cargo clippy --all-targets` passing
  (no new warnings), then **one commit on `wip`**. Commit style: short
  imperative subject, then a wrapped body explaining why (see `git log`). End
  the message with the project's usual `Co-Authored-By` trailer.

## Code map (read these before starting)

| What | Where |
|---|---|
| Server id range, `delete_id` | `src/clients.rs:543`, `src/clients.rs:1163` |
| `Client::destroy_data_offer` (bookkeeping + `delete_id`) | `src/clients.rs:1512` |
| Drag enter (destroys previous offer) | `src/clients.rs:1784` `handle_data_device_drag_enter` |
| Drag leave (destroys offer) — **the crash** | `src/clients.rs:1858` `handle_data_device_drag_leave` |
| Device release (destroys drag offer) | `src/wayland_objects/wl_data_device.rs:142` `Release` |
| Offer struct, `before_destroy`, request handlers | `src/wayland_objects/wl_data_offer.rs` |
| Active drag negotiation (`offer_ids`) | `src/seat.rs:826-1000`, `DragNegotiationState` in `src/state.rs` |
| Source → offers registry | `State::register/unregister/take_data_offers_for_source`, `src/state.rs:3707` |
| Source destroy clears offers' source | `src/wayland_objects/wl_data_source.rs:200` |
| Request dispatch + "invalid object id" | `src/clients.rs` `MsgReceived` (~3271) |
| `ClientDispatcher::requester_object_id` | `src/clients.rs:2857`, test setter at `:2892` |
| Existing offer tests and helpers (`destroy_request`, `accept_request`, `set_actions_request`, `fake_offer`) | bottom of `src/wayland_objects/wl_data_offer.rs` |
| Existing device tests (`release_request`, `register_data_device`) | bottom of `src/wayland_objects/wl_data_device.rs` |

Useful facts from the current code:

- `accept`, `receive`, `set_actions` and `finish` already return early when
  `!self.is_active_drag_offer(...)`. `receive` drops the fd in that case. A
  detached offer is never in `negotiation.offer_ids`, so these handlers are
  already no-ops for it. Phases 2–4 only have to stop deleting the object.
- `before_destroy` can **cancel or finish the drag** when the last offer goes
  away. That side effect must still happen exactly once, at detach time, so
  drag behaviour does not change. It must not run a second time when the
  client's `destroy` comes in later.
- `unregister_active_drag_offer` returns `false` when the drag target is
  another client or the drag is already cleared. That's why leave doesn't
  cancel the drag today. Don't change this.
- `finish_active_drag` and `cancel_active_drag` (`src/seat.rs:1987`, `:2005`)
  clear the drag **before** dispatching `DataDeviceDragLeave`. So after a
  successful drop + `finish`, the leave handler also hits the offer. Today that
  deletes it too. This is the same race (Firefox's later `destroy` would hit a
  missing id), and these phases fix it as well.

---

## Phase 1 — Add `WlDataOffer` detach state and `Client::detach_drag_offer`

Goal: a helper that does all of today's drag-offer bookkeeping **without**
removing the Wayland object. Nothing calls it yet.

1. In `src/wayland_objects/wl_data_offer.rs`, add a field `detached: bool` to
   `WlDataOffer` (init `false` in `new` and `from_selection`). Add
   `pub(crate) fn is_detached(&self) -> bool`.
2. In `src/clients.rs`, next to `destroy_data_offer`, add:

   ```rust
   /// Detach a drag offer from the drag and its source without removing the
   /// Wayland object. Offers have server-allocated ids, so the client is never
   /// told about a removal (no `delete_id`); requests it already sent, or sends
   /// before it handles `leave`, must still find the object. The object is
   /// removed when the client sends `wl_data_offer.destroy`.
   pub(crate) fn detach_drag_offer(
       &mut self,
       state: &mut State,
       dispatcher: &mut ClientDispatcher,
       offer: Resolved<WlDataOfferId>,
   )
   ```

   Body: the same as `destroy_data_offer` up to the `delete_id` call. Guard
   `offer.client_id() != self.id` and `!offer.exists(state)`. Then
   `try_grab` the offer. If it is already `detached`, return. Otherwise
   unregister it from its source (`state.unregister_data_offer_for_source`),
   call `before_destroy(...)`, then `clear_source()` and set `detached = true`.
   Do **not** call `delete_id`. Add a small setter (e.g.
   `pub(crate) fn mark_detached(&mut self)` that sets `detached = true` and
   clears the source) instead of making fields public.
3. In the `Destroy` request handler of `WlDataOffer::on`, skip
   `before_destroy` when `self.detached` is true (its drag side effects already
   ran at detach). Keep the `client.delete_id(...)` call unchanged.
4. Tests (in the `wl_data_offer.rs` test module, reuse the setup style of
   `destroying_one_sibling_drag_offer_keeps_shared_drag_alive`):
   - `detach_drag_offer_keeps_object_and_clears_source`: insert a drag offer
     with a source, register it in an active drag, call `detach_drag_offer`.
     Assert `target.contains_object(offer_id, &state)` is still true, the offer
     is `is_detached()`, `source()` is `None`, and the offer is no longer in
     `active_drag().negotiation.offer_ids`.
   - `detach_drag_offer_twice_runs_side_effects_once`: drag in
     `DragPhase::Dragging` with this offer as its only offer. Detach once
     (expect `Cancelled` queued for the source, as `before_destroy` does today),
     then detach again and check no second `Cancelled` is queued (count the
     matching actions).
   - `destroy_after_detach_removes_object_without_side_effects`: detach, then
     send `destroy_request(offer_id)` through `offer.on(...)`. Assert the object
     is gone from the client map and no new source event was queued.

Commit: "Add a detach path for drag data offers".

## Phase 2 — Stop deleting the offer on `wl_data_device.leave` (the crash)

1. In `handle_data_device_drag_leave` (`src/clients.rs:1858`), replace
   `self.destroy_data_offer(state, dispatcher, previous_offer)` with
   `self.detach_drag_offer(state, dispatcher, previous_offer)`. Keep the order
   as it is: `send_leave` first, then `take_drag_offer`, then detach.
2. Tests (in the `clients.rs` test module, or a new `#[cfg(test)]` module next
   to the handler; `handle_data_device_drag_leave` is private to `Client`, so
   the test must live in `clients.rs`). Build a client with a `WlDataDevice`
   registered via `state.seat.register_data_device(...)` (see the
   `wl_data_device.rs` tests around lines 456/532 for setup) and a drag offer
   created with a **server-range id** (`WlDataOfferId::from(0xff00_0000)`) set
   as the device's drag offer (`set_drag_offer`).
   - `drag_leave_keeps_offer_alive_for_in_flight_requests`: call the leave
     handler. Assert the offer is still in the client map and `is_detached()`.
     Then send `set_actions_request` and `accept_request` on it (helpers in
     `wl_data_offer.rs` tests; make them `pub(crate)` inside `#[cfg(test)]` if
     needed). Assert the client is **not** disconnected (no
     `protocol_violation_disconnect` / no `wl_display.error` queued; look at how
     existing tests check for a protocol error, e.g. the
     `set_actions_rejects_preferred_action_outside_destination_mask` test).
   - `drag_leave_then_client_destroy_removes_offer`: leave, then
     `destroy_request` on the offer. Assert it is removed.
   - Regression for the drop path: an active drag in `DropSent`, client sends
     `finish` (drag ends, `finish_active_drag` queues `DataDeviceDragLeave`),
     run the leave handler, then `destroy`. No protocol error at any step.

Commit: "Keep drag offers alive after wl_data_device.leave", with the Firefox
crash as the reason in the body.

## Phase 3 — Stop deleting the previous offer on `enter`

1. In `handle_data_device_drag_enter` (`src/clients.rs:1784`), replace the
   `destroy_data_offer(previous_offer)` call with `detach_drag_offer`. (This
   path runs when a new `enter` arrives without a `leave` having taken the
   offer, e.g. moving between two surfaces of the same client.)
2. Test `drag_enter_detaches_previous_offer_instead_of_deleting_it`: device
   with an existing drag offer, call the enter handler with a new source.
   Assert the old offer still exists and is detached, the new offer is created
   and set on the device, and requests on the old one are ignored without a
   protocol error.

Commit: "Detach the previous drag offer on enter instead of deleting it".

## Phase 4 — Stop deleting the drag offer on `wl_data_device.release`

1. In the `Release` arm of `src/wayland_objects/wl_data_device.rs` (~line 151),
   replace `client.destroy_data_offer(state, dispatcher, offer)` with
   `client.detach_drag_offer(state, dispatcher, offer)`. The device itself is
   client-allocated and is still removed with `delete_id`; only the offer
   changes.
2. `grep -rn destroy_data_offer src`. If nothing calls it anymore, delete
   `Client::destroy_data_offer`. If something still does, leave it and note
   the caller in the commit body.
3. Test `release_keeps_drag_offer_until_client_destroys_it` in
   `wl_data_device.rs` tests, using the existing `release_request` helper:
   after release, the device is gone, the offer still exists and is detached,
   and a later `destroy` on the offer removes it.

Commit: "Keep the drag offer alive when its data device is released".

## Phase 5 — Debug log for requests on detached drag offers

In `WlDataOffer::on` (`src/wayland_objects/wl_data_offer.rs`), at each early
return taken because the offer is not the active drag offer (`accept`,
`receive`, `finish`, `set_actions`), add a `log::debug!` before returning,
e.g.:

```rust
log::debug!(
    "ignoring wl_data_offer.set_actions on inactive drag offer {:?} (client {:?}, detached: {})",
    self.id, client.client_id(), self.detached,
);
```

- Keep the existing behaviour (no error, `receive` still drops the fd).
- Factor the message into a small helper (`fn log_ignored(&self, client: &Client, request: &str)`)
  so the four sites stay one line each.
- Don't add logs on the selection-offer paths.
- No new test needed beyond making sure the existing ones pass. Optionally
  assert in one Phase 2 test that the request returns `Ok(())`.

Commit: "Log requests ignored on inactive drag offers".

## Phase 6 — Warn when a server-allocated id is removed server-side

Goal: catch this bug class in the logs from now on. Warn only, never panic.

1. In `Client::delete_id` (`src/clients.rs:1163`), before removing, add:

   ```rust
   if u32::from(id) >= MIN_SERVER_ID && dispatcher.requester_object_id() != Some(id) {
       log::warn!(
           "removing server-allocated object {id:?} of client {:?} outside its own request; \
            the client still holds it and its next request on it will be a fatal error",
           self.id,
       );
   }
   ```

   The rule: a server-allocated id may only be removed while the request being
   handled targets that same object (its destructor). `requester_object_id` is
   set in the `MsgReceived` branch for the whole request, post-actions
   included.
2. Add a getter on `ClientDispatcher`:
   `pub(crate) fn requester_object_id(&self) -> Option<WaylandId>` (the field
   is private today, `src/clients.rs:2863`).
3. Tests that call `offer.on(destroy_request(...))` directly without setting
   the requester will now log this warning. That's harmless, but update the
   drag-offer destroy tests from Phases 1–4 to call
   `client_dispatcher.set_requester_object_id_for_tests(offer_id.into())`
   first so they match real dispatch.
4. Tests in `clients.rs`:
   - `delete_id_of_server_id_during_its_own_request_does_not_warn`, and
   - `delete_id_of_server_id_outside_its_request_warns`.
   If the crate has no log-capture helper (`grep -rn "testing_logger\|log_capture" src`),
   pull the condition out into a pure function
   (`fn is_server_side_removal_of_server_id(id, requester) -> bool`) and test
   that instead. Don't add a dependency for this.
5. Run the compositor once (`cargo run` in a nested session, or the user's usual
   setup) and do a few drags/copies. Note any new warnings in the commit body.
   Those point to other protocols with the same bug, which are out of scope for
   now.

Commit: "Warn when a server-allocated object is removed behind the client's back".

## Phase 7 — Manual verification (user)

1. Run tema with this branch and `RUST_LOG=debug`.
2. In Firefox, drag a tab over another window (Alacritty) and back, several
   times and quickly. Then drop it outside Firefox and inside Firefox.
3. Check that Firefox no longer crashes and tema logs no
   "unknown Wayland object id … (request opcode 4/0)". Expect Phase 5 debug lines
   ("ignoring … on inactive drag offer") when the pointer leaves mid-negotiation,
   and no Phase 6 warnings for `wl_data_offer`.
4. Also check a normal file drag (file manager → Firefox) still drops correctly
   (exercises `DropSent` → `finish` → leave → destroy).

---

# Follow-up phases from the removal audit

The audit (every caller of `Client::delete_id` and `Client::remove_wayland_object`
outside tests) found two more problems. They are **outside the drag-offer scope**
in "Decisions already made". The user added them on purpose. Everything else in
"Decisions already made" (commit per phase, tests + clippy, warn-only) still
applies.

Line numbers below refer to the `xdg-protos` worktree (`~/travaux/xdg-protos`,
at `e57f88a` plus the Phase 6 change). Re-check them with `grep` before editing.

## Phase 8 — `ext_workspace_manager_v1.stop` must not delete the handles

### The bug

`ExtWorkspaceManagerV1::stop` (`src/wayland_objects/ext_workspace_manager_v1.rs:269`)
sends `finished`, then calls `client.delete_id` on **every**
`ext_workspace_group_handle_v1` and `ext_workspace_handle_v1` in
`self.group_handles` / `self.workspace_handles`, then on the manager itself.

- Deleting the **manager** is correct: `finished` is `type="destructor"` and the
  spec says "The server will destroy the object immediately after sending this
  request". Its id is client-allocated, so `delete_id` reaches the client.
- Deleting the **handles** is the Firefox bug again. Handle ids are
  server-allocated (created with `new_id` events), so the client never gets
  `delete_id` and still owns its proxies. Both interfaces have their own
  `destroy` request. The spec only ever makes them inert ("Any requests will be
  ignored except the destroy request"). A client that cleans up after `finished`
  (Waybar's workspaces module on reload/exit) sends `destroy` on each handle and
  gets the fatal "invalid object id".
- The Phase 6 warning fires on this path (the requester is the manager, not the
  handle), which is a quick way to reproduce it.

Spec reference: `~/github/wayland-explorer/protocols/wayland/staging/ext-workspace/ext-workspace-v1.xml`
(lines ~106–122 for `finished`/`stop`, ~199 and ~362 for `removed`).

### Steps

1. In `stop`, stop deleting the handles. New body:
   - Send `ext_workspace_manager_v1::Event::Finished` (unchanged).
   - Clear `self.group_handles` and `self.workspace_handles` (they only map
     logical ids to handle resources; clearing them makes sure no later code
     path through this manager touches the handles).
   - `client.delete_id(...)` on `self.id` only (unchanged).
   Update the doc comment on `stop` to say the handles stay alive until the
   client destroys them, and why (server-allocated ids, no `delete_id`).
2. Check that each handle request is a no-op once its manager is gone. Handles
   keep `manager: Resolved<ExtWorkspaceManagerV1Id>`. `ObjectId` carries a
   generation (`src/indexmap.rs`), so `try_grab` / `try_ref_mut` return `None`
   after the manager is removed, even if the slot is reused.
   - `ext_workspace_group_handle_v1.rs` (~line 160): `CreateWorkspace` already
     returns when `try_grab` fails. `Destroy` already skips
     `release_group_handle` and still calls `delete_id` on itself. OK.
   - `ext_workspace_handle_v1.rs` (~line 145): `Destroy` is fine. Read **every**
     other arm (`Activate`, `Deactivate`, `Assign`, `Remove`, …) and make sure
     each one returns early when the manager is gone without raising a protocol
     error. Fix any arm that does not.
   - Make sure nothing outside the manager walks handle objects
     (`grep -rn "ExtWorkspaceHandleV1\b\|ExtWorkspaceGroupHandleV1\b" src`; at
     audit time only the three ext_workspace files and `protocol_generated.rs` use them).
3. Tests (new `#[cfg(test)] mod tests` in `ext_workspace_manager_v1.rs`; there
   are none today; borrow fixture style from other `wayland_objects` tests,
   e.g. `ext_idle_notifier_v1.rs`, and use
   `client_dispatcher.set_requester_object_id_for_tests(manager_id.into())`
   before sending `stop`, as real dispatch would):
   - `stop_keeps_handles_until_client_destroys_them`: manager with one group
     handle and one workspace handle using **server-range ids**. Send `stop`.
     Assert `finished` was queued, the manager is gone from the client map, and
     both handles are still in the client map (`client.contains_object`).
   - `handle_requests_after_stop_are_ignored`: after `stop`, send `activate` on
     the workspace handle and `create_workspace` on the group handle. Assert no
     protocol error is queued and the client stays connected.
   - `handle_destroy_after_stop_removes_it`: after `stop`, send `destroy` on each
     handle (with the requester set to that handle). Assert each is removed.

Commit: "Keep ext-workspace handles alive after the manager stops".

## Phase 9 — `wl_buffer.destroy`: send `delete_id` and free the buffer

### What the code does today (confirmed)

`WlBuffer::on` → `Destroy` (`src/wayland_objects/wl_buffer.rs:492`):

```rust
self.destroyed = true;
client.remove_wayland_object(self.id);
```

- `remove_wayland_object` (`src/clients.rs:1117`) only removes the client-map
  entry. **No `wl_display.delete_id` is ever sent** for a buffer: the only
  sender of `DeleteId` is `Client::delete_id` (`src/clients.rs:1196`).
  libwayland-client keeps a destroyed client-allocated proxy as a zombie until
  `delete_id` arrives, so every destroyed buffer permanently uses up one client
  id slot.
- **The `WlBuffer` object is never removed from `state.objects`.** Objects only
  leave `state.objects` through `State::remove_object`, which is called from
  `Client::delete_id`, from client disconnect (which only walks the client map,
  where the buffer no longer is) and from XWM code. Nothing else checks
  `is_destroyed()` to free buffers (`grep -rn "is_destroyed()" src` finds only
  tests). So every destroyed buffer leaks:
  - `BufferBacking::Dmabuf { dmabuf: DmaBuf }`: `DmaBufPlane.fd: OwnedFd`
    (`src/dmabuf.rs:21`), i.e. **open dma-buf fds** (one per plane);
  - `BufferBacking::Shm { mem: Rc<SharedMemory> }`: keeps the **pool mmap**
    alive after the pool and buffer are destroyed;
  - the object slot itself, even after the client disconnects.
  Clients that reallocate buffers on every resize (most GTK/Qt/EGL apps) leak
  continuously.

Why the object can't simply be removed at `destroy` time: the renderer reads the
buffer every frame through `Resolved<WlBufferId>` (`src/drm.rs:7388`
`render_state.buffer.try_ref(state)`, `wl_surface.rs:1891/1941/1984/2800`).
A client may destroy a buffer that is still attached/on screen. The compositor
must keep showing it until the surface gets a new buffer. So the protocol id must
be released at `destroy`, but the object must be freed only when no surface
uses it anymore.

### A trap to fix first: `ClientAction::ReleaseBuffer` uses a bare Wayland id

`DeferredRelease::resolve` (`src/sync.rs:233`) dispatches
`ClientAction::ReleaseBuffer { buffer_id: buffer.wayland_id() }`, and the
handler (`src/clients.rs:3163`) looks it up with
`self.contains_object(buffer_id)` + `ref_object_mut(buffer_id)`. This is only
safe today **because ids are never recycled**. Once Phase 9 sends `delete_id`,
the client may reuse the id for any other object. A stale release would then
send `wl_buffer.release` to the wrong buffer, or panic in
`ref_object_mut` (`downcast_mut().unwrap()`) if the id now belongs to a different
interface.

### Steps

1. **Make buffer releases target the object, not the id.**
   - Change `ClientAction::ReleaseBuffer { buffer_id: WlBufferId }`
     (`src/clients.rs:679`) to carry `buffer: Resolved<WlBufferId>`.
   - In the handler, use `buffer.try_ref_mut(state)` (generation-checked), and
     send `release` only when the object exists **and** `!is_destroyed()`
     (reuse `plain_release_target`). Don't go through the client map at all.
   - Update the dispatch site in `src/sync.rs:239`.
   - `resolve_unused_candidate_immediately` (`src/sync.rs:415`) already goes
     through `try_ref_mut` + `plain_release_target`. Leave it.
   - Test: a `DeferredRelease` for buffer A is resolved after A was destroyed and
     its id reused by a new buffer B. No `release` event is queued for B.
2. **Release the protocol id at `destroy`.**
   - Add `Client::release_client_id(&mut self, dispatcher, id: WaylandId)` in
     `src/clients.rs` next to `delete_id`: remove the client-map entry and send
     `wl_display.delete_id`, **without** `state.remove_object`.
     `debug_assert!(u32::from(id) < MIN_SERVER_ID)` (wl_buffer ids are always
     client-allocated), and say in the doc comment that the caller is in charge
     of freeing the object later.
   - `WlBuffer` `Destroy`: `self.destroyed = true;` then
     `client.release_client_id(dispatcher, self.id.into())`, then register the
     buffer for freeing (step 3). `remove_wayland_object` may then have no
     callers: delete it if so.
3. **Free destroyed buffers once nothing uses them.**
   - Add to `State` (`src/state.rs`, next to `data_offers_by_source`):
     `pub destroyed_buffers: Vec<Resolved<WlBufferId>>`.
   - Add `pub(crate) fn buffer_in_use(state: &State, buffer: Resolved<WlBufferId>) -> bool`
     (in `wl_surface.rs` or a small `buffer_lifetime` helper module). A buffer is
     in use while a `WlSurface` of the **same client** (`buffer.client_id()`;
     only the owner can attach it) references it in any of:
     `pending.buffer`, `cached_commit` payload buffer, `blocked.buffer_object_id`,
     `on_screen.buffer_object_id` (see the structs around
     `wl_surface.rs:275/315/350/414`). Iterate that client's surfaces the same
     way `refresh_workspace_protocols` iterates managers
     (`iter_resolved_of::<WlSurfaceId>`), or keep a per-client index if that's
     simpler with the borrow rules.
   - Add `pub(crate) fn free_unused_destroyed_buffers(state: &mut State)`: for each
     entry in `destroyed_buffers`, drop it from the list if the object is already
     gone, call `state.remove_object(buffer.object_id())` and drop it from the list
     if `!buffer_in_use`, otherwise keep it.
   - Call it at these points (and nowhere hot):
     a. right after `WlBuffer` `Destroy` registers itself (the common case: the
        client destroys a buffer that was already released → freed immediately);
     b. after a `wl_surface.commit` is applied, i.e. wherever the previous
        on-screen buffer becomes a `RetiredBufferCandidate` (`src/sync.rs:93`);
     c. after a `wl_surface` is destroyed (`WlSurface::delete_self`,
        `wl_surface.rs:3410`);
     d. on client disconnect (`src/clients.rs:~3380`): after the client's
        objects are removed, `state.remove_object` every entry of
        `destroyed_buffers` whose `client_id()` is the disconnecting client and
        drop those entries.
   - Before relying on (a)–(c), check the other holders of
     `Resolved<WlBufferId>` (`grep -rn "Resolved<WlBufferId>" src`): `capture.rs`
     (86, 101, 692, 1626), `drm.rs` (266, 344, 7502), `sync.rs` (93, 100),
     `ext_image_copy_capture_frame_v1.rs:20`, `zwlr_screencopy_frame_v1.rs:24`.
     For each, confirm it reads the buffer through `try_ref`/`try_ref_mut` and
     handles `None` (most do; `ext_image_copy_capture_frame_v1.rs:121/204`,
     `zwlr_screencopy_frame_v1.rs:181` and `xdg_toplevel_icon_v1.rs:115` use
     `rref`. Either prove those can't see a freed buffer or switch them to
     `try_ref` with the protocol's "failed" path). Also check the DRM
     direct-scanout path: if a scanned-out framebuffer needs the dma-buf fds to
     stay open until the next page flip, either add that to `buffer_in_use` or
     confirm the framebuffer holds its own reference. Write the conclusion for
     each holder in the commit body.
4. **Tests** (`wl_buffer.rs` and/or `wl_surface.rs` test modules; count objects
   with `state.objects` before/after):
   - `destroying_an_unattached_buffer_sends_delete_id_and_frees_it`: create a
     buffer, `destroy` it. Assert a `wl_display.delete_id` with that id is queued
     and the object is gone from `state.objects`.
   - `destroying_an_on_screen_buffer_keeps_it_until_replaced`: attach + commit
     buffer A, destroy A. Assert `delete_id` was sent, A is still in
     `state.objects`, and the surface still renders it (`try_ref` works). Attach +
     commit buffer B. Assert A is now freed.
   - `destroying_a_surface_frees_its_destroyed_buffer`: same, but destroy the
     surface instead of committing B.
   - `client_disconnect_frees_destroyed_buffers`: destroyed-but-on-screen buffer,
     then disconnect. Assert `destroyed_buffers` is empty and the object is gone.
   - `reused_buffer_id_gets_its_own_release` (from step 1).
5. Manual check: run tema, resize a GTK app (e.g. `gnome-calculator`) and a
   foot/Alacritty window for ~30 s, and compare `ls /proc/$(pgrep -x tema)/fd | wc -l`
   before and after. It should stay flat instead of growing.

Commit (one per step if you prefer, but at least): "Release wl_buffer ids on
destroy and free buffers once unused".

---

## Phase 10 — Shared buffer content: free `wl_buffer` at `destroy` (replaces Phase 9's sweep)

### Why

Phase 9 (`3393c7f`) fixed the leak, but the `WlBuffer` object stays in
`state.objects` after `destroy`, and the code has to work out when nobody uses
it anymore: `State::destroyed_buffers`, `free_unused_destroyed_buffers`,
`drop_destroyed_buffers`, `Client::buffer_in_use`, `WlSurface::references_buffer`,
the `FreeDestroyedBuffers` post-action queued from six places in `wl_surface.rs`,
and `Client::release_client_id`, which sends `delete_id` without removing the object.
Every new place that keeps a buffer has to remember to take part.

jay and Hyprland don't need any of this, because they **separate the protocol
object from the pixels and let ownership decide when the pixels die**:

- jay: `WlBuffer::destroy` → `client.remove_obj(self)` (removes the object and sends
  `delete_id`) + `destroyed = true`. Surfaces hold `AttachedBuffer { buf: Rc<WlBuffer> }`
  (`~/github/jay/src/ifs/wl_buffer.rs:80-91`, `wl_surface.rs:244/557`), so the
  storage lives until the last surface lets go.
- Hyprland: `wl_buffer.destroy` emits `events.destroy`, the protocol drops its
  owning pointer, libwayland sends `delete_id`. Surfaces hold `CHLBufferReference`
  (refcounted `SP<IHLBuffer>`, `src/protocols/types/Buffer.cpp`).

tema can't hold the `WlBuffer` itself in an `Rc` (objects live in
`state.objects` and are referenced by generation-checked `Resolved` handles). So
the pixels move out of the object into an `Rc<BufferContent>`:

- `WlBuffer` = protocol object: its id plus `content: Rc<BufferContent>`.
  `destroy` is a plain `client.delete_id(...)`, like every other object.
- Anything that **shows** a buffer (surface state, render snapshots) holds an
  `AttachedBuffer { object: Resolved<WlBufferId>, content: Rc<BufferContent> }`.
  `object` is used for identity and for `wl_buffer.release`. Because `Resolved`
  is generation-checked, it goes stale by itself when the client destroys the
  buffer, so no release goes to a destroyed or reused id. `content` keeps the
  pixels alive for exactly as long as something shows them.
- Anything that **writes into** a client buffer (screencopy, ext-image-copy
  destinations) keeps only `Resolved<WlBufferId>`. If the client destroys its
  destination, the capture fails, which the spec allows. Phase 9 already moved
  these to `try_ref` + fail.

Freeing happens through `Drop`: `DmaBufPlane.fd: OwnedFd` closes, and the SHM
`Rc<SharedMemory>` unmaps once the pool is also gone. No list, no sweep, no
hooks, and client disconnect needs no special code.

Line numbers refer to `~/travaux/xdg-protos` at `3393c7f`. Re-check with `grep`.
Each sub-phase compiles, passes `cargo test` + `cargo clippy --all-targets`, and is
one commit.

### Phase 10a — Extract `BufferContent` (pure refactor, no behaviour change)

1. New file `src/buffer_content.rs` (add `mod buffer_content;` in `src/main.rs`
   / `lib.rs`, wherever the other top-level modules are declared):

   ```rust
   /// Pixels behind a `wl_buffer`, shared by the protocol object and every
   /// surface state or render snapshot that shows it. Dropped, and its dma-buf
   /// fds or SHM mapping released, when the last holder goes away; the
   /// `wl_buffer` id itself may be long gone by then.
   #[derive(Debug)]
   pub struct BufferContent {
       backing: BufferBacking,
       /// `create_immed` import failure: the buffer exists, its pixels are unusable.
       import_rejected: bool,
   }
   ```

   - Move `enum BufferBacking` and every **read-only pixel/geometry method** from
     `WlBuffer` (`src/wayland_objects/wl_buffer.rs`) to `BufferContent`:
     `dimensions`, `width`, `height`, `format`, `dmabuf`, `y_inverted`,
     `supports_explicit_sync`, `base_tex_transform`, `import_rejected`, the SHM
     sampling/cursor helpers (`shm_cursor_argb8888`, …), `begin_capture_write`,
     `copy_shm_square_argb`, and their private helpers. Move the related types
     (`ShmSample`, `CursorShmBuffer`, `CaptureShmWrite`, error enums) with them
     if they only serve these methods.
   - `BufferContent` is **immutable after construction**. `import_rejected`
     becomes a constructor argument: in `zwp_linux_buffer_params_v1.rs:~289`
     `rejected` is computed before the buffer is built, so pass it in
     `NewDmabufWlBufferParams { …, import_rejected: rejected }` and delete
     `mark_import_rejected` (its only caller is line ~298).
   - Constructors: `BufferContent::new_shm(...)` / `new_dmabuf(...)` take what
     `WlBuffer::new` / `new_dmabuf` take today, minus `id` and `owner_client_id`.
2. `WlBuffer` becomes:

   ```rust
   pub struct WlBuffer {
       id: WlBufferId,
       owner_client_id: ClientId,   // removed in 10c if unused
       destroyed: bool,             // removed in 10c
       content: Rc<BufferContent>,
   }
   ```

   with `pub fn content(&self) -> &Rc<BufferContent>`. Keep `WlBuffer::new` /
   `new_dmabuf` signatures (they build the content internally) so callers don't
   change in this step.
3. Update every caller of a moved method to go through `.content()`. Find them with
   `cargo check` after the move. Expected sites: `drm.rs` (`import_client_texture`
   at ~6958, `collect_render_items` ~7051–7100, cursor plane ~7388, closing
   snapshot ~7952), `capture.rs` (~526, ~593, ~1005, ~1293, ~1356, ~1871),
   `wl_surface.rs` (~1891, ~1941, ~1984, ~2800), `ext_image_copy_capture_frame_v1.rs`,
   `zwlr_screencopy_frame_v1.rs`, `xdg_toplevel_icon_v1.rs:~115`, `sync.rs`,
   and tests in `zwp_linux_buffer_params_v1.rs:~508/~747`.
4. Change `import_client_texture(drm, buffer: &WlBuffer)` to take
   `&BufferContent`. Where the renderer only needed `grab`/`downcast_mut`
   to read pixels (`drm.rs:~7061`, `~7952`), use a shared reference. Nothing in
   `BufferContent` needs `&mut`.
5. Tests: existing tests must pass unchanged apart from mechanical `.content()`
   edits.

Commit: "Move wl_buffer pixels into a shared BufferContent".

### Phase 10b — Surfaces and render snapshots hold `AttachedBuffer`

1. In `src/buffer_content.rs`:

   ```rust
   /// A buffer as a surface uses it: `object` names the wl_buffer (identity,
   /// release events) and goes stale when the client destroys it; `content`
   /// keeps the pixels alive for as long as this attachment exists.
   #[derive(Clone, Debug)]
   pub struct AttachedBuffer {
       pub object: Resolved<WlBufferId>,
       pub content: Rc<BufferContent>,
   }
   ```

   Implement `PartialEq`/`Eq` by comparing `object` only (two attachments of the
   same wl_buffer are the same buffer). Add
   `AttachedBuffer::resolve(state, object) -> Option<Self>`, which clones the `Rc`
   from the live `WlBuffer`.
2. Replace `Resolved<WlBufferId>` with `AttachedBuffer` in surface state
   (`src/wayland_objects/wl_surface.rs`):
   - `pending.buffer: Option<Option<AttachedBuffer>>` (struct ~275) and the
     cached payload field (~315),
   - `OnScreen.buffer_object_id` → `buffer: Option<AttachedBuffer>` (~350),
   - `SurfaceRenderState.buffer: AttachedBuffer` (~399),
   - `BlockedSurfaceState.buffer_object_id` → `buffer: AttachedBuffer` (~414),
   - function parameters at ~1883, ~1936, ~1980, ~2041.
   Rename the `buffer_object_id` fields while you're there (62 uses).
   - `wl_surface.attach` (~1425): resolve the id once, build the
     `AttachedBuffer` there, and store it in `pending.buffer`.
   - Every reader that did `buffer_object_id.try_ref(state)` to get pixels now uses
     `attached.content` directly, with no `Option` (~1891, ~1941, ~1984, ~2800).
     Where the `None` branch existed only for "buffer object gone", delete it.
     The one at ~2800 builds a message from
     `state.objects.contains(...)`: keep the behaviour it guards (explicit-sync
     validation on the *pending* buffer), but read from `content`.
3. Renderer and capture readers of **shown** buffers use `content`:
   - `drm.rs` `collect_render_items` (~7050–7065): drop the
     `objects.contains` / `try_ref_object` / `grab` / `downcast_mut` dance and the
     "buffer object … missing (destroyed?)" warning; use
     `surface_state.buffer.content`.
   - `drm.rs` cursor plane (~7388) and `capture.rs` cursor snapshot (~1005):
     `render_state.buffer.content.shm_cursor_argb8888()`.
   - `drm.rs` closing snapshot (~7952): `surface.buffer.content`.
   - Keys stay identity-only: `SceneItemContentKey::Buffer` (~266),
     `CursorSurfaceContentKey.buffer` (~344) and `drm.rs:~7416` keep a
     `Resolved<WlBufferId>` (`attached.object`). These types are `Copy`, so don't
     put an `Rc` in them.
4. Release bookkeeping stays on the id handle: `RetiredBufferCandidate.buffer`,
   `DeferredRelease.buffer` (`sync.rs:93/100`) stay `Resolved<WlBufferId>`
   (take `attached.object`). They never read pixels.
5. **Do not touch** destination buffers: `capture.rs:86/101/692/1626`,
   `ext_image_copy_capture_frame_v1.rs:20`, `zwlr_screencopy_frame_v1.rs:24` keep
   `Resolved<WlBufferId>` and read `try_ref(state)?.content()`.
6. Behaviour is still the same as after Phase 9 (the sweep is still there).
   All tests pass.

Commit: "Keep shown buffers alive through AttachedBuffer".

### Phase 10c — `wl_buffer.destroy` is a plain `delete_id`; remove the Phase 9 sweep

1. `WlBuffer::on` → `Destroy` (`wl_buffer.rs:~492`): replace the whole body with
   `client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());`
   and a one-line comment: surfaces that still show it hold the `BufferContent`.
2. Delete the Phase 9 machinery:
   - `FreeDestroyedBuffers` (`wl_buffer.rs`) and
     `WlSurface::queue_destroyed_buffer_free` plus its six call sites
     (`wl_surface.rs:~1542, ~2319, ~2539, ~3122, ~3337, ~3476`),
   - `WlSurface::references_buffer`,
   - `Client::buffer_in_use`, `Client::release_client_id` (check it has no other
     caller first),
   - `State::destroyed_buffers` (field + init), `free_unused_destroyed_buffers`,
     `drop_destroyed_buffers` and its call in client disconnect (`clients.rs:~3427`).
3. Remove the `destroyed` concept:
   - `WlBuffer.destroyed`, `mark_destroyed`, `is_destroyed`. A destroyed buffer
     is simply gone from `state.objects`.
   - `ClientAction::ReleaseBuffer` handler (`clients.rs:~3188`): keep
     `buffer: Resolved<WlBufferId>` and `try_ref_mut`. Drop the
     `is_destroyed()` check (a stale handle already returns `None`).
   - `plain_release_target` / `PlainRelease` (`wl_buffer.rs:~224`, `sync.rs:106`):
     they only filtered destroyed buffers. Replace `DeferredRelease.plain_release`
     with `buffer.exists(state)` at construction time, or drop the field and let the
     `ReleaseBuffer` handler's `try_ref_mut` decide. Pick whichever leaves
     `sync.rs` simpler, and keep `resolve_unused_candidate_immediately`
     (`sync.rs:~415`) consistent with it.
   - `owner_client_id` on `WlBuffer`: remove it if nothing reads it anymore.
   - Error variants that existed only for destroyed buffers
     (`CaptureBufferError::Destroyed`, `IconBufferError::Destroyed`): remove them
     and their match arms.
   - Tests that called `mark_destroyed()` (`capture.rs:~4925`,
     `xdg_toplevel_icon_manager_v1.rs:~602`): make them really destroy the buffer
     (remove the object, e.g. send `destroy` or `state.remove_object`) and keep
     what they assert.
4. Rewrite the Phase 9 tests in `wl_surface.rs` (`BufferLifetime`, ~7305) to match
   the new model. Track freeing with `Rc::downgrade(&content)` and assert
   `upgrade().is_none()`:
   - `destroying_an_unattached_buffer_sends_delete_id_and_frees_it`: object gone,
     `delete_id` sent, content weak is dead.
   - `destroying_an_on_screen_buffer_keeps_its_pixels_until_replaced`: after
     `destroy`, the **object is gone** and `delete_id` was sent, but the surface's
     render state still has the content (weak alive). After committing a second
     buffer, the weak is dead.
   - `destroying_a_surface_drops_its_destroyed_buffer_content`.
   - `client_disconnect_drops_destroyed_buffer_content`.
   - Keep `reused_buffer_id_gets_its_own_release`, and add
     `release_for_destroyed_buffer_is_not_sent`: an on-screen buffer is destroyed,
     then replaced. No `wl_buffer.release` goes out for the old id.
5. `grep -rn "destroyed_buffers\|FreeDestroyedBuffers\|buffer_in_use\|references_buffer\|release_client_id\|is_destroyed\|mark_destroyed" src`
   must come back empty.

Commit: "Free wl_buffer objects at destroy; shown pixels live in BufferContent".
In the body, explain the model (protocol object vs shared content, like jay and
Hyprland) and that it replaces the Phase 9 sweep.

### Phase 10d — Manual check

Same as Phase 9 step 5: resize a GTK app and a terminal for ~30 s, and watch
`ls /proc/$(pgrep -x tema)/fd | wc -l` stay flat. Also close a window while it's
animating closed, and take a screenshot / screencast (screencopy and ext-image-copy)
of a window while it resizes, to exercise the destination-buffer failure path.
