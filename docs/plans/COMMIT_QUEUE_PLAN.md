# Per-surface commit queue — implementation plan

## Goal

Replace tema's "apply every `wl_surface.commit` immediately, except one blocked
buffer slot" with a **per-surface queue of content updates**:

- A `wl_surface.commit` request is split into a **check + capture** step at
  request time (protocol checks, then everything the commit changes is moved
  into one `ContentUpdate`) and an **apply** step when the update is ready
  (today's `on_commit` body after the checks).
- An update that is not ready waits in its surface's queue. Later updates of
  that surface wait behind it, in order. Other surfaces of the same client are
  not held, except where the subsurface rules below require it.
- The only readiness constraint in this plan is the explicit-sync acquire point
  (`wp_linux_drm_syncobj_surface_v1`). It replaces `WlSurface.blocked` /
  `BlockedSurfaceState`, which today keep only the newest blocked buffer and
  drop older ones. After this plan no update is dropped while its surface lives.
- `FIFO_COMMIT_TIMING_PLAN.md` adds fifo barriers and commit times as two more
  readiness constraints.

When an update is ready at commit time (no explicit sync, or a fence already
signaled), capture and apply run back to back inside the same request. The
visible differences are listed in "Behavior changes".

Do the phases **in order**, one commit per phase. `cargo build` and `cargo test`
pass after each phase. Every design choice is made below. If something here is
wrong against the code, stop and report. Line numbers were taken at `87edeac`
and are hints; search for the named symbol.

Reference designs (behavior, not code):
- jay `~/github/jay/src/ifs/wl_surface/commit_timeline.rs`: per-surface queues
  (`CommitTimeline` `:80`, `commit` `:278`, `Entry::maybe_apply` `:665`,
  `flush_list` `:625`), per-client cap `MAX_TIMELINE_DEPTH = 256` `:61`, child
  states folded into the parent's commit (`CommitDataCollector::collect`
  `:1065`), ordering between a child's own queue and its parent's
  (`set_effective_timeline` `:1111`). Synchronized commits are moved into the
  parent's pending state (`~/github/jay/src/ifs/wl_surface/wl_subsurface.rs:458-471`).
  Role state is applied by `before_apply_commit` / `after_apply_commit`
  (`~/github/jay/src/ifs/wl_surface/xdg_surface.rs:774-830`) and skipped when the
  role changed (`ext_version`).
- smithay `~/github/smithay/src/wayland/compositor/transaction.rs:1-36`.
- wlroots `~/github/wlroots/types/wlr_compositor.c:943` `wlr_surface_lock_pending`.

---

## Decisions (settled)

**Open-question rule.** Every choice below with a DEFAULT is implemented as
written; do not wait for an answer.

**Check, capture, apply.**
- Request time, in this order: (1) read-only role checks (xdg, layer, lock)
  which send protocol errors and change nothing; (2) the wl_surface checks
  (`validate_pending_mapping`, `validate_pending_sync`,
  `validate_pending_representation`); (3) only when all passed, the role capture
  (takes role pending state, sets request-time flags) and the wl_surface
  capture (builds the `ContentUpdate`). The decoration revert
  (`queue_deferred_decoration_revert`) and the preferred scale/transform events
  at the top of `on_commit` stay at request time.
- Apply time: everything else in today's `on_commit`.
- Request-time checks never read applied state. They read:
  `WlSurface.latest` (buffer, representation, regions),
  `WlSurface.latest_xwayland_serial`, `XdgSurface.initial_commit_requested`,
  `XdgPopup.map_requested`, `ZwlrLayerSurfaceV1.committed` /
  `initial_commit_requested`.

**Ordering.**
- `WlSurface.next_update_seq` numbers commits (first is 1). An update covers
  `first_seq..=last_seq` (more than one only after merging synchronized
  commits). `WlSurface.applied_update_seq` is the highest `last_seq` applied or
  discarded for that surface.
- An update of surface S is ready only if `S.applied_update_seq + 1 >= first_seq`,
  checked also for every child update it carries. This keeps each surface's
  updates in commit order whether they sit in its own queue or in a parent's
  update, and makes a parent update wait for a child's earlier own updates.
- **Every** place that drops a `ContentUpdate` without applying it calls
  `discard_update`, which raises `applied_update_seq` of the update's surface and
  of every carried child to their `last_seq`. Otherwise later commits of that
  surface wait forever.
- Surfaces with no subsurface relation are independent.

**Synchronized subsurfaces.**
- A commit on an effectively synchronized surface is captured and merged into
  `WlSurface.cached_update` (replaces `cached_commit`).
- Any commit takes, at capture, the `cached_update` of every child in its
  pending stack (`ContentUpdate.children`), plus the pending stack and every
  child's pending position (`ContentUpdate.tree`).
- Applying an update applies its tree, then its children, recursively.
- `wl_subsurface.set_desync` with a `cached_update` submits it as a normal
  update of the child.

**Objects destroyed or replaced while an update is queued.**
- Buffers: `AttachedBuffer` holds `Rc<BufferContent>`; pixels stay valid; no
  `wl_buffer.release` to a destroyed buffer (`resolve_unused_candidate_immediately`
  uses `try_ref_mut`).
- Role objects: `WlSurface.role_epoch` changes whenever the role object changes,
  including `xdg_toplevel.destroy` and `xdg_popup.destroy`. An update captured
  under another epoch applies its wl_surface content and skips its role part
  (xdg, layer, lock). DEFAULT (jay's `ext_version` rule); the
  alternative, discarding the whole update, was not chosen.
- xwayland serial: always applied with its update, never epoch-gated (spec:
  destroying `xwayland_surface_v1` leaves existing associations alone; jay does
  the same). `set_xwayland_surface_object` / `clear_xwayland_surface_object` do
  not bump the epoch.
- Pointer constraint: the update records the constraint it was captured for; a
  different constraint at apply drops the region and hint.
- Subsurface stack: stack entries and positions of surfaces that are no longer
  children are skipped at apply.
- Child surface destroyed: its update inside a parent's update is discarded at
  apply.
- Surface destroyed, unmapped by parent loss (`unmap_due_to_parent_loss`) or by
  role dismissal (`force_unmap_for_role_dismissal`), or its subsurface role
  destroyed with a cached update: its queued updates and `cached_update` are
  discarded (buffer released, release callbacks completed, presentation
  feedback discarded, frame callbacks completed),
  its acquire waiter is stopped, and `latest.buffer` becomes `None`. A queued
  buffer must not re-map a dismissed surface.

**Carried updates of a dropped surface.** `WlSurface.dropped_through_seq` is
set to `next_update_seq` when `drop_queued_updates` runs (destroy, parent loss,
role dismissal, `detach_subsurface_tree`). A child update carried in a parent's
queued update with `last_seq <= dropped_through_seq` is never applied: readiness
skips it and `apply_children` discards it. So a subsurface whose role was
destroyed is not re-mapped by its parent's older update.

**Discarded frame callbacks complete.** `discard_update` sends `done(now)` and
`delete_id` for the discarded update's frame callbacks (as
`flush_frame_callbacks_list` does), so a client waiting on them does not stall.

**Limits.** `MAX_QUEUED_UPDATES_PER_CLIENT = 256` updates waiting across all
surfaces of one client (jay). The 257th is discarded, the client gets
`wl_display.error(no_memory)` on that `wl_surface` and is disconnected. A merged
`cached_update` holds one buffer per surface. Queued updates hold no fds of their
own (syncobj timelines are handles); one eventfd exists per surface whose queue
head waits on a timeline point.

**Explicit sync.**
- An update waits while its `payload.sync.acquire` (or a carried child's) is not
  signaled (`AcquireSync::is_ready_now`). `None` never waits.
- `TimelinePoint`: one `AcquireReadyWaiter` per surface, for the first unsignaled
  point of its queue head (`WlSurface.acquire_waiter`). It makes the client flush
  when it fires.
- `SyncFile` (tests only today): `prepare_waiter_fd` returns `Ok(None)`; the
  update waits with no waiter and is re-polled with `is_ready_now` on every flush.
- `prepare_waiter_fd` returning `Err`, or a waiter reporting `Failed`: the head
  update is marked `acquire_forced` and applied (logged at `warn`); the renderer
  still waits on the fence (`wait_scene_acquires`, `src/drm.rs:7871`).

**Last-acked configure.** DEFAULT: capturing a null-buffer commit (unmap) resets
the role's `last_acked` (xdg and layer) at request time. Apply-time resets
(`reset_configure_state`, `reset_after_unmap`) no longer touch `last_acked`.
So a buffer attached right after an unmap commit is checked against the reset
state, as the spec requires.

**Behavior changes** (all intended):
1. Explicit sync: updates are no longer dropped when a newer commit arrives
   before the fence signals; they are shown in order.
2. Explicit sync: the xdg / layer / lock part of a commit (window geometry,
   ack, map, lock-surface map and `RefreshLockFocus`) waits for the fence with
   the buffer.
3. `wl_subsurface.set_desync` runs the full commit tail for the released cached
   state (output refresh, root geometry dirty), not only the content apply.
4. The xwayland serial association is sent when the update is applied.
5. Nested synchronized subsurfaces: a grandchild's cached state is captured by
   the child's commit. A grandchild commit made after the child's last commit
   waits for the child's next commit (jay semantics). Today it was picked up by
   the parent's commit.
6. A synchronized subsurface's pointer-constraint region / hint now applies when
   its cached state is applied with the parent, not at the child's commit.
8. Merging synchronized commits always retires the replaced cached buffer
   (today only when it had release callbacks, `wl_surface.rs:2006-2020`), so it
   gets its `wl_buffer.release` and its explicit-sync release point signals.
7. Known, unchanged: `xdg_surface.ack_configure` runs `apply_acked_configure` at
   request time, so with a queued buffer the configure's effects can land
   before the buffer is shown. Not fixed here.

---

## What already exists (reuse, do not rebuild)

`src/wayland_objects/wl_surface.rs`:
- `PostWlSurface` `:87`; `CachedCommit` `:190`; `SubsurfaceState` `:203`
  (`pending_position`, `current_position`, `sync_mode`); `StackEntry` `:211`;
  `SurfaceTreeState` `:218`; `WlSurface` `:231` (`pending`, `on_screen`,
  `blocked` `:242`, `blocked_waiter_id` `:243`, `cached_commit`, `subsurface`,
  `tree`, `pointer_constraint`, `lock_surface`, `xwayland_surface_object`,
  `xwayland_serial`); `Pending` `:320`; `SurfaceCommitPayload` `:374`;
  `OnScreen` `:416`; `BlockedSurfaceState` `:498`; `WlSurface::new` `:656-702`.
- Role setters: `set_input_popup_role` `:879`, `clear_input_popup_role` `:895`,
  `set_lock_surface` `:906`, `assign_lock_surface_role` `:922`,
  `assign_xwayland_role` `:930`, `set_xwayland_surface_object` `:942`,
  `clear_xwayland_surface_object` `:946`, `clear_xdg_surface_role` `:1003`,
  `clear_layer_surface_role` `:1013`, `assign_subsurface` `:1033`,
  `destroy_subsurface_role` `:1289` (drops `cached_commit`; callers
  `src/wayland_objects/wl_subsurface.rs:93`, `wl_surface.rs:3933`), `set_role`
  `:1647`, `set_cursor_role` `:1664`, `set_dnd_icon_role` `:1676`,
  `set_xdg_surface_impl` `:1684`, `set_layer_surface_impl` `:1688`.
- `apply_xwayland_serial` `:969`, `xwayland_serial()` `:952`,
  `has_attached_or_committed_buffer` `:985`, `set_root_position` `:1254`,
  `add_pending_child` `:1297`, `remove_child_from_tree` `:1311`,
  `unmap_due_to_parent_loss` `:1817` (calls `cancel_blocked` `:1824`),
  `build_commit_payload` `:1859`, `normalize_commit_payload` `:1907`,
  `cache_commit_payload` `:1996`, `clear_failed_surface_commit` `:2064`,
  `reject_release_callbacks_without_buffer` `:2068`,
  `complete_release_callbacks_now` `:2094`, `lock_commit_logical_size` `:2128`,
  `reject_lock_surface_commit` `:2143`, `note_lock_surface_mapped` `:2166`,
  `validate_pending_representation` `:2179`, `validate_pending_mapping` `:2227`,
  `validate_payload_mapping` `:2244`, `mapped_state_for_buffer` `:2295`,
  `behaves_synchronized` `:2477`, `apply_pending_tree_state` `:2485`,
  `apply_surface_payload` `:2528` (blocking branch `:2614-2638`),
  `apply_cached_commit` `:2723`, `release_synchronized_children` `:2745`,
  `apply_surface_update` `:2781`, `on_commit` `:2811` (xdg branch ≈`:2842-2880`,
  layer ≈`:2881-2898`, lock check `:2902`, validations ≈`:2907-2920`,
  `apply_xwayland_serial` `:2922`, constraint take `:2924`, payload `:2932`,
  synchronized cache `:2941`, lock mapped `:2947-2957`, cached merge-and-apply
  `:2959-2976`, tail to `:3255`), `validate_pending_sync` `:3257`,
  `route_frame_callbacks` `:3369`, `route_presentation_feedbacks` `:3387`,
  `discard_presentation_feedbacks` `:3406`, `discard_all_presentation_feedbacks`
  `:3432`, `discard_presentation_feedbacks_for_backend` `:3456`,
  `force_unmap_for_role_dismissal` `:3603` (calls `cancel_blocked` `:3612`),
  `test_map` `:3693`, `test_show_buffer` `:3738`, `test_clear_committed_buffer`
  `:3743`, `activate_blocked_if_waiter_ready` `:3753`, `install_blocked_surface`
  `:3768`, `activate_blocked_state` `:3791`, `retire_current` `:3824`,
  `cancel_blocked` `:3842`, `cancel_blocked_if_waiter_matches` `:3871`,
  `apply_cached_if_parent_desynchronized` `:3884`, `detach_subsurface_tree`
  `:3909`, `delete_self` `:3939`, `Object::on` `:4034`, `on_client_disconnect`
  `:4164`.
- Tests: `make_surface` `:4275` (sets `on_screen` directly),
  `insert_subsurface_object` `:4304`, `insert_client_subsurface_object` `:4316`,
  `insert_surface` `:4327`, xwayland serial tests `:4600-4800`,
  `parent_commit_applies_pending_child_positions_and_stack_order` `:7749`,
  `synchronized_behavior_inherits_from_sync_ancestors` `:7843`,
  `repeated_synchronized_cache_updates_compose_latest_state` `:8069` (reads
  `cached_commit` at `:8123`, `:8140`, `:8150`; calls `cache_commit_payload`
  at `:8148`), `blocked_commit_keeps_color_alpha_and_representation` `:8356`,
  `client_disconnect_clears_blocked_surface_state` `:8423`,
  `buffer_release_was_sent` `:8567`.
- Test callers of `apply_pending_tree_state` (25): `src/drm.rs:13311,13739,13801,13869,13873,13928`,
  `src/input/pick.rs:1085`, `src/seat.rs:2592,2647,2651,3591,4008`,
  `src/tiling.rs:4709,5034,5102`, `src/wayland_objects/wl_subsurface.rs:298,319,398`
  and more in `wl_subsurface.rs` / `wl_surface.rs` (`rg -n apply_pending_tree_state src`).
- Tests that build state through `test_map` / `test_show_buffer` and then make a
  request-time check: `src/wayland_objects/zxdg_decoration_manager_v1.rs:155`,
  `src/wayland_objects/zwp_input_popup_surface_v2.rs:498`.

Roles:
- `src/wayland_objects/xdg_surface.rs`: `CommitRoleChanges` `:73`, `XdgSurface`
  `:91`, `initial_commit_complete()` `:156`, `test_set_initial_commit_complete`
  `:286`, `reset_configure_state` `:427`, `release_resize_throttle_on_commit`
  `:497`, `validate_committed_state` `:509`, `geometry_after_this_commit` `:527`,
  `apply_commit_role_changes` `:553`, `on_commit` `:622`,
  `destroy_toplevel_role` `:793`, `destroy_popup_role` `:800`,
  `SetWindowGeometry` `:908`, `AckConfigure` `:929`, `XdgToplevel.pending_icon`
  `:1018`, `set_pending_icon` `:1616`, `apply_pending_icon` `:1623`,
  `xdg_toplevel.destroy` → `destroy_toplevel_role` `:2259`; tests calling
  `on_commit` `:3152`, `:3162`; `XdgSurface { .. }` literals in tests `:3080`,
  `:3844`, `:3950`, `:4061`.
- Other `on_commit` / `apply_commit_role_changes` / `apply_pending_icon` callers:
  `src/wayland_objects/xdg_toplevel_drag_v1.rs:621,637`, `src/session.rs:614,624`,
  `src/wayland_objects/xdg_toplevel_icon_manager_v1.rs:301`,
  `src/ipc/snapshot.rs:512`.
- `test_set_initial_commit_complete` callers:
  `zxdg_toplevel_decoration_v1.rs:356,479`, `xdg_session_manager_v1.rs:705`.
- Request-time reader of `initial_commit_complete()`: `xdg_session_v1.rs:94`.
  `zxdg_toplevel_decoration_v1.rs:72,120,190` also read it but gate configure
  sending (apply-time meaning) and keep `initial_commit_complete()`.
  Request-time readers of `has_attached_or_committed_buffer`:
  `xdg_wm_base.rs:101`, `zwlr_layer_shell_v1.rs:126`, `ext_session_lock_v1.rs:286`,
  `zxdg_decoration_manager_v1.rs:98`, `wl_surface.rs:880`.
- `src/wayland_objects/xdg_popup.rs`: `mark_mapped` `:93`, `mark_unmapped` `:97`,
  `Grab` check on `self.mapped` `:305`, `PostXdgPopup::DestroyPopup` →
  `destroy_popup_role` `:415`.
- `src/wayland_objects/xwayland_surface_v1.rs:41`: `AlreadyAssociated` check
  reads `surface.xwayland_serial()`.
- `src/wayland_objects/zwlr_layer_surface_v1.rs`: `LayerSurfaceState` `:71`,
  `PendingLayerSurfaceState` `:98`, `ZwlrLayerSurfaceV1` `:199`,
  `reset_after_unmap` `:377` (clears `pending`, `initial_commit_complete`,
  `last_acked`), `make_inert_after_close` `:391`, `apply_pending_state` `:425`,
  `on_commit` `:540`, configure gate `:695`; tests setting
  `initial_commit_complete = true`: `:1627`, `:1653`, `:1806`, `:1824`, `:1877`,
  `:1920`, `:2048`.
- `src/wayland_objects/zwp_pointer_constraints_v1.rs:160`
  `apply_pointer_constraint_commit(surface, state, region, hint)`;
  `SurfacePointerConstraint` is `Copy + Eq` (`pointer_constraint.rs:13`).
- `src/wayland_objects/wl_subsurface.rs`: `Destroy` `:89-112`, `SetDesync` ≈`:200`.
- `src/wayland_objects/ext_session_lock_surface_v1.rs:80` `check_commit`,
  `:108` `mark_mapped_if_ready`.

Sync and client:
- `src/sync.rs`: `AcquireSync` `:60`, `is_ready_now` `:113`, `prepare_waiter_fd`
  `:154` (`Ok(None)` for `SyncFile`), `RetiredBufferCandidate` `:91`,
  `fresh_waiter_id` `:292`, `AcquireReadyWaiter` `:296` (`Ready` `:342-366`,
  `Failed` `:368-381`), `resolve_unused_candidate_immediately` `:403`.
- `src/clients.rs`: `ClientAction::CancelBlockedSurface` `:770`, handler `:3554`,
  `MsgReceived` `:3621`, `Close` `:3695`, `protocol_violation_disconnect` `:951`,
  `resolve_this` `:1067`.
- `Resolved::exists` (`src/clients.rs:140`) is true while the object is grabbed.
  `Resolved::try_ref` / `try_grab` **panic** on a grabbed object
  (`src/indexmap.rs` `try_get`, `ValueOrEmpty::Grabbed`). Check
  `state.objects.is_grabbed(x.object_id())` (`src/indexmap.rs:367`) first
  wherever the object may be grabbed.
- Test helpers: `state_for_tests`, `test_client_and_dispatcher(raw)`,
  `insert_test_shm_buffer`, `insert_root_surface`, `resolved_wl_surface`
  (`src/test_support.rs`); dispatcher helpers `src/runner.rs:318-440`:
  `test_has_queued_action::<T>(|a: &T| ...)`,
  `test_has_queued_action_for::<T, _>(id, |a: &T| ...)`,
  `test_count_queued_action::<T>(|a: &T| ...)`, `test_stop_queued(id)`.

**Where new tests go.** Every new test of this plan that needs wl_surface test
helpers lives in `wl_surface.rs` `mod tests` (the helpers stay private). Tests
of role files live in those files.

---

## Phase 1 — Request-time shadow of committed state

`wl_surface.rs`:

```rust
/// What the client has committed so far, updated when a commit is captured.
/// Request-time checks and payload fallbacks read this, never `on_screen`.
#[derive(Clone, Debug)]
struct LatestCommitted {
    /// Newest committed buffer. `None` after a null attach, before any, and
    /// after an unmap that did not come from a commit.
    buffer: Option<crate::buffer_content::AttachedBuffer>,
    representation: ColorRepresentation,
    /// Regions in the client's own (wire) units, before normalization.
    input_region: RegionValue,
    opaque_region: RegionValue,
    blur_region: Option<RegionValue>,
}
```
`impl Default`: `None`, `ColorRepresentation::default()`,
`RegionValue::infinite()`, `RegionValue::empty()`, `None`.

- Field `latest: LatestCommitted` after `on_screen`, init `Default::default()`.
- `build_commit_payload`: fallbacks become
  `self.pending.input_region.take().unwrap_or_else(|| self.latest.input_region.clone())`,
  same for `opaque_region`, and
  `match self.pending.blur_region.take() { None => self.latest.blur_region.clone(), Some(next) => next }`.
  Delete the `raw_regions` lookup. Before returning, record:
  `self.latest.input_region = payload.input_region.clone();`
  `self.latest.opaque_region = payload.opaque_region.clone();`
  `self.latest.blur_region = payload.blur_region.clone();`
  `match &payload.buffer { Some(Some(b)) => self.latest.buffer = Some(b.clone()), Some(None) => self.latest.buffer = None, None => {} }`
  `self.latest.representation = payload.representation.apply(self.latest.representation);`
- `validate_payload_mapping`: `buffer.flatten().or(self.latest.buffer.clone())`.
- `validate_pending_representation`: `.apply(self.latest.representation)`; the
  `None =>` arm reads `self.latest.buffer`.
- `lock_commit_logical_size`: `None =>` arm reads `self.latest.buffer.as_ref()?`.
- `has_attached_or_committed_buffer`: `self.has_pending_buffer_attach() || self.latest.buffer.is_some()`.
- `force_unmap_for_role_dismissal` and `unmap_due_to_parent_loss`: at their end,
  `self.latest.buffer = None;`.
- Test helpers mirror into `latest`: `test_map` sets `self.latest.buffer` to the
  buffer it puts on screen; `test_show_buffer` sets
  `self.latest.buffer = Some(attached.clone())`; `test_clear_committed_buffer`
  sets `self.latest.buffer = None`; `make_surface` sets
  `surface.latest.buffer = surface.on_screen.buffer.clone()`.
- `#[cfg(test)] pub(crate) fn test_latest_buffer_is_some(&self) -> bool`.

Tests (`wl_surface.rs`):
1. `latest_tracks_attach_and_null_attach` — through requests (attach opcode 1,
   commit opcode 6 via `client.grab_object(id).on(...)` as in
   `wp_alpha_modifier_v1.rs` tests): true after a buffer commit, false after a
   null-attach commit.
2. `latest_keeps_regions_without_a_new_region_request` — commit with a 10×10
   input region, then a commit without one: `committed_input_region()` is still
   the 10×10 region.
3. `role_dismissal_clears_latest_buffer`.
4. All existing tests pass, including `zxdg_decoration_manager_v1.rs:155` and
   `zwp_input_popup_surface_v2.rs:498`.

**Done when:** build and tests pass.

**Commit** (stage only this phase's files by name; message exactly):
```
Track the latest committed surface state at request time

WlSurface keeps a LatestCommitted shadow (buffer, regions, color
representation) updated when a commit is captured. Request-time checks and
region fallbacks read it instead of on_screen, so they stay correct once a
commit can wait before it is applied. No behavior change.
```

---

## Phase 2 — `ContentUpdate`, merge, `discard_update`, role epoch

No behavior change; the commit flow still uses the payload directly except for
the synchronized cache.

New file `src/wayland_objects/wl_surface/content_update.rs`; in `wl_surface.rs`:
`mod content_update;` and `pub(crate) use content_update::ContentUpdate;`.

```rust
use super::*;

/// One `wl_surface.commit` (or several merged synchronized commits), captured
/// at request time and applied when ready.
#[derive(Debug)]
pub(crate) struct ContentUpdate {
    /// `WlSurface::next_update_seq` of the first commit merged into this update.
    pub(super) first_seq: u64,
    /// Same, of the last one.
    pub(super) last_seq: u64,
    /// `WlSurface::role_epoch` when captured.
    pub(super) role_epoch: u64,
    pub(super) payload: SurfaceCommitPayload,
    pub(super) frame_callbacks: Vec<Resolved<WlCallbackId>>,
    pub(super) presentation_feedbacks: Vec<SurfacePresentationFeedback>,
    pub(super) pointer_constraint: Option<PointerConstraintUpdate>,
    pub(super) xwayland_serial: Option<u64>,
    /// The acquire wait failed or could not be set up; apply without it.
    pub(super) acquire_forced: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct PointerConstraintUpdate {
    pub(super) constraint: SurfacePointerConstraint,
    pub(super) region: Option<Option<RegionValue>>,
    pub(super) hint: Option<(f32, f32)>,
}
```

`impl ContentUpdate`:
- `pub(super) fn new(seq: u64, role_epoch: u64, payload, frame_callbacks, presentation_feedbacks) -> Self`
  (`first_seq = last_seq = seq`, `pointer_constraint: None`,
  `xwayland_serial: None`, `acquire_forced: false`).
- `#[cfg(test)] pub(crate) fn test_new(payload, frame_callbacks, presentation_feedbacks) -> Self`
  = `new(1, 0, ...)`.
- `wl_surface.rs`: `#[cfg(test)] pub(crate) fn test_payload(buffer: Option<Option<crate::buffer_content::AttachedBuffer>>) -> SurfaceCommitPayload`:
  `let mut s = WlSurface::new(WlSurfaceId::from(1), ClientId::from_raw(1), 6); s.pending.buffer = buffer; s.build_commit_payload(WireScale::ONE)`.
  Every test that calls `ContentUpdate::test_new` builds its payload with
  `test_payload`; tests needing a fence set `payload.sync.acquire` on the result.
- `pub(super) fn merge(&mut self, next: ContentUpdate, retired: &mut Vec<RetiredBufferCandidate>) -> Vec<SurfacePresentationFeedback>`:
  today's `cache_commit_payload` `Some(cached)` arm moved here, with one change:
  when `next` brings a different buffer, the replaced cached buffer is always
  pushed to `retired` as a `RetiredBufferCandidate` (with its sync state and its
  release callbacks, possibly empty) — today it is pushed only when it has
  release callbacks (`wl_surface.rs:2006-2020`, behavior change 8)
  (`self.payload` ← `next.payload`, frame
  callbacks extended, presentation feedbacks replaced and the old ones
  returned), plus: `self.last_seq = next.last_seq; self.role_epoch = next.role_epoch;`
  `if next.xwayland_serial.is_some() { self.xwayland_serial = next.xwayland_serial; }`;
  pointer constraint: if `next.pointer_constraint` is `Some(n)`: when
  `self.pointer_constraint` is `Some(c)` with `c.constraint == n.constraint`,
  `c.region = n.region.or(c.region.take()); c.hint = n.hint.or(c.hint);`
  otherwise replace with `n`; `self.acquire_forced |= next.acquire_forced;`.

Free function in `content_update.rs`:

```rust
/// Drops an update that will never be applied: marks its surface (`owner`)
/// applied up to `last_seq`, releases its buffer, completes its release
/// callbacks, discards its presentation feedback, completes its frame callbacks.
/// `owner_seq` is the owner's `applied_update_seq`, updated in place (the owner
/// is usually grabbed by the caller).
pub(super) fn discard_update(
    client: &mut Client,
    state: &mut State,
    dispatcher: &mut ClientDispatcher,
    owner_seq: &mut u64,
    update: ContentUpdate,
) {
    *owner_seq = (*owner_seq).max(update.last_seq);
    if let Some(Some(buffer)) = update.payload.buffer {
        crate::sync::resolve_unused_candidate_immediately(state, dispatcher, RetiredBufferCandidate {
            buffer: buffer.object,
            sync: update.payload.sync,
            release_callbacks: update.payload.release_callbacks,
        });
    }
    WlSurface::discard_feedbacks(client, state, dispatcher, update.presentation_feedbacks);
    WlSurface::complete_frame_callbacks(client, state, dispatcher, update.frame_callbacks);
}
```
(Phase 8 adds carried children.) `flush_frame_callbacks_list(&mut self, callbacks, ..)`
(`:2509`) becomes the associated function
`pub(super) fn complete_frame_callbacks(client, state, dispatcher, callbacks)`
(body unchanged: `done(monotonic_time_msec())` then `delete_id`, skipping
callbacks that no longer exist); update its callers. `WlSurface::discard_presentation_feedbacks(&self, ...)`
becomes the associated function
`pub(super) fn discard_feedbacks(client, state, dispatcher, feedbacks)`; update
its callers (it never used `self`).

`WlSurface`:
- Fields `next_update_seq: u64`, `applied_update_seq: u64`, `role_epoch: u64`
  (init 0). Replace `cached_commit: Option<CachedCommit>` with
  `cached_update: Option<ContentUpdate>`; delete `CachedCommit`.
- `pub(crate) fn bump_role_epoch(&mut self) { self.role_epoch = self.role_epoch.wrapping_add(1); }`,
  called immediately before the success return of each role setter listed
  above except `set_xwayland_surface_object` and `clear_xwayland_surface_object`
  (14 functions); never on an error path (`Err(())` returns do not bump).
- `xdg_surface.rs`: `destroy_toplevel_role` and `destroy_popup_role`, inside the
  `if` (role matched), after `reset_configure_state()`:
  `if let Some(mut surface) = self.wl_surface.try_ref_mut(state) { surface.bump_role_epoch(); }`
  — both functions gain a `state: &mut State` parameter; update their two
  callers (`xdg_surface.rs:2259`, `xdg_popup.rs:415`).
- `cache_commit_payload(payload, callbacks, feedbacks)` is replaced by
  `fn merge_cached_update(&mut self, update: ContentUpdate) -> Vec<SurfacePresentationFeedback>`:
  `match self.cached_update.as_mut() { Some(c) => c.merge(update, &mut self.retired_buffers), None => { self.cached_update = Some(update); Vec::new() } }`.
- `on_commit`, synchronized branch (`:2941`) and cached branch (`:2959-2976`):
  build `ContentUpdate::new(seq, self.role_epoch, payload, frame_callbacks, presentation_feedbacks)`
  with `self.next_update_seq += 1; let seq = self.next_update_seq;` right before
  `build_commit_payload` (every commit, including the direct path, takes a seq);
  merge with `merge_cached_update` / `cached.merge`, and pass the taken
  update's `payload`, `frame_callbacks`, `presentation_feedbacks` to
  `apply_surface_update` as today. After any `apply_surface_update` /
  `apply_cached_commit` of an update, set
  `self.applied_update_seq = self.applied_update_seq.max(<its last_seq>)`; for the
  direct path (no `ContentUpdate`) set it to `seq`.
- `apply_cached_commit` reads `cached_update`.
- `destroy_subsurface_role(&mut self, client: &mut Client, state: &mut State, dispatcher: &mut ClientDispatcher)`:
  `if let Some(u) = self.cached_update.take() { content_update::discard_update(client, state, dispatcher, &mut self.applied_update_seq, u); }`
  then the existing body. Callers: `wl_subsurface.rs:93`
  (`surface.destroy_subsurface_role(client, state, dispatcher)`) and
  `detach_subsurface_tree` `:3933`.
- `complete_release_callbacks_now`, `discard_all_presentation_feedbacks`,
  `discard_presentation_feedbacks_for_backend` read `cached_update`.
- Test `:8069`: build with `ContentUpdate::test_new`, call `merge_cached_update`
  (`:8148`), read `cached_update` (`:8123`, `:8140`, `:8150`).

Tests (`wl_surface.rs` `mod tests`):
1. `merged_cached_update_spans_both_commits` — `first_seq == 1`, `last_seq == 2`.
2. `subsurface_destroy_with_cached_update_does_not_freeze_later_commits` — child
   sync, commit (cached); `wl_subsurface.destroy`; `test_applied_update_seq()`
   (`#[cfg(test)] pub(crate) fn test_applied_update_seq(&self) -> u64`) equals
   the cached update's `last_seq`; the buffer got its release.
3. `discarded_update_completes_its_frame_callbacks` — a cached update with a
   frame callback, `wl_subsurface.destroy`: a `wl_callback.done` and a
   `delete_id` for that callback are queued (`IoUringAction::Sendmsg`).
4. `toplevel_destroy_bumps_the_role_epoch`, `popup_destroy_bumps_the_role_epoch`
   (`#[cfg(test)] pub(crate) fn test_role_epoch(&self) -> u64`).

**Done when:** build and tests pass.

**Commit** (stage only this phase's files by name; message exactly):
```
Introduce ContentUpdate for captured surface commits

A ContentUpdate holds one wl_surface commit, or several merged synchronized
commits, with a sequence number. Add merge, discard_update and a per-surface
role epoch that changes when the role object goes away. Only the
synchronized subsurface cache uses it so far: no behavior change.
```

---

## Phase 3 — wl_surface capture / apply split

**Goal:** `on_commit` = role on_commit calls (unchanged in this phase) →
`capture_commit` → `apply_update`, back to back.

`WlSurface`:
- `fn capture_commit(&mut self, client: &mut Client, state: &mut State, dispatcher: &mut ClientDispatcher) -> Option<ContentUpdate>`:
  runs `validate_pending_mapping`, `validate_pending_sync`,
  `validate_pending_representation` in today's order (each failure:
  `clear_failed_surface_commit(); return None`), then:
  ```rust
  self.next_update_seq += 1;
  let seq = self.next_update_seq;
  let wire_scale = dispatcher.wire_scale();
  let payload = WlSurface::normalize_commit_payload(self.build_commit_payload(wire_scale), wire_scale);
  let mut update = ContentUpdate::new(
      seq, self.role_epoch, payload,
      std::mem::take(&mut self.pending_frame_callbacks),
      std::mem::take(&mut self.pending_presentation_feedbacks),
  );
  let region = self.pending.pointer_constraint_region.take();
  let hint = self.pending.pointer_constraint_hint.take();
  update.pointer_constraint = self.pointer_constraint()
      .map(|constraint| PointerConstraintUpdate { constraint, region, hint });
  update.xwayland_serial = self.pending.xwayland_serial.take();
  if update.xwayland_serial.is_some() {
      self.latest_xwayland_serial = update.xwayland_serial;
  }
  Some(update)
  ```
- Field `latest_xwayland_serial: Option<u64>` (init `None`) and
  `pub(crate) fn latest_xwayland_serial(&self) -> Option<u64>`;
  `xwayland_surface_v1.rs:41` checks `surface.latest_xwayland_serial().is_some()`.
- `apply_xwayland_serial(&mut self, client, surface, serial: Option<u64>, dispatcher)`
  (serial passed in).
- `apply_pointer_constraint_commit(surface: &WlSurface, expected: SurfacePointerConstraint, state, region, hint)`:
  first statement `if surface.pointer_constraint() != Some(expected) { return; }`.
- `apply_surface_update` is renamed `apply_content`:
  `fn apply_content(&mut self, client, state, dispatcher, update: ContentUpdate, surface_behaves_synchronized: bool) -> (bool, bool)`.
  At its start:
  ```rust
  let this = client.resolve(self.id, state).unwrap();
  self.apply_xwayland_serial(client, this, update.xwayland_serial, dispatcher);
  if let Some(pc) = &update.pointer_constraint {
      apply_pointer_constraint_commit(self, pc.constraint, state, pc.region.clone(), pc.hint);
  }
  if self.pointer_constraint().is_some() {
      dispatcher.dispatch_post_action(crate::input::pointer_lock::RecheckPointerLock);
  }
  ```
  then today's body with `update`'s fields, then
  `self.applied_update_seq = self.applied_update_seq.max(update.last_seq);`.
  `surface_behaves_synchronized` is passed exactly as today (`false` from the
  commit path, the incoming flag from `apply_cached_commit`).
- `on_commit`:
  ```rust
  // prologue unchanged: release-callback check, decoration revert, preferred
  // scale events, the xdg / layer `on_commit` calls, reject_lock_surface_commit;
  // `was_mapped` and `old_effective_insets` are computed there as today.
  let Some(update) = this.capture_commit(client, state, dispatcher) else { return; };
  if this.behaves_synchronized(state) {
      let discarded = this.merge_cached_update(update);
      WlSurface::discard_feedbacks(client, state, dispatcher, discarded);
      return;
  }
  let update = match this.cached_update.take() {
      Some(mut cached) => {
          let discarded = cached.merge(update, &mut this.retired_buffers);
          WlSurface::discard_feedbacks(client, state, dispatcher, discarded);
          cached
      }
      None => update,
  };
  WlSurface::apply_update(this, client, state, dispatcher, update, ApplyContext { was_mapped, old_effective_insets, pending_xdg_role_changes });
  ```
- `struct ApplyContext { was_mapped: bool, old_effective_insets: Option<...>, pending_xdg_role_changes: Option<(Resolved<XdgSurfaceId>, CommitRoleChanges)> }`
  (Phase 4 changes the last field to
  `Option<(Resolved<XdgSurfaceId>, CommitRoleChanges, XdgCommitCapture)>` and the
  tail passes `&capture` to `apply_commit_role_changes`)
  (exact `old_effective_insets` type copied from the local in `on_commit`).
- `fn apply_update(this: GrabbedObject<Self>, client, state, dispatcher, update: ContentUpdate, cx: ApplyContext)`:
  today's code from `let lock_output = ...` (`:2947`) to the end of `on_commit`;
  `lock_output` / `note_lock_surface_mapped` only when
  `update.role_epoch == this.role_epoch`; the `has_cached_commit` branch is gone
  (always `this.apply_content(client, state, dispatcher, update, false)`); the
  pointer-constraint and xwayland lines of today's `on_commit` are deleted (now
  in `apply_content`).
- `apply_cached_commit` passes its update to `apply_content` (so synchronized
  children now apply their pointer constraint and xwayland serial there — the
  behavior change 6).

Tests:
1. `capture_numbers_commits_in_order` — two commits: `test_applied_update_seq() == 2`.
2. `xwayland_serial_applies_after_the_role_object_is_destroyed` — update with
   `xwayland_serial: Some(7)` captured, then the `xwayland_surface_v1` destroyed
   (`clear_xwayland_surface_object`), then `apply_content`: one
   `XwaylandAction::Surface { event: SurfaceEvent::SerialAssigned { serial: 7, .. }, .. }`
   queued and `xwayland_serial() == Some(7)`.
3. `pointer_constraint_region_of_a_replaced_constraint_is_dropped`.
4. `already_associated_uses_the_latest_committed_serial`.
5. `sync_child_pointer_region_applies_with_parent` — child sync with a locked
   pointer, `set_region` R on the child, child commit: lock region unchanged;
   parent commit: region R.
6. Xwayland serial tests `:4600-4800` pass.

**Done when:** build and tests pass.

**Commit** (stage only this phase's files by name; message exactly):
```
Split wl_surface.commit into capture and apply

on_commit runs the role hooks, then capture_commit, which validates the
pending state and moves it into a ContentUpdate, then apply_update. Both
still run back to back, so behavior is unchanged; the split lets a later
commit queue updates between capture and apply.
```

---

## Phase 4 — xdg request-time state (check / capture split)

**Goal:** the xdg part of a commit is a read-only check plus a capture that runs
only after the wl_surface checks pass. The apply still runs right away (old
`on_commit` effects run from the capture's result).

`xdg_surface.rs`:

```rust
/// The xdg part of one content update.
#[derive(Clone, Debug, Default)]
pub(crate) struct XdgCommitCapture {
    pub(crate) initial: bool,
    pub(crate) window_geometry: Option<RectI>,
    /// Serial of `last_acked` at commit time.
    pub(crate) acked_serial: Option<u32>,
    pub(crate) map_popup: bool,
    pub(crate) reset_on_unmap: bool,
    pub(crate) icon: Option<Option<Rc<crate::toplevel_icon::ToplevelIcon>>>,
}

/// Result of the read-only check.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum XdgCommitKind { Initial, Map, Unmap, Other }
```

- Fields: `initial_commit_requested: bool` (init `false`),
  `pub(crate) fn initial_commit_requested(&self) -> bool`. Only
  `xdg_session_v1.rs:94` switches to it; `zxdg_toplevel_decoration_v1.rs:72,120,190`
  keep `initial_commit_complete()` (they gate configure sending). `test_set_initial_commit_complete(complete)` sets both flags.
- `XdgPopup` (`xdg_popup.rs`): field `map_requested: bool` (init `false`),
  `pub(crate) fn set_map_requested(&mut self, value: bool)`; the `Grab` check
  (`:305`) and `assign_layer_parent` (`:120`, `AlreadyMapped`) read
  `self.map_requested` instead of `self.mapped`; `dismiss` (`:236`) also sets
  `self.map_requested = false`.
- `pub(crate) fn check_commit(&self, client: &mut Client, state: &State, dispatcher: &mut ClientDispatcher, has_pending_buffer_attach: bool, is_null_buffer_commit: bool) -> Option<XdgCommitKind>`
  — read-only, sends the same errors as today with `initial_commit_complete`
  replaced by `initial_commit_requested`: `RoleObject::None` before the initial
  commit → `not_constructed`; initial with a buffer → `unconfigured_buffer`
  (toplevel / popup messages unchanged); otherwise `validate_committed_state`
  (now `&self`). Returns `Initial` before the initial commit, else `Unmap` for a
  null-buffer commit, `Map` for a popup commit with a buffer, `Other` otherwise.
- `pub(crate) fn take_commit_capture(&mut self, state: &mut State, kind: XdgCommitKind) -> XdgCommitCapture`
  — runs only after every check passed:
  - `Initial`: `self.initial_commit_requested = true`.
  - `Unmap`: `self.initial_commit_requested = false; self.last_acked = None;`
    `self.pending_configures.clear();` and, for a popup,
    `popup.set_map_requested(false)`.
  - `Map`: popup `set_map_requested(true)`.
  - always: `window_geometry = self.pending_window_geometry.take()`,
    `acked_serial = self.last_acked.as_ref().map(|c| c.serial)` (read before the
    `Unmap` reset), `icon` = toplevel `take_pending_icon()`,
    `initial = kind == Initial`, `map_popup = kind == Map`,
    `reset_on_unmap = kind == Unmap`.
- `XdgToplevel`: rename `apply_pending_icon` →
  `pub(crate) fn take_pending_icon(&mut self) -> Option<Option<Rc<ToplevelIcon>>>`
  (returns `self.pending_icon.take()`) and add
  `pub(crate) fn set_icon(&mut self, icon: Option<Rc<ToplevelIcon>>)`.
- `reset_configure_state` no longer clears `pending_window_geometry`,
  `last_acked` or `pending_configures` (they are request-time state, reset at
  capture or by `destroy_toplevel_role` / `destroy_popup_role`, which now clear
  them explicitly next to their `reset_configure_state()` call:
  `self.last_acked = None; self.pending_configures.clear(); self.pending_window_geometry = None; self.initial_commit_requested = false;`).
- `on_commit` stays as the apply half in this phase, but takes
  `capture: &XdgCommitCapture` instead of reading pending state:
  `fn on_commit(&mut self, client, state, dispatcher, capture: &XdgCommitCapture, configure_bounds) -> CommitRoleChanges`
  (no checks left; `Option` removed). `geometry_after_this_commit()` →
  `capture.window_geometry.or(self.current_window_geometry)`.
- `apply_commit_role_changes(.., role_changes, capture: &XdgCommitCapture)`:
  `role_changes.apply_window_geometry` is `capture.window_geometry.is_some()`
  (set by `on_commit` / `apply_commit`); under it,
  `if let Some(g) = capture.window_geometry { self.current_window_geometry = Some(g); }`
  and the existing `toplevel.set_window_geometry(self.current_window_geometry)` call stays;
  icon `if let Some(icon) = capture.icon.clone() { toplevel.set_icon(icon); ... note_window_metadata ... }`;
  `self.last_acked_committed = self.last_acked.as_ref().map(|c| c.serial) == capture.acked_serial;`;
  `release_resize_throttle_on_commit(acked: Option<u32>)` called with
  `capture.acked_serial`.
- `#[cfg(test)] pub(crate) fn test_commit(&mut self, client, state, dispatcher, has_pending_buffer_attach: bool, is_null_buffer_commit: bool, configure_bounds: Option<(i32, i32)>) -> Option<CommitRoleChanges>`:
  `check_commit` → `take_commit_capture` → `on_commit` → `apply_commit_role_changes`.
  Callers that drove `on_commit` / `apply_commit_role_changes` /
  `apply_pending_icon` directly switch to it or to the new functions:
  `xdg_toplevel_drag_v1.rs:621,637`, `session.rs:614,624`, `xdg_surface.rs:3152,3162`
  → `test_commit`; `xdg_toplevel_icon_manager_v1.rs:301` →
  `let icon = xdg_surface.toplevel_role().and_then(|t| t.try_grab(&mut fixture.state)).and_then(|mut t| t.take_pending_icon());`
  then `apply_commit_role_changes(.., CommitRoleChanges::default(), &XdgCommitCapture { icon, ..Default::default() })`;
  `ipc/snapshot.rs:512` → `assert!(toplevel.take_pending_icon().map(|i| toplevel.set_icon(i)).is_some())`.
  `XdgSurface { .. }` literals (`:3080`, `:3844`, `:3950`, `:4061`) add
  `initial_commit_requested: true`.

`wl_surface.rs` `on_commit` prologue, xdg branch: call `check_commit`
(surface ungrabbed as today); on `None`: `clear_failed_surface_commit(); return`.
Keep the `kind`. After `reject_lock_surface_commit` and the wl_surface checks
(which move from `capture_commit` into the prologue, so `capture_commit` no
longer validates and its signature becomes
`fn capture_commit(&mut self, client, state, dispatcher) -> ContentUpdate`), call
`take_commit_capture`, then the xdg `on_commit` with the capture (same ungrab
dance), then `capture_commit`.

Tests (`xdg_surface.rs`, `insert_test_xdg_surface` `:2988`):
1. `check_rejects_a_buffer_on_the_initial_commit` — error code unchanged,
   `initial_commit_requested` still false.
2. `a_rejected_wl_surface_check_leaves_xdg_state_untouched` — pending geometry
   set, commit with an out-of-buffer viewport (`wp_viewport` `out_of_buffer`):
   `pending_window_geometry` still set.
3. `capture_takes_window_geometry_and_icon`.
4. `unmap_capture_resets_last_acked_and_initial_commit_requested`.
5. `popup_grab_after_map_capture_is_invalid_grab`.
6. `ack_after_capture_leaves_last_acked_committed_false`.
7. Existing xdg, drag, session, icon, snapshot, decoration tests pass.

**Done when:** build and tests pass.

**Commit** (stage only this phase's files by name; message exactly):
```
Split the xdg part of a commit into a check and a capture

The xdg_surface commit checks become read-only, and the xdg state is
captured into an XdgCommitCapture only after the wl_surface checks pass.
The old on_commit effects still run right away from the captured result, so
behavior is unchanged.
```

---

## Phase 5 — xdg apply moves into `apply_update`

- `RoleUpdate` in `content_update.rs`:
  ```rust
  #[derive(Clone, Debug, Default)]
  pub(crate) enum RoleUpdate {
      #[default]
      None,
      Xdg { xdg_surface: Resolved<XdgSurfaceId>, capture: XdgCommitCapture },
  }
  ```
  `ContentUpdate.role: RoleUpdate` (`new` sets `None`); `merge`:
  `self.role = next.role;`.
- `XdgSurface::on_commit` is renamed `apply_commit` (same signature).
- wl_surface `on_commit` stores `RoleUpdate::Xdg { .. }` in the update instead of
  calling the xdg apply; `ApplyContext` loses `pending_xdg_role_changes`,
  `was_mapped` and `old_effective_insets`: `apply_update` computes them first
  (`was_mapped = this.global_logical_bounds().is_some()`, insets as today's
  prologue does), then, when `update.role_epoch == this.role_epoch` and the role
  is `Xdg`, computes `configure_bounds` (today's prologue code), runs
  `apply_commit` with the surface ungrabbed (today's dance), keeps the
  `CommitRoleChanges` and passes the capture to `apply_commit_role_changes`
  where the tail runs it today. `ApplyContext` is deleted.

Tests:
1. `xdg_role_part_is_skipped_after_the_toplevel_is_destroyed` — build an update
   with `RoleUpdate::Xdg`, destroy the toplevel (epoch bump), `apply_update`: no
   configure sent, no panic.
2. Existing tests pass.

**Done when:** build and tests pass.

**Commit** (stage only this phase's files by name; message exactly):
```
Apply the xdg part of a commit together with its content

ContentUpdate carries the xdg capture as a RoleUpdate, and apply_update runs
it with the buffer. If the toplevel was destroyed since the capture, the
role epoch differs and the xdg part is skipped while the content still
applies. ApplyContext is removed.
```

---

## Phase 6 — Layer-surface split

`zwlr_layer_surface_v1.rs`:
- Fields `committed: LayerSurfaceState` (init equal to `current`) and
  `initial_commit_requested: bool` (init `false`).
- `reset_after_unmap` (apply time): no longer sets `pending`,
  `initial_commit_requested`, `committed` or `last_acked`.
  `make_inert_after_close`: also sets
  `self.committed = LayerSurfaceState::new(self.initial_layer); self.initial_commit_requested = false;`.
- Split `apply_pending_state` into
  `fn merge_pending(target: &mut LayerSurfaceState, pending: &PendingLayerSurfaceState) -> bool`
  (assigns every `Some` field, returns changed; does not take) and
  `fn validate_state(&self, state: &LayerSurfaceState, client, dispatcher) -> Result<(), ()>`
  (the error checks on `state`). `PendingLayerSurfaceState` becomes
  `pub(crate)` and derives `Clone, Debug, Default`.
- `#[derive(Clone, Debug, Default)] pub(crate) struct LayerCommitCapture { pub(crate) initial: bool, pub(crate) pending: PendingLayerSurfaceState, pub(crate) map: bool, pub(crate) unmap: bool }`.
- `pub fn check_commit(&self, client, dispatcher, has_pending_buffer_attach, is_null_buffer_commit) -> Option<LayerCommitKind>`
  (`enum LayerCommitKind { Closed, Initial, Map, Unmap, Other }`), read-only:
  `closed` → `Closed`; `let mut next = self.committed; merge_pending(&mut next, &self.pending);`
  `validate_state(&next)` (`None` on error); not `initial_commit_requested` with a
  buffer → `invalid_surface_state` "initial layer-surface commit must not attach
  a buffer", `None`; not requested → `Initial`; requested, buffer and
  `last_acked.is_none()` → the existing error, `None`; then `Unmap` / `Map` /
  `Other`.
- `pub fn take_commit_capture(&mut self, kind: LayerCommitKind) -> LayerCommitCapture`:
  `Closed` → default capture. Else `let pending = std::mem::take(&mut self.pending);
  merge_pending(&mut self.committed, &pending);` `Initial` →
  `initial_commit_requested = true`; `Unmap` → `initial_commit_requested = false;
  last_acked = None; committed = LayerSurfaceState::new(self.initial_layer);`.
- `pub fn apply_commit(&mut self, client, state, dispatcher, capture: &LayerCommitCapture)`:
  `if self.closed { return; }` read `was_mapped`, `was_keyboard_interactivity`,
  `was_layer` **first**, then `if merge_pending(&mut self.current, &capture.pending) { self.needs_layout_refresh = true; }`,
  then today's `on_commit` body after `apply_pending_state` with the buffer
  flags taken from `capture` and the initial branch from `capture.initial`.
  It sends no error.
- `RoleUpdate::Layer { layer_surface: Resolved<ZwlrLayerSurfaceV1Id>, capture: LayerCommitCapture }`;
  the wl_surface prologue runs `check_commit` with the xdg check, and
  `take_commit_capture` with the xdg capture; `apply_update` runs `apply_commit`
  when the epoch matches, before the content apply (today's order), with today's
  ungrab dance.
- Tests that set `initial_commit_complete = true` (`:1627`, `:1653`, `:1806`,
  `:1824`, `:1877`, `:1920`, `:2048`) also set `initial_commit_requested = true`
  and `committed = current`.

Tests:
1. `invalid_anchor_is_rejected_before_any_state_changes`.
2. `pending_layer_state_applies_with_its_update`.
3. `unmap_capture_resets_initial_commit_requested_and_last_acked`.
4. `reset_after_unmap_keeps_pending_configures` (`:1613`) passes.

**Done when:** build and tests pass.

**Commit** (stage only this phase's files by name; message exactly):
```
Split layer-surface commits into capture and apply

zwlr_layer_surface_v1 keeps the committed state at request time and merges
the pending state into it on capture; the layer state is applied with the
content update. A close resets the committed state, so a closed layer
surface is never re-mapped by an update captured earlier.
```

---

## Phase 7 — Subsurface tree captured with the commit

```rust
#[derive(Clone, Debug, Default)]
pub(crate) struct TreeUpdate {
    pub(super) stack: Vec<StackEntry>,
    /// (child surface, its `wl_subsurface` at capture, pending position).
    pub(super) positions: Vec<(Resolved<WlSurfaceId>, Resolved<WlSubsurfaceId>, (i32, i32))>,
}
```
`ContentUpdate.tree: TreeUpdate` (`new`: default); `merge`: `self.tree = next.tree;`.

- `fn capture_tree(&self, state: &State) -> TreeUpdate`: `stack =
  self.tree.pending_stack.clone()`; for each `StackEntry::Child(c)` with
  `c.try_ref(state)` `Some(child)` and `child.subsurface_object()` `Some(sub)`,
  push `(c, sub, child.pending_subsurface_position())`.
- `capture_commit` sets `update.tree = self.capture_tree(state)`.
- `fn apply_tree(&mut self, state: &mut State, tree: &TreeUpdate) -> bool`:
  `current_stack` = `tree.stack` without the `Child(c)` entries absent from
  `self.tree.pending_stack`; `ensure_current_stack_parent()`; each `(c, sub, pos)`
  whose `c` is in `pending_stack` and whose current `subsurface_object()` is
  `Some(sub)` (the same `wl_subsurface` as at capture): grab it, set
  `subsurface.current_position = pos`.
  Return order-or-position changed, as `apply_pending_tree_state` did.
- `apply_content` calls `apply_tree(state, &update.tree)` where it called
  `apply_pending_tree_state`.
- Keep `#[cfg(test)] pub(crate) fn apply_pending_tree_state(&mut self, state: &mut State) -> bool { let tree = self.capture_tree(state); self.apply_tree(state, &tree) }`
  for the 25 test callers; delete the non-test version.

Tests:
1. `stack_order_is_the_one_at_commit` — `place_above` after the parent commit
   does not change `current_stack` until the next parent commit.
2. `removed_child_is_not_restacked_by_an_older_tree_update`.
3. `parent_commit_applies_pending_child_positions_and_stack_order` (`:7749`)
   passes.

**Done when:** build and tests pass.

**Commit** (stage only this phase's files by name; message exactly):
```
Capture the subsurface stack and positions with the commit

The pending subsurface stack and child positions are captured into the
ContentUpdate as a TreeUpdate and applied with it, instead of being read
from the surface tree when the commit is applied. No behavior change while
updates still apply right away.
```

---

## Phase 8 — Synchronized children carried by the parent update

```rust
#[derive(Debug)]
pub(crate) struct ChildUpdate {
    pub(super) surface: Resolved<WlSurfaceId>,
    pub(super) update: Box<ContentUpdate>,
}
```
`ContentUpdate.children: Vec<ChildUpdate>`. `merge`: for each child of
`next.children`, merge into the entry with the same `surface` (feedbacks it
returns appended to the returned list) or push.

- `fn capture_children(&self, state: &mut State) -> Vec<ChildUpdate>`: for each
  `StackEntry::Child(c)` of `pending_stack` with `c.try_ref_mut(state)` `Some(child)`
  and `child.cached_update.take()` `Some(u)`, push it.
- `capture_commit` sets `update.children = self.capture_children(state)`.
- `discard_update` also discards carried children:
  ```rust
  for child in update.children {
      let mut seq = child.surface.try_ref(state).map(|s| s.applied_update_seq).unwrap_or(0);
      discard_update(client, state, dispatcher, &mut seq, *child.update);
      if let Some(mut s) = child.surface.try_ref_mut(state) { s.applied_update_seq = s.applied_update_seq.max(seq); }
  }
  ```
- `release_synchronized_children` is replaced by
  `fn apply_children(&mut self, client, state, dispatcher, children: Vec<ChildUpdate>) -> bool`:
  for each child:
  - `child.surface.try_grab(state)` is `None` and `child.surface.exists(state)`:
    `unreachable!("carried child grabbed during parent apply")`;
  - `None` and not `exists` (destroyed): the discard above, continue;
  - `Some(mut c)`: `let (child_changed, child_needs_frame) = c.apply_content(client, state, dispatcher, *child.update);`
    `changed |= child_changed || child_needs_frame;` (the 2-argument
    `apply_content` form below).
  Phase 9 adds one more case before `Some(mut c)`.
- `apply_content` drops its `surface_behaves_synchronized` parameter and calls
  `apply_children(.., update.children)` where it called
  `release_synchronized_children`. Delete `apply_cached_commit`.
- `apply_cached_if_parent_desynchronized` is replaced by
  `pub(crate) fn submit_cached_if_parent_desynchronized(this: GrabbedObject<Self>, client, state, dispatcher)`:
  if desync, parent not synchronized and `cached_update` is `Some`: take it,
  `WlSurface::apply_update(this, client, state, dispatcher, update)`.
  `wl_subsurface.rs` `SetDesync` calls it with the grabbed surface.
- `discard_presentation_feedbacks_for_backend` also walks carried children's
  `presentation_feedbacks` (recursively).

Tests:
1. `parent_commit_carries_the_child_cached_update`.
2. `child_commit_after_the_parent_commit_waits_for_the_next_parent_commit`.
3. `set_desync_applies_the_cached_update`.
4. `nested_sync_grandchild_applies_with_the_childs_captured_state`.
5. `grandchild_commit_after_the_childs_commit_waits_for_the_childs_next_commit`
   (behavior change 5).
6. `destroyed_child_in_a_parent_update_is_discarded_and_released`.
7. `:7843`, `:8069` pass.

**Done when:** build and tests pass.

**Commit** (stage only this phase's files by name; message exactly):
```
Carry synchronized children's cached state in the parent update

A parent commit takes the cached update of each synchronized child and
applies it with its own; a child destroyed meanwhile is discarded and its
buffer released. A grandchild commit now waits for the child's next commit,
and set_desync runs the full commit tail for the released state.
```

---

## Phase 9 — The queue

New file `src/wayland_objects/wl_surface/commit_queue.rs` (`mod commit_queue;`;
`pub(crate) use commit_queue::{CommitQueues, flush_client};`).

```rust
pub(crate) const MAX_QUEUED_UPDATES_PER_CLIENT: usize = 256;

#[derive(Debug, Default)]
pub(crate) struct CommitQueues {
    surfaces: BTreeMap<ClientId, BTreeSet<Resolved<WlSurfaceId>>>,
    depth: BTreeMap<ClientId, usize>,
}

/// Inputs only the top-level update needs (fifo / commit timing).
#[derive(Clone, Copy, Debug)]
pub(super) struct TopLevel {
    pub(super) active_output: Option<OutputId>,
    pub(super) now: std::time::Instant,
    pub(super) output_count: usize,
}

#[derive(Debug)]
pub(super) enum Readiness {
    Ready,
    WaitSequence,
    WaitAcquire { acquire: crate::sync::AcquireSync },
    #[cfg(test)]
    WaitTestHold,
}
```

`TopLevel` is unused in this plan except for being built; add
`#[allow(dead_code)] // read by FIFO_COMMIT_TIMING_PLAN` on its fields.

`impl CommitQueues` (`pub(crate)`, depths with `saturating_sub`):
`depth(client)`, `note_enqueued(surface)`, `note_dequeued(surface, now_empty)`,
`queued_surfaces(client) -> Vec<Resolved<WlSurfaceId>>`, `has_queued(client)`,
`forget_surface(surface, count)`, `remove_client(client)`.

`State`: `pub(crate) commit_queues: crate::wayland_objects::wl_surface::CommitQueues`
after `frame_scheduler`, init `Default::default()`.

`WlSurface`: field `queue: VecDeque<ContentUpdate>`;
`ContentUpdate`: `#[cfg(test)] pub(super) test_hold: bool` (`new` sets `false`,
`merge` ORs); `WlSurface` `#[cfg(test)] pending_test_hold: bool` with
`#[cfg(test)] pub(crate) fn test_hold_next_commit(&mut self)` (copied into the
update by `capture_commit` and reset), `#[cfg(test)] pub(crate) fn test_release_head(&mut self)`
(clears `test_hold` on the head), `#[cfg(test)] pub(crate) fn test_queue_len(&self) -> usize`,
`#[cfg(test)] pub(crate) fn test_enqueue(this: &mut GrabbedObject<Self>, state: &mut State, surface: Resolved<WlSurfaceId>, update: ContentUpdate)`
(push + `note_enqueued`, no flush).

The one readiness signature (also used by `FIFO_COMMIT_TIMING_PLAN.md`):

```rust
pub(super) fn readiness(
    state: &State,
    surface: Resolved<WlSurfaceId>,
    applied_seq: u64,
    update: &ContentUpdate,
    forced: bool,
    top: Option<TopLevel>,
) -> Readiness {
    if applied_seq.saturating_add(1) < update.first_seq {
        return Readiness::WaitSequence;
    }
    let forced = forced || update.acquire_forced;
    // Phase 10: acquire check here, skipped when `forced`.
    #[cfg(test)]
    if update.test_hold {
        return Readiness::WaitTestHold;
    }
    for child in &update.children {
        if !child.surface.exists(state) {
            continue; // destroyed: discarded at apply
        }
        if state.objects.is_grabbed(child.surface.object_id()) {
            return Readiness::WaitSequence; // grabbed: try again later
        }
        let Some(c) = child.surface.try_ref(state) else {
            continue;
        };
        if child.update.last_seq <= c.dropped_through_seq {
            continue; // the child was dropped after capture: discarded at apply
        }
        match readiness(state, child.surface, c.applied_update_seq, &child.update, forced, None) {
            Readiness::Ready => {}
            other => return other,
        }
    }
    let _ = (surface, top); // used by FIFO_COMMIT_TIMING_PLAN
    Readiness::Ready
}
```

```rust
fn top_level(state: &State, surface: &WlSurface) -> TopLevel {
    TopLevel {
        active_output: surface.active_output_id(),
        now: std::time::Instant::now(),
        output_count: surface.output_membership_ids().len(),
    }
}

pub(super) fn submit(this: GrabbedObject<WlSurface>, client, state, dispatcher, update: ContentUpdate) {
    let surface = client.resolve_this(&this, state);
    let top = top_level(state, &this);
    if this.queue.is_empty()
        && matches!(readiness(state, surface, this.applied_update_seq, &update, false, Some(top)), Readiness::Ready)
    {
        WlSurface::apply_update(this, client, state, dispatcher, update);
        if state.commit_queues.has_queued(client.client_id()) {
            flush_client(client, state, dispatcher);
        }
        return;
    }
    if state.commit_queues.depth(client.client_id()) >= MAX_QUEUED_UPDATES_PER_CLIENT {
        let mut this = this;
        let id = this.id;
        content_update::discard_update(client, state, dispatcher, &mut this.applied_update_seq, update);
        drop(this);
        client.protocol_violation_disconnect(dispatcher, id.into(),
            wl_display::Error::NoMemory as u32, "too many wl_surface commits waiting");
        return;
    }
    let mut this = this;
    this.queue.push_back(update);
    state.commit_queues.note_enqueued(surface);
    drop(this);
    flush_client(client, state, dispatcher);
}

pub(crate) fn flush_client(client, state, dispatcher) {
    loop {
        let mut progressed = false;
        for surface in state.commit_queues.queued_surfaces(client.client_id()) {
            while try_apply_head(client, state, dispatcher, surface) {
                progressed = true;
            }
        }
        if !progressed { break; }
    }
}

fn try_apply_head(client, state, dispatcher, surface) -> bool {
    if !surface.exists(state) {
        state.commit_queues.forget_surface(surface, 0);
        return false;
    }
    let readiness = {
        if state.objects.is_grabbed(surface.object_id()) {
            return false; // grabbed: keep it
        }
        let Some(wl) = surface.try_ref(state) else { return false };
        let Some(head) = wl.queue.front() else {
            state.commit_queues.forget_surface(surface, 0);
            return false;
        };
        readiness(state, surface, wl.applied_update_seq, head, false, Some(top_level(state, wl)))
    };
    match readiness {
        Readiness::Ready => {
            let mut this = surface.grab(state);
            let update = this.queue.pop_front().unwrap();
            let now_empty = this.queue.is_empty();
            state.commit_queues.note_dequeued(surface, now_empty);
            WlSurface::apply_update(this, client, state, dispatcher, update);
            true
        }
        _ => false, // Phase 10 handles WaitAcquire
    }
}
```

(The empty-queue `forget_surface` inside the `wl` borrow block: compute a flag in
the block and call `forget_surface` after it, to satisfy the borrow checker.)

`WlSurface` field `dropped_through_seq: u64` (init 0): every update of this
surface with `last_seq <= dropped_through_seq` is dropped, including copies
carried in a parent's queued update.

`apply_children` (Phase 8) gains, before the `Some(mut c)` case: when
`child.update.last_seq <= c.dropped_through_seq`, release the grab, run the
discard above for that child, continue.

`WlSurface::drop_queued_updates(&mut self, client, state, dispatcher)`:
```rust
self.dropped_through_seq = self.next_update_seq;
let surface = client.resolve(self.id, state).unwrap();
let count = self.queue.len();
for u in std::mem::take(&mut self.queue) {
    content_update::discard_update(client, state, dispatcher, &mut self.applied_update_seq, u);
}
if let Some(u) = self.cached_update.take() {
    content_update::discard_update(client, state, dispatcher, &mut self.applied_update_seq, u);
}
state.commit_queues.forget_surface(surface, count);
self.latest.buffer = None;
if state.commit_queues.has_queued(client.client_id()) {
    dispatcher.dispatch_to(client.client_id(), ClientAction::FlushCommitQueues);
}
```
called from `delete_self` (before `cleanup_extension_objects`),
`unmap_due_to_parent_loss` (so also `detach_subsurface_tree` and
`wl_subsurface.destroy`) and `force_unmap_for_role_dismissal` (next to the
`cancel_blocked` call, which Phase 10 deletes).

Wiring:
- `on_commit`: the final `WlSurface::apply_update(...)` becomes
  `commit_queue::submit(this, client, state, dispatcher, update)`;
  `submit_cached_if_parent_desynchronized` also calls `submit`.
- `src/clients.rs`: `ClientAction::FlushCommitQueues` (`/// Queued commits of this client may be ready.`):
  ```rust
  FlushCommitQueues => {
      crate::wayland_objects::wl_surface::flush_client(self, state, &mut dispatcher);
      while let Some(action) = dispatcher.post_actions.pop_front() {
          action.execute(self, state, &mut dispatcher);
      }
  }
  ```
  `Close`: first line `state.commit_queues.remove_client(self.id);`.
- `discard_all_presentation_feedbacks`, `discard_presentation_feedbacks_for_backend`,
  `complete_release_callbacks_now`: also walk `self.queue` (and, for the
  backend one, carried children recursively).

Tests (`wl_surface.rs` `mod tests`):
1. `ready_update_applies_at_commit`.
2. `held_update_waits_and_later_updates_queue_behind_it` — `test_hold_next_commit`,
   commit buffer 1, commit buffer 2: `test_queue_len() == 2`; `test_release_head`
   and `ClientAction::FlushCommitQueues`: applied seq 2, `on_screen` shows buffer 2.
3. `other_surfaces_of_the_client_are_not_held`.
4. `parent_update_waits_for_the_childs_earlier_own_update`.
5. `child_own_update_waits_for_the_parent_update_that_carries_its_earlier_state`.
6. `queue_limit_disconnects_with_no_memory` — 256 held commits, then one more:
   `dispatcher.test_has_queued_action::<ClientManagerAction>(|a: &ClientManagerAction| matches!(a, ClientManagerAction::Close { id } if *id == client.client_id()))`,
   `state.commit_queues.depth(client.client_id()) == 256`.
7. `destroying_a_surface_discards_its_queued_updates` — two held buffer commits,
   `wl_surface.destroy`: `buffer_release_was_sent` for both, depth 0.
8. `destroying_a_parent_unblocks_the_childs_own_queue`.
9. `role_dismissal_drops_queued_updates` — layer surface closed with a held
   commit: queue empty, `latest` has no buffer, buffer released.
10. `client_close_clears_the_index`.
11. `destroyed_buffer_in_a_queued_update_still_shows_its_pixels`.
12. `role_destroyed_while_queued_skips_the_xdg_part`.
13. `grabbed_surface_is_not_forgotten` — call `try_apply_head` while the surface
    is grabbed: returns false, `has_queued` still true.

**Done when:** build and tests pass.

**Commit** (stage only this phase's files by name; message exactly):
```
Queue content updates per surface until they are ready

Each wl_surface gets a queue of ContentUpdates applied in order when ready,
and State tracks which surfaces have queued updates. A client with more than
256 queued updates gets no_memory and is disconnected. Only sequence
ordering and a test hold can delay an update so far.
```

---

## Phase 10 — Explicit sync on the queue

`readiness`, at the "Phase 10" mark:
```rust
if !forced
    && !update.payload.sync.acquire.is_none()
    && !update.payload.sync.acquire.is_ready_now()
{
    return Readiness::WaitAcquire { acquire: update.payload.sync.acquire.clone() };
}
```

`try_apply_head`, arm `Readiness::WaitAcquire { acquire }` (the waiter always
belongs to the queue owner `surface`):
```rust
let mut this = surface.grab(state);
if this.acquire_waiter.is_none() {
    #[cfg(test)]
    let forced_error = this.test_force_waiter_error;
    #[cfg(not(test))]
    let forced_error = false;
    let prepared = if forced_error {
        Err(std::io::Error::other("test"))
    } else {
        acquire.prepare_waiter_fd()
    };
    match prepared {
        Ok(Some(fd)) => {
            let waiter_id = crate::sync::fresh_waiter_id();
            this.acquire_waiter = Some(waiter_id);
            dispatcher.start_model(waiter_id, crate::sync::AcquireReadyWaiter::new(waiter_id, surface, fd));
        }
        Ok(None) => {} // SyncFile: polled again on the next flush
        Err(error) => {
            log::warn!("surface {surface:?}: cannot wait for its acquire point ({error}); applying without it");
            this.queue.front_mut().unwrap().acquire_forced = true;
            return true;
        }
    }
}
false
```
`WlSurface` `#[cfg(test)] test_force_waiter_error: bool` (init `false`).

`WlSurface`:
- Delete `blocked`, `blocked_waiter_id`, `install_blocked_surface`,
  `activate_blocked_if_waiter_ready`, `cancel_blocked` (and its calls in
  `unmap_due_to_parent_loss` / `force_unmap_for_role_dismissal`, which already
  call `drop_queued_updates`), `cancel_blocked_if_waiter_matches`. Rename
  `BlockedSurfaceState` → `MappedBufferState`, `activate_blocked_state` →
  `activate_mapped_state`.
- Field `acquire_waiter: Option<crate::sync::AcquireReadyWaiterId>`.
- `apply_surface_payload`: in the `Some(None)` arm delete the
  `self.cancel_blocked(client, state, dispatcher)` call (`:2556`); in the
  `Some(Some(_))` arm delete `should_block`, the install branch and its
  `cancel_blocked` call, and always `self.activate_mapped_state(next)`. Delete
  `commit_blocked` and its conditions.
- `route_frame_callbacks`, `route_presentation_feedbacks`, `set_root_position`,
  `complete_release_callbacks_now`, `discard_*_presentation_feedbacks`: delete
  the `blocked` parts.
- `pub(crate) fn acquire_wait_done(&mut self, waiter_id: AcquireReadyWaiterId, failed: bool)`:
  ```rust
  if self.acquire_waiter == Some(waiter_id) {
      self.acquire_waiter = None;
      if failed {
          if let Some(head) = self.queue.front_mut() {
              head.acquire_forced = true;
          }
          log::warn!("surface {:?}: acquire wait failed; applying without it", self.id);
      }
  }
  ```
- `drop_queued_updates`, `delete_self`, `on_client_disconnect`:
  `if let Some(id) = self.acquire_waiter.take() { dispatcher.stop_model(id); }`.
- `try_apply_head` `Ready` arm: `if let Some(id) = this.acquire_waiter.take() { dispatcher.stop_model(id); }`
  before applying.

`src/sync.rs` `AcquireReadyWaiter`: `Ready` → `dispatcher.dispatch_to(self.surface.client_id(), ClientAction::AcquireWaitDone { surface: self.surface, waiter_id: self.waiter_id, failed: false })`
then `stop_model`; `Failed` → same with `failed: true`.

`src/clients.rs`: `CancelBlockedSurface` is replaced by
`AcquireWaitDone { surface: Resolved<WlSurfaceId>, waiter_id: AcquireReadyWaiterId, failed: bool }`;
handler: `if let Some(mut s) = surface.try_grab(state) { s.acquire_wait_done(waiter_id, failed); }`
then `flush_client` and drain `post_actions` as for `FlushCommitQueues`.

Tests (`wl_surface.rs` `mod tests`; pipe = `libc::pipe`, read end wrapped in
`AcquireSync::SyncFile(Rc::new(OwnedFd))`; updates built with
`ContentUpdate::test_new` with a buffer and `payload.sync.acquire` set, queued
with `test_enqueue`):
1. `readiness_waits_for_an_unsignaled_acquire_point` — `WaitAcquire`; write one
   byte: `Ready`.
2. `readiness_waits_for_a_carried_child_acquire_point`.
3. `forced_update_ignores_its_acquire_point`.
4. `sync_file_update_waits_without_a_waiter_and_applies_once_signaled` — enqueue,
   `flush_client`: still queued, `acquire_waiter` is `None`; write to the pipe,
   `FlushCommitQueues`: applied.
5. `waiter_setup_error_forces_the_head` — `test_force_waiter_error = true`,
   enqueue, flush: applied.
6. `acquire_wait_failed_forces_the_head` — enqueue, set `acquire_waiter = Some(id)`
   (`#[cfg(test)] fn test_set_acquire_waiter`), process
   `ClientAction::AcquireWaitDone { surface, waiter_id: id, failed: true }`: applied.
7. `acquire_wait_done_with_another_waiter_id_is_ignored`.
8. `queued_explicit_sync_updates_are_not_dropped` — two enqueued updates on two
   pipes; signal the second, flush: nothing applies; signal the first, flush:
   both apply in order; after the second apply, `take_retired_buffers()`
   contains a candidate whose `buffer` is buffer 1.
9. `mapped_state_keeps_color_alpha_and_representation` (rewrite of `:8356`).
10. `client_disconnect_stops_the_acquire_waiter` (rewrite of `:8423`):
    `dispatcher.test_stop_queued(id)`.

**Done when:** build and tests pass; `rg -n "blocked" src/wayland_objects/wl_surface.rs`
finds no field, function or variant of the old blocked state.

**Commit** (stage only this phase's files by name; message exactly):
```
Wait for explicit-sync acquire points in the commit queue

An update whose acquire point has not signaled waits in its surface's queue
instead of the single blocked-buffer slot, which is removed. Updates are no
longer dropped when a newer commit arrives before the fence, and the xdg,
layer and lock parts of a commit now wait for the fence with the buffer.
```

---

## Phase 11 — Regression sweep and documentation

Tests (`wl_surface.rs` `mod tests`, with `test_hold_next_commit`):
1. `carried_update_of_a_destroyed_subsurface_role_is_discarded` — child (sync)
   commits a buffer; the parent's held update carries it; `wl_subsurface.destroy`;
   release the parent's head and flush: the child's buffer got its
   `wl_buffer.release`, the child's `on_screen` has no buffer,
   `test_latest_buffer_is_some()` is false, and the child's next own commit
   (now a root surface) applies at once.
2. `queued_cursor_offset_applies_with_its_update`.
3. `queued_xwayland_serial_applies_once_with_its_update`.
4. `queued_pointer_constraint_region_survives_unless_the_constraint_changes`.
5. `queued_lock_surface_commit_marks_mapped_on_apply`.
6. `queued_layer_surface_commit_maps_on_apply`.
7. `queued_xdg_initial_commit_sends_the_configure_on_apply`.
8. `frame_callbacks_of_a_queued_update_fire_after_it_is_shown`.
9. `presentation_feedback_of_a_destroyed_surface_queue_is_discarded`.

Docs: `ARCHITECTURE.md` `## 28. Commit queue` after section 27: check /
capture / apply, `LatestCommitted` and the other request-time fields, sequence
rule and `discard_update`, synchronized children, role epoch, explicit sync,
limits, the eight behavior notes. Manual check: a Vulkan app with explicit sync
(`vkcube`), resize while running; no dropped or out-of-order frames, no warnings.

**Done when:** build and tests pass; doc written.

**Commit** (stage only this phase's files by name; message exactly):
```
Add commit queue regression tests and document the design

Cover queued updates of destroyed subsurfaces, cursor offsets, Xwayland
serials, pointer constraints, lock and layer surfaces, xdg initial commits,
frame callbacks and presentation feedback. ARCHITECTURE.md gains section 28
on capture, apply, sequencing, synchronized children and explicit sync.
```
