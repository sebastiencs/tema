# Grab review

Non-test grab sites: 168. Necessary: 61. Unnecessary: 106. Risk: 1. Unclear: 0.
Test code was skipped. Each section below is one reviewer report; samples from every group were checked against the code.

# wl_surface

### Summary
files reviewed: 2, grab sites (non-test): 11, necessary: 7, unnecessary: 3, risk: 1, unclear: 0

Everything after `mod tests` (wl_surface.rs:4743) and the two `#[cfg(test)]` helpers just before it
(`test_commit_null_buffer`, `test_commit_new_buffer`, grabs at 4696-4736) were skipped.
Note: `IndexMap::try_grab` returns None only for Empty/GrabbedToRemove and PANICS on an already
grabbed slot (indexmap.rs:298-313), same as `try_get_mut`, so swapping `try_grab` for `try_ref_mut`
keeps the same None/panic behaviour.

### Findings

#### src/wayland_objects/wl_surface/commit_queue.rs:311 — UNNECESSARY
Object: WlSurface (`surface.grab(state)` in the `Readiness::WaitAcquire` arm of `try_apply_head`).
What the code does with it: reads/writes `this.acquire_waiter`, `this.test_force_waiter_error`
(test cfg), `this.queue.front_mut().unwrap().acquire_forced = true`. In between it calls
`acquire.prepare_waiter_fd()`, `fresh_waiter_id()` and `dispatcher.start_model(..)`; none of them use
`state` (start_model only queues an action: runner.rs:243/214).
Why: mutation of the object alone, no State access while it is held. The surface was just confirmed to
exist (`try_ref` at line 282).
Suggested change: `let this = surface.ref_mut(state);` (or `try_ref_mut`) instead of `grab`.

#### src/wayland_objects/wl_surface.rs:2890 — UNNECESSARY
Object: child WlSurface (`child_id.try_grab(state)` in `apply_tree`).
What the code does with it: `child.subsurface_object()`, `child.current_subsurface_position()` (reads),
then `child.subsurface.as_mut().current_position = *position` (write). No `state` use while held.
Why: mutation only, no concurrent State access.
Suggested change: `let Some(child) = child_id.try_ref_mut(state) else { continue };` (drop the `mut`).

#### src/wayland_objects/wl_surface.rs:3286 — UNNECESSARY
Object: ZwlrLayerSurfaceV1 (`layer_surface_id.grab(state)` in `on_commit`).
What the code does with it: `layer_surface.take_commit_capture(kind)`. That function
(zwlr_layer_surface_v1.rs:644) takes only `&mut self` and `kind`, no State.
Why: mutation only. (The xdg sibling at 3279 does need State: `take_commit_capture(state, kind)`, so
it stays a grab.)
Suggested change: `let capture = layer_surface_id.ref_mut(state).take_commit_capture(kind);`

#### src/wayland_objects/wl_surface/commit_queue.rs:296 (via `WlSurface::apply_update`, wl_surface.rs:3390) — RISK (low likelihood)
Object: WlSurface, grabbed and handed to `apply_update` by value (needed: it uses `with_ungrabbed*`).
What the code does with it: `apply_update` holds `this` grabbed for most of its body. Most State
helpers are correctly wrapped in `client.with_ungrabbed(..)`, but these are called with `this` still
grabbed:
- wl_surface.rs:3473 `request_outputs_for_rects` (blur bounds changed), 3603 `request_outputs_for_rects`
  (moved), 3737 `request_outputs_for_rect`, 3740 `request_active_output`.
Why: chain `request_outputs_for_rect(s)` (drm.rs:6476/6487) -> `State::primary_output_for_rect(rect, None)`
(state.rs:5026, only when no output intersects the rect) -> `active_output_id()` ->
`active_output_id_for_seat(SEAT0)` (state.rs:4967) -> `from_pointer().or_else(from_focus)`;
`from_focus` does `keyboard_focus().try_ref(self)`, which panics if the keyboard-focused surface is
the surface being committed. `request_active_output` (3740) goes through the same function. It only
reaches `from_focus` when `from_pointer()` returns None, i.e. the output layout is empty (no
outputs), so the likelihood is low (plausible, not certain), e.g. a commit from the focused surface
while all outputs are gone. Other helpers called with `this` grabbed were checked and are safe:
`effective_decoration_insets_for_surface`/`toplevel_for_root` (look up the xdg toplevel role object,
not the wl_surface), `focused_window_close` and `root_surface_for_surface` (guarded by
`is_managed_window`, state.rs:3799), `visual_pointer_for_surface` (guarded by `is_grabbed`),
`capture::map_window/unmap_window`, `commit_gate::set_barrier`, `queue_global_damage`,
`apply_pointer_constraint_commit`, pointer lock/confine release.
Suggested change: wrap those four calls in `client.with_ungrabbed(this, state, |state| ..)` like their
neighbours, or compute the output ids before, or make `active_output_id_for_seat` skip a grabbed
focus surface (`is_grabbed` check, as `visual_pointer_for_surface` does).

### Notes on necessary sites (not listed individually)
- commit_queue.rs:296: needs GrabbedObject for apply_update (RISK entry above).
- wl_surface.rs:3115 `apply_children`: child grabbed for `apply_content(client, state, ..)`; parent and
  child are both grabbed then. Checked the chain (pointer-lock release, set_barrier, damage, etc.):
  all guarded or not looking up either surface.
- 3233: regrab to hand `this` back by value after `check_commit`.
- 3279, 3437, 3480 (xdg_surface) and 3413 (layer_surface): need `&mut role object` + `&mut State`;
  the wl_surface is ungrabbed via `with_ungrabbed_mut` where the callee runs.
- 4411 `detach_subsurface_tree`: child needs `unmap_due_to_parent_loss(client, state, ..)` and
  `destroy_subsurface_role(..)`; their calls (`drop_queued_updates`, `discard_update`,
  `discard_feedbacks`, `commit_gate`/`commit_queues` forget) look up only carried grandchildren
  (not grabbed) and never the grabbed parent (`self` in `delete_self`).

# Core state (clients, state, seat, tiling, window, drm, session)

### Summary
files reviewed: 7, grab sites (non-test): 39, necessary: 21, unnecessary: 18, risk: 0, unclear: 0

Notes on scope:
- seat.rs, window.rs and session.rs have no non-test grab sites (every hit is inside a `#[cfg(test)]` module).
- Non-test sites: clients.rs 31 (the `try_grab`/`grab`/`grab_object` wrapper definitions at 132/138/1539 are not counted), state.rs 5, tiling.rs 1, drm.rs 2 (excluding the already-fixed `begin_managed_toplevel_close_id`).
- Necessary (21, all in clients.rs): `with_ungrabbed`/`with_ungrabbed_mut` re-grabs (1407, 1420); `dismiss_popup_ids` `force_unmap_for_role_dismissal` (1666); `detach_drag_offer` (2065); `discard_surface_presentation_feedbacks_for_backend` (2727); workspace/output manager `sync` (3042, 3058); the two configure blocks, toplevel + xdg_surface (3241-3242, 4305-4306); `send_preferred_color_description(&mut self, &State, ..)` (3461, 3691/3697, 3746); `ZwlrGammaControlV1::invalidate` (3540); `finish_icc_read` (4247, 4264); request dispatch `obj.on(...)` by value (4371); `send_current(&mut feedback, &State, ..)` (4418); client-disconnect loop (4447).
- Client-disconnect loop (clients.rs:4447): the trait method is `Object::on_client_disconnect(&mut self, &mut Client, &mut State, &mut ClientDispatcher)` (src/object.rs:45), so a grab is required by the signature. Objects are grabbed one at a time and the others stay in the map. Whether a given impl looks itself up (for example `wl_surface.rs:4664`, which already passes `self` into `begin_managed_toplevel_close_surface`) is for the reviewers of `wayland_objects/`. I did not find a concrete self-lookup from the clients.rs side.
- request dispatch (4371): `Object::on(self: GrabbedObject<Self>, ...)` takes the object by value, so it is necessary.
- RISK: none found that I can point to concretely. Two chains I checked and that are safe: (a) `force_unmap_for_role_dismissal` -> `release_pointer_lock_for_surface` -> `warp_pointer` -> `visual_pointer_for_surface` already guards with `objects.is_grabbed` (state.rs:3301), and the warp geometry is captured before the call. (b) The configure paths (`send_tiled_*`, `send_interactive_resize_configure*`) only use `client.resolve` (client-local table) and `decoration.try_ref(state)` (a different object), so they do not look up the grabbed toplevel or xdg_surface.

### Findings

#### src/clients.rs:1280 — UNNECESSARY
Object: WlSurface. `recompute_for_wire_scale(state, scale)`.
Why: The method ignores its `_state` parameter (wl_surface.rs:2360) and only mutates `self.on_screen`. It has no other caller.
Suggested change: Drop the `_state` parameter and use `surface_id.try_ref_mut(state).is_some_and(|s| s.recompute_for_wire_scale(scale))`.

#### src/clients.rs:1647 — UNNECESSARY
Object: XdgSurface (the popup's parent). Calls `remove_popup_child(popup)`, which is `popup_children.retain(..)` (xdg_surface.rs:922).
Why: Mutation only, no State access.
Suggested change: `parent_surface_id.ref_mut(state).remove_popup_child(popup)`.

#### src/clients.rs:1655 — UNNECESSARY
Object: ZwlrLayerSurfaceV1 (the popup's parent layer surface). Calls `remove_popup_child(popup)` (zwlr_layer_surface_v1.rs:419).
Why: Mutation only, no State access.
Suggested change: `parent_layer_surface.ref_mut(state).remove_popup_child(popup)`.

#### src/clients.rs:1672 — UNNECESSARY
Object: XdgPopup. Calls `popup.dismiss(dispatcher)`: sets two flags and `send_event(.., dispatcher)` (xdg_popup.rs:238).
Why: It takes no State, so a mutable borrow through State is enough.
Suggested change: `popup.ref_mut(state).dismiss(dispatcher)`.

#### src/clients.rs:2629 — UNNECESSARY
Object: WlSurface. Calls `take_frame_callbacks()`, which is `mem::take(&mut self.on_screen.frame_callbacks)` (wl_surface.rs:4003).
Why: Mutation only, no State access.
Suggested change: `let Some(surface) = surface.try_ref_mut(state) else { continue };`

#### src/clients.rs:3419 — UNNECESSARY
Object: ExtBackgroundEffectManagerV1. Calls `send_event(&self, ..)` (clients.rs:4714 trait method).
Why: Read-only, and `let Some(manager)` is not even `mut`.
Suggested change: `manager.try_ref(state)`.

#### src/clients.rs:3600 — UNNECESSARY
Object: HyprlandCtmControlManagerV1. Calls `forget_output(output_id)`, which only removes entries from three maps (hyprland_ctm_control_manager_v1.rs:186).
Why: Mutation only, no State access.
Suggested change: `self.ref_object_mut`-style access, or `state.objects.try_ref_object_mut::<HyprlandCtmControlManagerV1>(self.object_id(ctm_manager_id))`. `Resolved<..>::ref_mut(state)` also works if a Resolved is available.

#### src/clients.rs:3631 — UNNECESSARY (minor)
Object: WlSurface, in `refresh_surface_tree_outputs`. The block reads `render_state_at`, `root_position` and `current_subsurface_position`, calls `surface_intersecting_outputs(state, ..)` (`&State`, outputs only), then mutates with `update_output_membership(next_outputs)`.
Why: The `&State` read and the `&mut obj` mutation do not need to overlap. `update_output_membership` takes only the `Vec<OutputId>` and needs no State.
Suggested change: Do the reads with `let surface_obj = surface.try_ref(state)`, compute `next_outputs` and the origin, end that borrow, then `surface.try_ref_mut(state)?.update_output_membership(next_outputs)` and `current_stack().to_vec()`. This is a low-priority change; the current code is correct as written.

#### src/clients.rs:3731 — UNNECESSARY
Object: WlSurface, in `clear_surface_tree_outputs`. Calls `update_output_membership(Vec::new())` and `current_stack().to_vec()`.
Why: Mutation only, no State access.
Suggested change: `surface.try_ref_mut(state)` in that block.

#### src/clients.rs:4274 — UNNECESSARY
Object: WlSurface (AcquireWaitDone). Calls `acquire_wait_done(waiter_id, failed)` (wl_surface.rs:4263), which has no State parameter.
Why: Mutation only, no State access.
Suggested change: `if let Some(surface) = surface.try_ref_mut(state) { surface.acquire_wait_done(waiter_id, failed); }`

#### src/state.rs:2702 — UNNECESSARY
Object: WlSurface (root), in `apply_floating_frame_origin`. Calls `set_root_position(..)`; `geometry` was already copied out beforehand.
Why: Mutation only, no State access while held.
Suggested change: `let Some(surface) = root.try_ref_mut(self) else { return false };`

#### src/state.rs:2732 — UNNECESSARY
Object: WlSurface (root), in `set_root_surface_position`. Only calls `set_root_position`.
Suggested change: `root.try_ref_mut(self)`.

#### src/state.rs:2757 — UNNECESSARY
Object: WlSurface (root), in `translate_root_surface`. Reads `root_position()`, then calls `set_root_position(..)`.
Suggested change: `root.try_ref_mut(self)`.

#### src/state.rs:2841 — UNNECESSARY
Object: WlSurface (root), in `sync_anchored_root_position`. Reads `root_position()`, compares it with `geometry.root_pos`, and calls `set_root_position(..)`.
Why: `geometry` is an owned copy, so no State access is needed while the object is held.
Suggested change: `root.try_ref_mut(self)`.

#### src/state.rs:2883 — UNNECESSARY
Object: WlSurface (root), in `sync_floating_root_position`. Same pattern as 2841.
Suggested change: `root.try_ref_mut(self)`.

#### src/tiling.rs:1510 — UNNECESSARY
Object: WlSurface (root), in the tiling apply loop. Reads `root_position()`, calls `root_geometry::build_committed_root_geometry(state: &State, root, &surface, ..)`, then `set_root_position`.
Why: Both uses of the surface are separable: the geometry builder takes `&State` and `&WlSurface`, so a shared `try_ref` works for it (it does `state.toplevel_for_root`, `state.managed_window`, `floating_frame_origin(state, ..)` and similar lookups that would hit a grabbed root). The write comes after the builder returns.
Suggested change: `let Some(surface) = root.try_ref(state) else { continue }; let prev = surface.root_position(); let Some(geometry) = build_committed_root_geometry(state, root, surface, ..) else { continue };` and then `if let Some(s) = root.try_ref_mut(state) { s.set_root_position(..) }`. This also removes the latent hazard that the builder, or anything it calls later, looks up `root` while it is grabbed.

#### src/drm.rs:8658 — UNNECESSARY
Object: WlSurface, in `collect_lock_surface_snapshots`. Calls `take_retired_buffers()`, `take_render_state_at(surface, x, y)` (wl_surface.rs:4046, no State parameter) and `current_stack().to_vec()`.
Why: Mutation only, no State access.
Suggested change: `let surface_obj = surface.try_ref_mut(state)?` (inside the block, with the early `return` kept).

#### src/drm.rs:8699 — UNNECESSARY
Object: WlSurface, in `collect_surface_snapshots`. Same calls as 8658.
Suggested change: `surface.try_ref_mut(state)`.

# xdg and shell objects

### Summary
files reviewed: 17, grab sites (non-test): 40, necessary: 20, unnecessary: 20, risk: 0, unclear: 0

Notes: all grab sites in xdg_activation_v1, zwlr_layer_shell_v1, wl_subcompositor, xdg_toplevel_icon_manager_v1, xdg_toplevel_drag_v1, xdg_dialog_v1, xdg_toplevel_tag_manager_v1, xdg_session_manager_v1, xdg_foreign, xdg_foreign_v2, xdg_system_bell_v1 are inside `mod tests` (the only non-test hits are `GrabbedObject<Self>` signatures and comments). Non-test sites exist only in xdg_surface (11), zwlr_layer_surface_v1 (7), wl_subsurface (7), zxdg_toplevel_decoration_v1 (8), zxdg_decoration_manager_v1 (2), xdg_popup (5).

No RISK found. The held-grab call chains I followed were already hardened: `Client::resolve` only uses `objects.contains` (true for Grabbed), `visual_pointer_for_surface` and `build_committed_root_geometry` check `is_grabbed`, and the decoration code uses `schedule_configure_with_known_decoration` so it never looks up the grabbed decoration.

### Findings

#### src/wayland_objects/xdg_surface.rs:607 — UNNECESSARY
Object: XdgToplevel (`id.try_grab(state)`) in `apply_commit_role_changes`. Calls `toplevel.set_window_geometry(..)`, a plain field store.
Why: mutation only, no State access while held.
Suggested change: `if let Some(toplevel) = id.try_ref_mut(state) { toplevel.set_window_geometry(self.current_window_geometry); }`

#### src/wayland_objects/xdg_surface.rs:613 — UNNECESSARY
Object: XdgToplevel. `set_icon(icon)`, then reads `window()` and `metadata()` into a tuple. `note_window_metadata(state, ..)` is called after the closure ends.
Why: no State use while the toplevel is held.
Suggested change: `id.try_ref_mut(state).map(|toplevel| { toplevel.set_icon(icon); (toplevel.window(), toplevel.metadata()) })`.

#### src/wayland_objects/xdg_surface.rs:635 — UNNECESSARY
Object: XdgToplevel (`id.grab(state)`). Only `reset_on_unmap()`, a field reset.
Why: mutation only.
Suggested change: `if let Some(t) = id.try_ref_mut(state) { t.reset_on_unmap(); }` (also stops the unconditional `grab` from panicking if the toplevel is gone or grabbed).

#### src/wayland_objects/xdg_surface.rs:746 — UNNECESSARY
Object: XdgToplevel (`try_grab` then `take_pending_icon()`), in `take_commit_capture`.
Why: field take only.
Suggested change: `.try_ref_mut(state).and_then(|t| t.take_pending_icon())`.

#### src/wayland_objects/xdg_surface.rs:863 — UNNECESSARY
Object: XdgToplevelSessionV1 (`session.try_grab(state)`). Only calls `send_event(Event::Restored, dispatcher)`, which is `&self`.
Why: read-only use.
Suggested change: `session.try_ref(state)` (dispatcher is separate from State).

#### src/wayland_objects/xdg_surface.rs:2481 — UNNECESSARY
Object: WlSurface (`surface_id.try_grab(state)`) in xdg_toplevel Destroy. Only `remember_closed_window_focus(close)` (field store, wl_surface.rs:858).
Why: mutation only, `close` is already computed.
Suggested change: `if let Some(surface) = surface_id.try_ref_mut(state) { surface.remember_closed_window_focus(close); }`

#### src/wayland_objects/zwlr_layer_surface_v1.rs:510 — UNNECESSARY
Object: ZwlrLayerShellV1 manager (`self.manager.try_grab(state)`). Only `unregister_surface(self.id)`, a `Vec::retain` (zwlr_layer_shell_v1.rs:62).
Why: mutation only.
Suggested change: `if let Some(manager) = self.manager.try_ref_mut(state) { manager.unregister_surface(self.id); }`

#### src/wayland_objects/zwlr_layer_surface_v1.rs:814 — UNNECESSARY
Object: WlSurface in `apply_layout`. Only `set_root_position(x, y)` then `drop(surface)` before `state.mark_root_geometry_dirty(..)`.
Why: mutation only, and the code already drops it before using State.
Suggested change: `if let Some(surface) = self.surface.try_ref_mut(state) { surface.set_root_position(..); } state.mark_root_geometry_dirty(self.surface);` (keep the call conditional on the surface existing).

#### src/wayland_objects/zwlr_layer_surface_v1.rs:1356 — UNNECESSARY (minor)
Object: XdgPopup (`popup.grab(state)`) in GetPopup. Uses `assign_layer_parent(this)` (field set), then `popup_object.xdg_surface().rref(state)` to read the xdg_surface id.
Why: the only State use is reading another object through a `Resolved` copy.
Suggested change: `let xdg = { let p = popup.ref_mut(state); (p.assign_layer_parent(this), p.xdg_surface()) };` then continue with `xdg.rref(state)`. The Err branch only uses `self.send_error`.

#### src/wayland_objects/wl_subsurface.rs:95 — UNNECESSARY
Object: WlSurface (parent). Only `remove_child_from_tree(self.surface)` (pure Vec edits, wl_surface.rs:1660).
Suggested change: `self.parent.try_ref_mut(state)` and call it.

#### src/wayland_objects/wl_subsurface.rs:116 — UNNECESSARY
Object: WlSurface (child), SetPosition. `set_subsurface_position(..)` then `drop(surface)` before `mark_root_geometry_dirty_for_surface`.
Suggested change: `try_ref_mut`, same shape.

#### src/wayland_objects/wl_subsurface.rs:137 — UNNECESSARY
Object: WlSurface (parent), PlaceAbove. `restack_child_relative(..)` is a pure stack edit (wl_surface.rs:1667); the error branch only uses `client`/`dispatcher`.
Suggested change: `try_ref_mut` and compute the bool, then send the error.

#### src/wayland_objects/wl_subsurface.rs:158 — UNNECESSARY
Same as :137, for PlaceBelow.

#### src/wayland_objects/wl_subsurface.rs:170 — UNNECESSARY
Object: WlSurface (child), SetSync. Only `set_subsurface_sync_mode(true)`.
Suggested change: `try_ref_mut`.
(The grab at :176, SetDesync, is necessary: `submit_cached_if_parent_desynchronized` takes the surface by value. :91, Destroy, is necessary: `unmap_due_to_parent_loss` and `destroy_subsurface_role` take `&mut self` plus `&mut State`.)

#### src/wayland_objects/zxdg_toplevel_decoration_v1.rs:234 — UNNECESSARY
Object: XdgToplevel in Destroy. `clear_decoration_object(this)` and `mark_decoration_revert_on_commit()` are field stores (xdg_surface.rs:1977, 1990). `client.resolve(self.id, state)` is computed inside the grab, but `resolve` only needs `&State`.
Suggested change: compute `this` first, then `self.toplevel.try_ref_mut(state)` and call both.

#### src/wayland_objects/zxdg_toplevel_decoration_v1.rs:276 — UNNECESSARY
Object: XdgToplevel in `on_client_disconnect`. Only `clear_decoration_object(decoration)`.
Suggested change: `self.toplevel.try_ref_mut(state)`.

#### src/wayland_objects/zxdg_decoration_manager_v1.rs:112 — UNNECESSARY
Object: XdgToplevel in GetToplevelDecoration. Only `assert!(set_decoration_object(..))` (field set), inside a block that touches no State.
Suggested change: `toplevel.ref_mut(state)`.

#### src/wayland_objects/xdg_popup.rs:261 — UNNECESSARY
Object: XdgSurface (popup's own, `self.xdg_surface.grab(state)`) in Destroy. Used only as `&xdg_surface` for `send_wm_base_error` (reads `xdg_wm_base()`), then dropped.
Suggested change: drop the grab. In the error branch use `self.xdg_surface.rref(state)` (after the parent check has produced a bool), or copy `xdg_wm_base()` out first.

#### src/wayland_objects/xdg_popup.rs:266 — UNNECESSARY
Object: XdgSurface (parent). `has_popup_child`, `is_topmost_popup`, `wl_surface`, `remove_popup_child` are all pure. The error branch only needs `self`/`client`/`dispatcher`.
Suggested change: `parent_surface_id.try_ref_mut(state)` (or `ref_mut`). Compute the error condition first, then send the error.

#### src/wayland_objects/xdg_popup.rs:283 — UNNECESSARY
Object: ZwlrLayerSurfaceV1 (parent). Same as :266: `has_popup_child`, `is_topmost_popup`, `surface()`, `remove_popup_child` are pure.
Suggested change: `ref_mut(state)`.

### Necessary sites (not listed individually, 20)
- xdg_surface.rs 870 and 884: `send_initial_configure` takes `&mut self` plus `&State` plus `&mut XdgSurface`. Verified the callees (`note_published_shell_state` uses `client.resolve` -> `contains`, `send_decoration_configure_if_needed` reads the decoration) do not look up the grabbed toplevel or xdg_surface.
- xdg_surface.rs 2536 (`destroy_toplevel_role(state, ..)`), 2699 and 2712 (`schedule_configure(&State, &mut xdg_surface)` after `with_ungrabbed`).
- zwlr_layer_surface_v1.rs 773 and 799: `force_unmap_for_role_dismissal(client, state, ..)`. Inside, pointer lock/confine release was checked; the warp geometry is precomputed and `visual_pointer_for_surface` guards `is_grabbed`.
- zwlr_layer_surface_v1.rs 1286 and 1293: `&mut self` plus State.
- wl_subsurface.rs 91 and 176.
- zxdg_toplevel_decoration_v1.rs 71, 75, 119, 123, 189, 193: xdg_surface and toplevel taken for `schedule_configure*` (`&mut` plus `&State`). The decoration (`self`) is already grabbed during these, which is why `update_effective_mode` uses `schedule_configure_with_known_decoration`. The revert path is safe because `clear_decoration_object` runs first (version < 2 Destroy), so `send_decoration_configure_if_needed` finds no decoration object.
- zxdg_decoration_manager_v1.rs 115: new decoration needs `initialize_negotiation(client, state, ..)`.
- xdg_popup.rs 386 (`send_configure_sequence(&mut xdg_surface, .., &State)`) and 423 (`destroy_popup_role(state, popup)` with `&mut xdg_surface` plus `&mut State`).

# Clipboard and selection

### Summary
files reviewed: 10, grab sites (non-test): 4, necessary: 0, unnecessary: 4, risk: 0, unclear: 0

All other grab hits in the assigned files (ext/zwlr data-control device, zwp primary selection device,
wl_data_offer, wl_data_device lines >=334, wl_data_device_manager, xwayland/selection_source.rs) sit
inside `#[cfg(test)]` modules and were skipped.

Side check (not a call site): the device `on(self: GrabbedObject<Self>)` handlers (zwlr/ext data-control,
zwp primary selection, wl_data_device) keep the framework-grabbed device alive while calling
`seat.publish_clipboard_selection` / `publish_primary_selection`. Those only take `&mut Dispatcher` and
enqueue `ClientAction::Refresh*`, so no map lookup happens while the device is grabbed. No problem.

### Findings
#### src/wayland_objects/zwlr_data_control_offer_v1.rs:167 — UNNECESSARY
Object: ZwlrDataControlOfferV1 (`destroy_data_control_offer`). Does only `offer_obj.clear_source()`, which is `self.source = None`.
Why: pure field mutation, no State access while held.
Suggested change: `if let Some(offer_obj) = offer.try_ref_mut(state) { offer_obj.clear_source(); }`

#### src/wayland_objects/ext_data_control_offer_v1.rs:167 — UNNECESSARY
Object: ExtDataControlOfferV1 (`destroy_ext_data_control_offer`). Only `clear_source()` (`self.source = None`).
Why: same as above.
Suggested change: `if let Some(offer_obj) = offer.try_ref_mut(state) { offer_obj.clear_source(); }`

#### src/wayland_objects/zwp_primary_selection_offer_v1.rs:129 — UNNECESSARY
Object: ZwpPrimarySelectionOfferV1 (`destroy_primary_selection_offer`). Only `clear_source()` (`self.source = None`).
Why: same as above.
Suggested change: `if let Some(offer_obj) = offer.try_ref_mut(state) { offer_obj.clear_source(); }`

#### src/wayland_objects/wl_data_device.rs:211 — UNNECESSARY
Object: WlDataSource in `set_selection`. Reads `dnd_actions()` and `toplevel_drag()`, calls `set_used(SourceUse::Selection)` (plain field store).
Between grab and drop the only other calls are `client.protocol_violation_disconnect(dispatcher, ...)`, which takes no State
(src/clients.rs:1308, only sends wl_display.error and `dispatcher.disconnect_client`). So no State access is needed while the &mut is held.
Why: mutation-only, no concurrent State access.
Suggested change: `let source_object = source.ref_mut(state);` (source was just resolved, so `ref_mut` is fine; use
`let Some(source_object) = source.try_ref_mut(state) else { return Ok(()) };` to be safe). The borrow ends after `set_used`,
before `state.seats[seat]` is used, so it compiles. The zwlr/ext data-control `set_selection` already use `try_ref_mut` for the analogous source.

# Surface-extension protocols

### Summary
files reviewed: 30 (21 contain non-test grab sites), grab sites (non-test): 47, necessary: 3, unnecessary: 44, risk: 0, unclear: 0

Necessary (not listed individually): wp_fractional_scale_manager_v1.rs:92 (`send_preferred_fractional_scale_for_object(&mut self, &State, ..)` needs &mut surface + &State; it only looks up the fractional-scale object and outputs, not the surface), zwp_linux_dmabuf_feedback_v1.rs:353 and zwp_linux_dmabuf_v1.rs:104 (`send_current(&mut feedback, &State, ..)`; it looks up the *target surface* via `device_order`, not the grabbed feedback object, so fine as long as callers do not hold that surface grabbed; clients.rs:3700 does not).
Other files in the list (cursor_shape, pointer_warp, single_pixel, fifo, commit_timer, security_context, buffer_params, color_management/tests) only grab in tests or already use ref_mut.

Common pattern: every surface setter/clearer used here (`set_*_object`, `clear_*_object`, `add_color_feedback`, `remove_color_feedback`, `set_pending_*`, `pending_viewport_mut`, `pending_sync_mut`, `queue_presentation_feedback`) takes only `&mut self` and no State. So `Resolved::try_ref_mut(state)` / `ref_mut(state)` is enough.

### Findings
(All UNNECESSARY. "Replace" = `self.surface.try_ref_mut(state)` / `surface.ref_mut(state)` in place of the grab. Where `client.resolve(self.id, state)` or other State use sits between, do it before taking the &mut borrow.)

#### wp_fractional_scale_manager_v1.rs:85 — UNNECESSARY
Object: WlSurface. Only `set_fractional_scale_object(object)`. Replace with `surface_resolved.ref_mut(state).set_fractional_scale_object(object)`. (Line 92 stays a grab.)

#### wp_fractional_scale_v1.rs:42, :60 — UNNECESSARY
Object: WlSurface. Only `clear_fractional_scale_object`. Replace with `if let Some(s) = self.surface.try_ref_mut(state)`; resolve `object` before it (already is at :42/:57).

#### wp_linux_drm_syncobj_surface_v1.rs:42 — UNNECESSARY
Only `clear_syncobj_surface_object`. `try_ref_mut`.

#### wp_linux_drm_syncobj_surface_v1.rs:53, :77 — UNNECESSARY
Object: WlSurface. Grab held across `client.resolve(timeline)` and `timeline.ref_mut(state)`, only to finally write `pending_sync_mut().acquire/release`. The timeline is only cloned out (`timeline.timeline().clone()`), so: check surface presence with `self.surface.exists(state)` (or try_ref) for the NoSurface error, resolve timeline and compute the new AcquireSync/ReleasePoint value, then `self.surface.try_ref_mut(state)` and assign. No State needed while the surface &mut is held.

#### wp_presentation.rs:101 — UNNECESSARY
Only `queue_presentation_feedback(feedback, version, None)`. `surface.ref_mut(state).queue_presentation_feedback(..)`.

#### wp_viewport.rs:39, :46, :71 — UNNECESSARY
Object: WlSurface. :39 `clear_viewport_object`; :46/:71 `pending_viewport_mut().src/dst = ..` with only `client.send_protocol_error(dispatcher, ..)` in between (no State). Use `try_ref_mut`; for SetSource/SetDestination validate the arguments first (or keep the `Option<&mut>` and write at the end), then `try_ref_mut` for the write. NoSurface error check can be `self.surface.exists(state)` first.

#### wp_viewporter.rs:76 — UNNECESSARY
`surface.grab(state).set_viewport_object(viewport)` -> `surface.ref_mut(state).set_viewport_object(viewport)`.

#### wp_linux_drm_syncobj_manager_v1.rs:93 — UNNECESSARY
`surface.grab(state).set_syncobj_surface_object(object)` -> `surface.ref_mut(state)...`.

#### wp_tearing_control_manager_v1.rs:80 — UNNECESSARY
`.grab(state).set_tearing_control_object(control)` -> `ref_mut`.

#### wp_tearing_control_v1.rs:52, :59, :77 — UNNECESSARY
:52 `set_pending_presentation_hint`; :59, :77 `clear_tearing_control_object`. `try_ref_mut`.

#### color_management/wp_color_management_surface_feedback_v1.rs:97, :125 — UNNECESSARY
Only `remove_color_feedback(this)`. In Destroy, the `Some/None` branch also calls `self.inert(client, dispatcher)` (no State); resolve `this` first, then `try_ref_mut`. :125 trivial `try_ref_mut`.

#### color_management/wp_color_management_surface_v1.rs:56, :65, :91, :110 — UNNECESSARY
Object: WlSurface. :56 `clear_color_management_surface`; :91 `set_pending_color(None)`; :110 clear. :65 (SetImageDescription) holds the grab across `resolve_or_disconnect(image_description, state, ..)` and `image.rref(state).ready_description()` (a different object) before the single write `set_pending_color(Some(..))`. Do the validation first (after an `exists` check for the inert path), then `self.surface.try_ref_mut(state).unwrap()`/`if let` for the write.

#### color_management/wp_color_manager_v1.rs:186, :196 — UNNECESSARY
`surface.grab(state).set_color_management_surface(object)` and `.add_color_feedback(object, preferred)` (preferred computed beforehand with rref). Use `surface.ref_mut(state)`.

#### wp_alpha_modifier_surface_v1.rs:39, :54, :80 — UNNECESSARY
:39 `set_pending_alpha_multiplier`; :54, :80 `clear_alpha_modifier_object` (resolve `this` before the borrow; at :54 it is currently resolved after the grab, reorder). `try_ref_mut`.

#### wp_alpha_modifier_v1.rs:79 — UNNECESSARY
`.grab(state).set_alpha_modifier_object(modifier)` -> `ref_mut`.

#### wp_color_representation_surface_v1.rs:50, :58, :73, :88, :115 — UNNECESSARY
Only `clear_color_representation_object` + `unset_pending_representation` (:50, resolve `this` before borrowing), and `set_pending_alpha_mode/coefficients/chroma` (:58/:73/:88; between grab and write there is only `client.send_protocol_error`, no State). `try_ref_mut`; keep `self.inert(..)` on the None path.

#### wp_color_representation_manager_v1.rs:119 — UNNECESSARY
`.grab(state).set_color_representation_object(representation)` -> `ref_mut`.

#### ext_background_effect_manager_v1.rs:56 — UNNECESSARY
Object: ExtBackgroundEffectManagerV1 (just inserted). Only `manager.send_event(&self ..)` alongside `background_effect_capabilities(state)`; both shared reads. Use `manager.rref(state)` (compute flags first, or both shared borrows are fine).

#### ext_background_effect_manager_v1.rs:106 — UNNECESSARY
`.grab(state).set_background_effect_object(effect)` -> `ref_mut`.

#### ext_background_effect_surface_v1.rs:40 — UNNECESSARY
Grab used only as an existence test (`try_grab(state).is_none()`). Use `self.surface.exists(state)` / `try_ref(state).is_none()`.

#### ext_background_effect_surface_v1.rs:66 — UNNECESSARY
Only `set_pending_blur_region(region)` (region snapshot is computed before the grab). `try_ref_mut`.

#### ext_background_effect_surface_v1.rs:81, :100 — UNNECESSARY
`clear_background_effect_object`. At :81 resolve `this` before borrowing. `try_ref_mut`.

#### wp_content_type_manager_v1.rs:76 — UNNECESSARY
`surface.grab(state).set_content_type_object(content_type)` -> `surface.ref_mut(state)...`.

#### wp_content_type_v1.rs:98, :105, :123 — UNNECESSARY
:98 `set_pending_content_type`; :105/:123 `clear_content_type_object`. `try_ref_mut`.

# Input, output, IPC and other protocols

### Summary
files reviewed: 44, grab sites (non-test): 27, necessary: 10, unnecessary: 17, risk: 0, unclear: 0

Notes: most grabs.txt entries for my files are in test modules or are fixtures (skipped). capture.rs:3737, ipc/server.rs, ipc/snapshot.rs, output_management.rs, input/pick.rs, pointer_warp.rs, pointer_lock.rs, pointer_confine.rs, output_scheduler.rs: all grab sites are inside test code. So IPC and capture have no non-test grabs at all.
Necessary (counted, not listed): zwlr_output_configuration_v1.rs:118 (manager.sync(client,&mut state)), zwlr_output_manager_v1.rs:48,105,128,143 (head/manager .sync(client,&mut State)), ext_workspace_manager_v1.rs:68,189,207,215 (manager/group/workspace .sync with &State + &mut self), globals.rs:371 (API definition; user is wl_registry bind, which needs &mut global + &mut State; no bind path iterates state.globals).
The sync paths were checked: group/workspace/head sync and Client::output_object_ids_for_output only look up wl_output objects and State tables, not the grabbed handle/manager, so no RISK.

### Findings
#### src/wayland_objects/ext_workspace_group_handle_v1.rs:169 — UNNECESSARY
Object: ExtWorkspaceManagerV1. Calls `manager.queue_request(..)`, which is `self.pending_requests.push(..)`.
Why: mutation only, no State access while held.
Suggested change: `if let Some(manager) = self.manager.try_ref_mut(state) { manager.queue_request(..) }` (keep the early return).

#### src/wayland_objects/ext_workspace_group_handle_v1.rs:178 — UNNECESSARY
Object: ExtWorkspaceManagerV1. Calls `manager.release_group_handle(id)` (a BTreeMap remove).
Why: mutation only.
Suggested change: `self.manager.try_ref_mut(state)` then call it; `client.delete_id(..., state, ...)` comes after the borrow ends.

#### src/wayland_objects/xwayland_shell_v1.rs:69 — UNNECESSARY
Object: WlSurface. Calls `xwayland_surface_object()`, `assign_xwayland_role()` (sets role, bump_role_epoch: plain field writes). The grab is dropped before `protocol_violation_disconnect`.
Why: only self-contained field access; no State access while held.
Suggested change: `let wl_surface = surface.ref_mut(state);` inside the block; the borrow ends before the disconnect calls (copy the booleans out first if the borrow checker complains).

#### src/wayland_objects/xwayland_shell_v1.rs:93 — UNNECESSARY
Object: WlSurface. `set_xwayland_surface_object(xsurface)` is a field assignment.
Suggested change: `surface.ref_mut(state).set_xwayland_surface_object(xsurface);`

#### src/wayland_objects/zwlr_output_head_v1.rs:164 — UNNECESSARY
Object: ZwlrOutputModeV1. Calls `mode.finish(dispatcher)`, which sets a flag and sends an event; takes no State.
Suggested change: `slot.object.and_then(|o| o.try_ref_mut(state))` then `mode.finish(dispatcher)`.

#### src/wayland_objects/zwlr_output_head_v1.rs:273 — UNNECESSARY
Object: ZwlrOutputModeV1, same as above (inside `finish`).
Suggested change: same, `try_ref_mut(state)`.

#### src/wayland_objects/zwlr_output_head_v1.rs:299 — UNNECESSARY
Object: ZwlrOutputManagerV1. Calls `manager.forget_head(output_id)` (sets a map slot to None).
Suggested change: `self.manager.try_ref_mut(state)`; `output_id` is copied out of `self` already.

#### src/wayland_objects/zwlr_output_mode_v1.rs:82 — UNNECESSARY
Object: ZwlrOutputHeadV1. Calls `head.forget_mode(self.id)` (clears a field in a Vec).
Suggested change: `self.head.try_ref_mut(state)`.

#### src/wayland_objects/ext_idle_notification_v1.rs:217 — UNNECESSARY
Object: ExtIdleNotificationV1 (loop in `on_activity`). Calls `handle_activity(dispatcher, now, inhibited)`; all of handle_activity/inhibit/arm_from/mark_idle/emit only take the global `Dispatcher`, never State.
Suggested change: `state.objects.try_ref_object_mut::<ExtIdleNotificationV1>(object_id)` (seat_id() check first). The loop already copies object_ids out and `inhibited` is a copied bool.

#### src/wayland_objects/ext_idle_notification_v1.rs:239 — UNNECESSARY
Object: ExtIdleNotificationV1 (`retire_seat`). Calls `seat_id()` and `release_deadline(dispatcher)`; no State use.
Suggested change: `try_ref_object_mut`.

#### src/wayland_objects/ext_idle_notification_v1.rs:264 — UNNECESSARY
Object: ExtIdleNotificationV1 (`evaluate`). Calls `evaluate_at(dispatcher, now, inhibited)`; no State use.
Suggested change: `try_ref_object_mut`.

#### src/idle_inhibit.rs:92 — UNNECESSARY
Object: ExtIdleNotificationV1 (`refresh`). Calls `inhibit(dispatcher)` / `resume_after_inhibition(dispatcher, now)`; no State use.
Suggested change: `try_ref_object_mut`.

#### src/xwayland/xwm/window.rs:813 — UNNECESSARY
Object: WlSurface. `set_root_position(x, y)` (two field writes). `mark_root_geometry_dirty` is called after the grab ends already.
Suggested change: `if let Some(s) = surface.try_ref_mut(ctx.state) { s.set_root_position(..) }`.

#### src/xwayland/xwm/window.rs:891 — UNNECESSARY
Object: WlSurface. `set_xwayland_shown_order(order)` (field write).
Suggested change: `surface.try_ref_mut(ctx.state)`.

#### src/xwayland/xwm/window.rs:1355 — UNNECESSARY
Object: WlSurface (`reveal`). `set_xwayland_shown(true)` (field write); `mark_root_geometry_dirty` follows after the grab.
Suggested change: `surface.try_ref_mut(ctx.state)`.

#### src/xwayland/xwm/window.rs:1365 — UNNECESSARY
Object: WlSurface (`place`). `set_root_position(..)`; the position values are computed before the grab.
Suggested change: `surface.try_ref_mut(ctx.state)`.

#### src/xwayland/xwm/window.rs:1405 — UNNECESSARY
Object: WlSurface (`hide`). `set_xwayland_shown(false)`; `damage()` follows after the grab ends.
Suggested change: `surface.try_ref_mut(ctx.state)`.
