# Whole-table object scans

29 sites outside tests that scan a client object table (or State.objects). Two reviewers; the hot-path findings were checked against the code.

# Part A (clients.rs, before ~3060)

### Summary
sites: 11 (12 scans) — EXISTING-INDEX: 3, BACK-REFERENCE: 4, TYPED-INDEX: 2, KEEP: 2, UNCLEAR: 0
Hot paths (per frame/commit/input): clients.rs:2646 output_resources_for_feedback (per presented frame, per client with wp_presentation feedbacks). Warm (per window/surface output-membership change, workspace switch): clients.rs:2995 output_object_ids_for_output.

Common fan-out note: ClientManagerAction::{OutputStateChanged, OutputRemoved, RegistryGlobalAdded/Removed, WorkspaceStateChanged, OutputHeadsChanged} are each re-dispatched to every client (clients.rs ~688-730), so every scan below runs once per client => O(all objects of all clients) per event.

### Findings

#### src/clients.rs:1276 `recompute_wire_scaled_surfaces` — KEEP
Looks for: every WlSurface of this client. Runs: only from apply_changed_wire_scale (ClientAction::SetWireScale), i.e. when an Xwayland client's wire scale changes (output scale/layout change). Scale: all surfaces of one client among all its objects; rare, one client only. Needs every surface of the client and nothing narrower exists (root_surfaces only holds roots; subsurfaces need recomputing too).
Recommendation: KEEP (rare, single client). If ever wanted: TYPED-INDEX for WlSurface. Side note: the same fn (apply_changed_wire_scale) loops `for output_id in all outputs { handle_output_state_changed }`, which is 2 whole-table scans per output (see 2967/2970), still rare.

#### src/clients.rs:2646 `output_resources_for_feedback` — BACK-REFERENCE (hot)
Looks for: this client's wl_output resources bound to `output_id` (WlOutput::matches_output). Runs: from present_feedback, handled for ClientAction::PresentationFeedbackPresented, dispatched from scheduler/presentation.rs:~180 once per (client, version) group for every presented frame that has feedbacks. So per frame per output per client that uses wp_presentation (typically every playing video/game/browser). Scale: typically 1-3 wl_output matches among hundreds to thousands of client objects (surfaces, buffers, callbacks, feedbacks themselves). Cost is O(client objects) every frame.
Recommendation: BACK-REFERENCE. Output (state.outputs entry) keeps `wl_outputs: BTreeMap<ClientId, Vec<Resolved<WlOutputId>>>` (or a SmallVec per client). Maintain: add in WlOutput bind (wl_output.rs, right after client.insert_object(state, wl_output)); remove on wl_output destruction (release request / object delete) and on client disconnect teardown; mark_removed on output removal can drop the entry. `output_resources_for_feedback` becomes `state.outputs[output_id].wl_outputs_of(self.id)` (filter still_exists). This is the same index serves the 2995 / 2967 / 2970 sites below, so build it once. Also cheaper: compute it only if any feedback in the batch exists (already true) and cache per client per call; present_feedback already calls it once per batch so only the scan itself is the cost.

#### src/clients.rs:2718 `discard_surface_presentation_feedbacks_for_backend` — KEEP
Looks for: all WlSurface of the client, then each surface drops presentation feedbacks submitted to that DRM backend. Runs: ClientAction::DiscardSurfacePresentationFeedbacksForBackend, broadcast to all clients from ClientManagerAction (udev.rs:~480) once per backend teardown (GPU unplug / session pause). Scale: all surfaces of each client; very rare. The feedbacks live inside the surfaces, no better registry exists.
Recommendation: KEEP (rare). Optional improvement if a global feedback registry (keyed by drm_id, in state or scheduler: scheduler/presentation.rs already holds `presented.feedbacks`/submission feedback lists) is available: it already discards via discard_backend_presentation_feedbacks(state, drm_id, dispatcher) in udev.rs right after; unclear whether that covers the not-yet-submitted ones, so leave as is.

#### src/clients.rs:2826 `finish_seat_data_control_devices` (zwlr) — EXISTING-INDEX
Looks for: ZwlrDataControlDeviceV1 of this client whose seat == removed seat and not inert. Runs: ClientAction::FinishSeatDataControlDevices, dispatched with dispatch_to only to clients in seats[seat].data_control_client_ids() (seats.rs:~655), once per seat removal. So already narrowed to the relevant clients, but within each client it scans the whole table. Scale: 1-2 devices in hundreds of objects; very rare event.
Recommendation: EXISTING-INDEX. `state.seats[seat].data_control_devices(self.id)` (seat.rs:806, BTreeMap<ClientId, Vec<Resolved<..>>>, already used at clients.rs:2217/2244 in the same file) returns exactly the devices of this client on this seat, which makes the `device.seat() == seat` check redundant. Caveat: the loop calls `unregister_data_control_device` on the seat while iterating, so collect first (the accessor already returns a cloned Vec). Low priority since rare.

#### src/clients.rs:2851 `finish_seat_data_control_devices` (ext) — EXISTING-INDEX
Same as above for ExtDataControlDeviceV1; replacement `state.seats[seat].ext_data_control_devices(self.id)` (seat.rs:837).

#### src/clients.rs:2897 `handle_registry_global_added` — TYPED-INDEX
Looks for: all WlRegistry of this client (to send `global` to those that were not offered the global yet). Runs: ClientAction::RegistryGlobalAdded, broadcast to every client per global creation (output hotplug, seat add, syncobj/color globals, config reload, transient seats). Scale: 1-5 registries (libs often create several) among hundreds of objects; per client; events rare but fan out to all clients.
Recommendation: TYPED-INDEX of WlRegistry per client. No narrower structure: state.globals.offers is keyed by global name (registries that were already offered), i.e. the complement of what is needed here. Simplest implementation: `Client.registries: Vec<Resolved<WlRegistryId>>` pushed when WlRegistry is created (wl_display.get_registry) and removed on registry destruction/ disconnect; or the generic per-type index in insert_object.

#### src/clients.rs:2951 `handle_registry_global_removed` — EXISTING-INDEX
Looks for: this client's registries that were offered global `name`. Runs: ClientAction::RegistryGlobalRemoved, broadcast to every client when a global is withdrawn (output unplug, seat removal, etc.). Scale: 1-5 registries per client among all objects.
Recommendation: EXISTING-INDEX. `state.globals.offers[name]` (globals.rs: note_offer / was_offered, a set of Resolved<WlRegistryId>) already is the exact set. Add an accessor `offered_registries(name) -> impl Iterator<Item=Resolved<WlRegistryId>>` and filter `registry.client_id() == self.id`; the `was_offered` check disappears. Note it iterates registries of all clients per client, so better to keep offers keyed by (name, client) (BTreeMap<GlobalName, BTreeMap<ClientId, set>>), or accept O(#registries offered) which is small. (Alternatively use the TYPED-INDEX from 2897.) Also the `is_hidden_from(global, class)` early return stays.

#### src/clients.rs:2967 `handle_output_state_changed` (ZxdgOutputV1) — BACK-REFERENCE
Looks for: ZxdgOutputV1 of this client matching `output_id`. Runs: ClientAction::OutputStateChanged (broadcast to every client; from config.rs:1892 scale changes, output_management.rs:316 apply, udev.rs:423 mode update, output config changes), plus apply_changed_wire_scale which calls it once per output. Not per frame; per output config/mode/scale/hotplug event, but fans out to every client and is followed by refresh_surface_outputs, refresh_workspace_protocols, reconfigure_mapped_toplevels, relayout_client_layer_surfaces, refresh_output_managers (each of those has its own per-client scans). Scale: 0-1 xdg_output per wl_output (1-3 total) among all objects.
Recommendation: BACK-REFERENCE: Output keeps `xdg_outputs: BTreeMap<ClientId, Vec<Resolved<ZxdgOutputV1Id>>>`, added in zxdg_output_manager get_xdg_output (ZxdgOutputV1::new), removed on destroy, client disconnect, and cleared on output removal. handle_output_state_changed then iterates `output.xdg_outputs_of(self.id)`. Also useful for handle_output_removed (clients.rs:~3466), which uses the deprecated iter_object_ids_of::<WlOutput>/<ZxdgOutputV1> in the same way (not in my list but same pattern).

#### src/clients.rs:2970 `handle_output_state_changed` (WlOutputId) — BACK-REFERENCE
Looks for: WlOutput of this client matching `output_id`. Same caller/frequency as 2967. Scale: 1 matching wl_output per (client, output) among all objects.
Recommendation: BACK-REFERENCE with the same `Output.wl_outputs: BTreeMap<ClientId, Vec<Resolved<WlOutputId>>>` described for 2646 (or implement 2970 as `self.output_object_ids_for_output(...)` which becomes index-backed). Collapse the two scans into one loop over the output's per-client lists.

#### src/clients.rs:2995 `output_object_ids_for_output` — BACK-REFERENCE (warm)
Looks for: this client's WlOutput matching `output_id`; returns Vec<Resolved<WlOutputId>>. Runs (callers, all inside per-client flows): refresh_root_surface_outputs / surface membership enter-leave loops (clients.rs:~3451, ~3653, ~3658, ~3724: once per left/entered output per surface whose output membership changed, i.e. window move/resize across outputs, map/unmap, workspace switch, fan-out via RefreshSurfaceOutputs/WorkspaceStateChanged/OutputStateChanged), replay_surface_output_for_output at wl_output bind (clients.rs:3079), ext_workspace_group_handle_v1.rs:104 (per group sync => per workspace-protocol refresh, once per group per outputs), capture.rs:3188 and :3304 (per foreign-toplevel handle output enter/leave sync, wlr toplevel management), clients.rs:~3441 (color description changed). Not per frame, but it is called inside loops (per surface x per output) so a single window drag across an output boundary or workspace switch can scan the whole table many times (N surfaces x outputs x client objects). Scale: usually 1-3 matches among hundreds-thousands of objects.
Recommendation: BACK-REFERENCE: the same Output.wl_outputs map as 2646/2970. `output_object_ids_for_output(state, id)` becomes `state.outputs.try_get(id).map(|o| o.wl_outputs_of(self.id).to_vec())`, filtered with `.exists(state)`. The 11 callers need no change. Maintenance: insert in WlOutput bind (wl_output.rs after insert_object), remove in wl_output destruction path and client teardown (client disconnect must drop all entries of that ClientId for every output); `WlOutput::mark_removed` (output removal) should drop the output's map. Disabled-output case: a wl_output bound racing withdrawal has output_id=None and must not be registered.

#### src/clients.rs:3036 `refresh_workspace_protocols` — TYPED-INDEX
Looks for: ExtWorkspaceManagerV1 of this client (0-1 normally). Runs: per client for ClientAction::OutputStateChanged, OutputRemoved, WorkspaceStateChanged (config.rs: workspace switch/move, user-triggered, can be frequent when scrolling workspaces), plus at wl_output bind (wl_output.rs:59). Scale: 0 or 1 matching object among all objects, in every client on every workspace change; most clients bind none, so it is a pure whole-table scan with empty result.
Recommendation: TYPED-INDEX. Better: EXISTING-INDEX style: keep `state.workspace_manager_clients: BTreeSet<ClientId>` / per-client `Vec<Resolved<ExtWorkspaceManagerV1Id>>`, populated when the manager is bound (ext_workspace_manager_v1 creation) and removed on destroy/disconnect; then dispatch the action only to clients that have a manager (dispatch_to), skipping the fan-out entirely, like seats.rs does for data-control. Same maintenance points as other manager registries.

#### src/clients.rs:3052 `refresh_output_managers` — TYPED-INDEX
Looks for: ZwlrOutputManagerV1 of this client (0-1 normally, clients like kanshi/wlr-randr/waybar). Runs: per client for OutputStateChanged, OutputRemoved, OutputHeadsChanged, each output/config event, and in tests. Scale: 0 or 1 match among all objects in nearly every client.
Recommendation: TYPED-INDEX (or a state-level `output_manager_clients` set, see 3036) so that clients without the manager skip the scan and the fan-out. Check zwlr_output_manager_v1.rs for an existing list of managers (the manager already has per-head child objects, so it is likely tracked somewhere; not verified) before adding a new index.

# Part B (rest of clients.rs, state.rs, xdg_foreign.rs)

### Summary
sites: 17 — EXISTING-INDEX: 3, BACK-REFERENCE: 5, TYPED-INDEX: 3, KEEP: 6, UNCLEAR: 0
(KEEP = 4446, state.rs 5298, and the 4 xdg_foreign lines.)
Hot paths (per frame/commit/input): clients.rs:3195 (reconfigure_mapped_toplevels, WorkspaceStateChanged fan-out; fires per pointer-motion step in a tiled drag), clients.rs:3363 (reconfigure_toplevels_for_roots, per tiled-resize step and per focus/activation change; single client but still the client's whole table). Everything else is per output/config event, per bind, or per request.

Fan-out note: ClientManagerAction::{OutputStateChanged, OutputRemoved, OutputHeadsChanged, OutputColorDescriptionChanged, BackgroundEffectCapabilitiesChanged, GammaControlFailed, OutputPowerChanged, WorkspaceStateChanged, LayerShellLayoutChanged} loop over `self.set` and dispatch a ClientAction to every client, so each of those handlers costs O(all clients' objects) in total.

### Findings

#### src/clients.rs:3195 `reconfigure_mapped_toplevels` — EXISTING-INDEX
Looks for: every XdgToplevel of this client (iter_resolved_of::<XdgToplevelId>), then reconfigure_mapped_toplevel skips unmapped/invisible ones.
Runs: ClientAction::OutputStateChanged, RefreshLayerSurfaces (LayerShellLayoutChanged), WorkspaceStateChanged, handle_output_removed, and test helper. WorkspaceStateChanged is dispatched from focus changes (focus.rs:133), xdg_surface map/fullscreen/etc., xdg_activation, foreign-toplevel, xwm, and from input/grab.rs:722 on every motion step of a tiled drag, and grab.rs:322/355 at drag end. Each dispatch fans out to all clients, so each runs this scan on every client.
Scale: 1..~10 toplevels (usually 1-3) among tens to thousands of objects per client (every wl_surface, buffer, region, callback, subsurface, output...). Browsers/toolkits with many objects pay most.
Recommendation: State already has `windows: BTreeMap<WindowId, WindowEntry{root_surface: Resolved<WlSurfaceId>, role_object: ObjectId}>` (window.rs:33, `window_role_object`). Iterate `state.windows` filtered by `entry.root_surface.client_id() == self.id`, take `role_object`, check it is an XdgToplevel (downcast_ref / the XdgToplevelId from object) and build the Resolved<XdgToplevelId>. That is O(windows) not O(objects), and with a per-client window list (or `window_by_root` range keyed on client) O(client windows). Verify xwayland windows have a different role_object type and are skipped. Better still: skip the scan for clients with no windows.

#### src/clients.rs:3363 `reconfigure_toplevels_for_roots` — EXISTING-INDEX
Looks for: XdgToplevels whose root surface is in the given `roots` set (filter applied after full scan of the client's objects).
Runs: ReconfigureToplevelsForRoots, sent per client by TiledResizeStep (every tiled-resize pointer step), by input/focus.rs reconfigure_activation_roots (every keyboard-focus change; old and new root only), and flush_deferred_resize_configure (clients.rs ~3346, per committed resize). Only the owning client(s) get it, but the work is still O(that client's objects) per step.
Scale: 1-2 roots wanted; scans all objects of that client.
Recommendation: `state.window_by_root: BTreeMap<Resolved<WlSurfaceId>, WindowId>` + `window_role_object(window)` gives the toplevel directly from each root: for root in roots { window_by_root.get(root) -> window -> role_object -> Resolved<XdgToplevelId> }. O(|roots|). Note the current code maps toplevel -> xdg_surface -> wl_surface -> root_surface_for_surface; a toplevel's wl_surface is its own root so window_by_root[root] is equivalent; keep the `root_surface_for_surface` check if wanting exact parity.

#### src/clients.rs:3069 `replay_surface_output_for_output` — TYPED-INDEX
Looks for: all WlSurface objects of the client whose output_membership contains output_id.
Runs: once per wl_output bind (wl_output.rs:51), i.e. at client startup per bound output (plus later hotplug binds). Cold per frame, but a client that binds late scans everything.
Scale: tens to thousands of wl_surfaces (incl. subsurfaces, cursor, DnD) among all objects; usually few matches.
Recommendation: TYPED-INDEX (wl_surface per client) is the natural fit; no existing per-client surface registry (state.root_surfaces only holds roots and is global, wrong set because membership is also kept for subsurfaces). Low priority: a client at bind time usually has few surfaces. Could use state.root_surfaces filtered by client as an approximation only if subsurfaces are not replayed, which would change behavior; do not.

#### src/clients.rs:3455 `notify_output_color_description` (surfaces part) — TYPED-INDEX
Looks for: all WlSurface of the client with active_output_id() == output_id, to resend preferred color description.
Runs: OutputColorDescriptionChanged (drm.rs:6458, ICC/color change of an output), fan-out to all clients. Rare.
Scale: all surfaces of every client scanned, few matches.
Recommendation: same wl_surface typed index as 3069, or KEEP given rarity (config/ICC change). Verdict TYPED-INDEX, low priority.

#### src/clients.rs:3435 `notify_output_color_description` (color outputs part) — BACK-REFERENCE
Looks for: WpColorManagementOutputV1 whose output_id() == output_id.
Runs: same event as above, fan-out to all clients. Rare.
Scale: 0-1 per client among all objects.
Recommendation: store in Output (or a State map OutputId -> Vec<Resolved<WpColorManagementOutputV1Id>>) at get_output creation in the color management manager, remove on destroy and client disconnect (on_client_disconnect). Then dispatch only to listed objects (group by client). Rare event, so low priority.

#### src/clients.rs:3413 `send_background_effect_capabilities` — TYPED-INDEX (low) / KEEP acceptable
Looks for: ExtBackgroundEffectManagerV1 objects of the client.
Runs: BackgroundEffectCapabilitiesChanged, only on config reload when blur toggles (config.rs:1843), fan-out to all clients. Very rare.
Scale: 0-1 manager per client.
Recommendation: KEEP is defensible (config reload). If wanted: TYPED-INDEX, or a State-level Vec<Resolved<..ManagerV1Id>> maintained on bind/destroy/disconnect.

#### src/clients.rs:3478 and 3481 `handle_output_removed` (WlOutput, ZxdgOutputV1) — BACK-REFERENCE
Looks for: every WlOutput and ZxdgOutputV1 of the client (filter by iter_object_ids_of, then `matches_output(output_id)` checked per object) to call mark_removed.
Runs: ClientAction::OutputRemoved, fan-out to every client, once per output hot-unplug/disable (udev.rs remove_output_node). Rare, but it is the same shape as the CTM case just fixed.
Scale: 1 wl_output per bound output per client (often 1-4, multiplied by number of wl_output binds) among all objects; zxdg_output similarly; matches are 1 each per client per output.
Recommendation: BACK-REFERENCE. Keep in Output (or State: BTreeMap<OutputId, Vec<ObjectId>>) the ObjectIds of wl_output and zxdg_output_v1 resources bound to it; add in wl_output bind (wl_output.rs, around insert_object at line ~44) and zxdg_output_manager get_xdg_output; remove in their destroy/delete handler and in on_client_disconnect. On removal iterate that list: state.objects.try_get_mut(id).downcast_mut. Can be done once in OutputRemoved manager handler (before fan-out) instead of per client, which also removes the per-client scan. Caveat: the removal handler runs after state.outputs may be gone, so keep the map in State keyed by OutputId (not inside the Output record) or take it before removal. Also note the second scan reuses `iter_object_ids_of` which is deprecated.

#### src/clients.rs:3517 `invalidate_gamma_control_for_output` — EXISTING-INDEX
Looks for: ZwlrGammaControlV1 of the client that controls_output(output_id). Reads self.objects directly with TypeId filter (not iter_resolved_of).
Runs: OutputRemoved (via handle_output_removed, fan-out) and GammaControlFailed (drm.rs:6452, gamma apply failure, fan-out). Rare.
Scale: 0-1 per client among all objects.
Recommendation: `Output.gamma_control_object_id: Option<Resolved<ZwlrGammaControlV1Id>>` (state.rs:310, `State::gamma_control_owner(output_id)`) already names the single control that can control an output: create_gamma_control sets valid_output_id only if `gamma_control_owner(...).is_none()`, and non-owners get output_id None and are inert, so `controls_output` can only be true for the owner. Replacement: `if let Some(owner) = state.gamma_control_owner(output_id) && owner.client_id() == self.id { grab it, invalidate }`. Caveat (could not fully verify): in OutputRemoved the queued action may run after the Output record is removed from state.outputs (udev.rs:905 dispatches OutputRemoved before the record is dropped, but the ordering of dispatch vs removal depends on the dispatcher queue), in which case the lookup returns None; check by reading the order in remove_output_node, or have the manager handler capture the owner first. Also this removes the contains_object/object_id round trip.

#### src/clients.rs:3552 `send_output_power_mode` — BACK-REFERENCE
Looks for: ZwlrOutputPowerV1 of the client with output_id() == output_id.
Runs: OutputPowerChanged (output_power.rs:32, DPMS/idle on/off), fan-out to every client. Rare (minutes), but happens on every idle blank and wake.
Scale: 0 controls in almost every client (only swayidle/hypridle style tools hold one), among all objects.
Recommendation: no owner field exists (multiple controls per output allowed: test `every_control_of_the_output_gets_the_carried_mode`). Keep per-output list of control handles (State: BTreeMap<OutputId, Vec<Resolved<ZwlrOutputPowerV1Id>>>) added in get_output_power (zwlr_output_power_manager_v1.rs:66), removed on destroy/`fail`/disconnect. Then OutputPowerChanged and fail_output_power go only to listed controls' clients.

#### src/clients.rs:3572 `fail_output_power_for_output` — BACK-REFERENCE
Looks for: same ZwlrOutputPowerV1 set, to send `failed`.
Runs: handle_output_removed (fan-out per client, once per output removal). Rare.
Scale/Recommendation: same per-output control list as 3552; this one needs it in the OutputRemoved path, keyed in State by OutputId so it survives the output record's removal.

#### src/clients.rs:4446 (now ~4422-4436, client-disconnect teardown loop over `self.objects`) — KEEP
Looks for: every object of the disconnecting client, to run on_client_disconnect and remove from State.objects.
Runs: once per client disconnect. Genuinely needs every object. Confirmed. (The `removals` loop at 4446 in the current file is over seats, not objects, also fine.)

#### src/state.rs:5298 `surface_object_id_for_client` — KEEP (dead in production; delete or cfg(test))
Looks for: scans ALL of `State.objects` (every object of every client, downcast_ref::<WlSurface>) for the surface with matching client_id and surface_id.
Runs: callers traced with grep over src/: the only caller is a #[cfg(test)] test, src/wayland_objects/wl_data_source.rs:404 (`source_disconnect_clears_selection_and_refreshes_focused_client`). It has a `// TODO: Remove this` comment. No production call path.
Scale: O(all objects of all clients) but never executed outside a test.
Recommendation: KEEP only in the sense that it is not a runtime cost. Better: remove it and make the test use `client.resolve(WlSurfaceId, &state)` / the Resolved returned by insert_surface (state.insert_object already returns the handle), or mark #[cfg(test)]. If a production caller is ever added, use the per-client map: `client.object_id(surface_id)` (Client.objects lookup by WaylandId, O(log n)).

#### src/wayland_objects/xdg_foreign.rs:70,71,78,79 `exports_held` / `imports_held` — KEEP
Looks for: count of ZxdgExportedV1/V2 (and ZxdgImportedV1/V2) objects of the client, each count_objects_of scans the whole client table (4 scans per call, 2 per function).
Runs: only in xdg_foreign_v1/v2 `export`/`import` requests (xdg_foreign_v1.rs:104,165, xdg_foreign_v2.rs:104,165), as a per-client cap check. Once per export/import request, requests are rare (file dialogs, portal parenting).
Scale: client's objects, 0-few matches; negligible.
Recommendation: KEEP. If desired, the registry already used (`exports_of`, `imports_of`, `state.xdg_foreign.exports/imports`) covers live ones; the object scan exists only to count inert exported objects. A single scan for both versions would halve the cost, or a per-client counter incremented in create and decremented in destroy/inert-release would be exact. Not worth it.
