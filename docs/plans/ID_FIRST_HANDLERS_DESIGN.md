# Design Doc: ID-First Wayland Object Handlers (Eliminating `Grab`, `GrabbedObject`, and `PostAction`)

> [!NOTE]
> Status: Finalized after 3 review rounds plus a fresh independent cold review against `wip` (`ee44735`) — ready for your approval before drafting Milestone M1's plan.

## 1. Goals and Non-Goals

### Goals
- **Eliminate `Grab`, `GrabbedObject`, `ValueOrEmpty::Grabbed*`, `with_ungrabbed`, and `is_grabbed` completely** from the compositor, along with `Box<IndexMap>` and the `unsafe` raw-pointer anchor inside `IndexMap`.
- **Eliminate the entire re-entrancy panic and invisible-object hazard class** (including the `active_output_id` hazard during `wl_surface` commit documented in [GRAB_REVIEW.md](file:///home/sebastien/travaux/tema/docs/reviews/GRAB_REVIEW.md) and the 22 defensive `is_grabbed` workarounds): every live object remains present inside `state.objects` at all times, so helpers and iterators always observe a complete object map.
- **Make compile-time borrow checking enforce exclusivity** across all Wayland request handlers, disconnect hooks, and cross-object helpers, using typed `Resolved<Self::Id>` handles, short sequential borrows, and safe `IndexMap::get_disjoint_mut` when two objects genuinely require simultaneous mutable access without touching `State`.
- **Separate arena storage (`Object`) from Wayland client protocol objects (`WaylandObject`)** so internal XWayland/test objects (`XToplevel`, `XSelectionSourceObject`, test mocks) no longer carry fake `WaylandId(0)` or no-op Wayland request handlers, and `Client` statically rejects non-Wayland objects at insertion time.
- **Eliminate `PostAction`** once `Grab` is gone by replacing all 11 grab-workaround post-actions with direct calls placed at the appropriate post-update / post-`delete_id` points.
- **Land incrementally** through a temporary dual-dispatch bridge so every milestone compiles cleanly, passes the full test suite, and stays reviewable without a 170-file big-bang flip.

### Non-Goals
- **Splitting `State` into `objects` vs `WorldState`:** Out of scope. We keep `State` intact and rely on short scoped borrows, batched commit scopes in `wl_surface`, and `IndexMap::get_disjoint_mut`.
- **Changing Wayland protocol behavior or wire parsing:** Every protocol handler must remain behaviorally identical (except that re-entrant lookups of an active object now succeed instead of panicking or needing `is_grabbed` skips).
- **Refactoring `wl_surface.rs` into submodules or splitting `drm.rs`:** Orthogonal to this design; keep `wl_surface` migration focused strictly on replacing `Grab`/`GrabbedObject`/`with_ungrabbed`.
- **Changing `wayland-scanner` or generated `ObjectWithId`/`IdToObject` contracts:** All 198 generated `ObjectWithId`/`IdToObject` impls stay unchanged; only the 2 `EventWriter` methods in `src/protocol.rs` that import `Object` and call `.id()` are updated to `WaylandObject::wayland_id` in M7 (regenerating `src/protocol_generated.rs`).

---

## 2. Architecture

### 2.1 Trait Split: `Object` vs `WaylandObject`

Today `Object` conflates two distinct roles:
1. **Arena-stored objects** living in `state.objects: IndexMap<ObjectId, Box<dyn Object>>` (166 real Wayland objects + 32 `fake_obj!` stubs + `XToplevel` + `XSelectionSourceObject` + 2 unit-test structs).
2. **Client-owned Wayland protocol objects** that live in both `client.objects` and `state.objects`, carry a real `WaylandId` (`ObjectWithId`), handle wire requests, and run client-disconnect cleanup.

In the target architecture:

- **`Object`** is a minimal, object-safe storage/erasure trait for anything stored in `state.objects`:
  - Type-erased downcasting (`as_any`, `as_any_mut`, `into_any`).
  - Optional role projection (`as_toplevel`, `as_toplevel_mut`) used by both `XdgToplevel` and `XToplevel`.
  - **No Wayland ID, no request handler, no disconnect hook, and no `ObjectDynExt::call_on` bridge.**
- **`WaylandObject: Object + ObjectWithId`** defines the Wayland protocol object contract:
  - `wayland_id(&self) -> WaylandId` (protocol ID assigned at creation; named `wayland_id` rather than `id` to avoid `E0034` ambiguity with `Object::id` during M1–M6 and to match `Resolved::wayland_id()`).
  - `on(id: Resolved<Self::Id>, client: &mut Client, state: &mut State, request: RawRequest, dispatcher: &mut ClientDispatcher) -> RequestResult where Self: Sized`.
  - `on_client_disconnect(id: Resolved<Self::Id>, client: &mut Client, state: &mut State, dispatcher: &mut ClientDispatcher) where Self: Sized` (default no-op).

### 2.2 Function-Pointer Dispatch via `ClientObjectEntry`

Because `WaylandObject::on` and `WaylandObject::on_client_disconnect` are associated functions taking `Resolved<Self::Id>` (no `self` receiver), the compositor does not need to move or borrow the object out of `state.objects` before dispatching:

- `Client::insert_object<O: WaylandObject>` statically enforces that only Wayland objects enter a client's object table, reads `object.wayland_id()`, inserts it into `state.objects`, and stores two plain function pointers (`on_fn`, `disconnect_fn`) directly in `ClientObjectEntry` alongside `object_id` and `type_id`.
- Each function pointer is instantiated from a generic trampoline parameterized on `O: WaylandObject` that reconstructs `Resolved::new(client_id, O::Id::from(wayland_id), object_id)` and invokes `O::on` or `O::on_client_disconnect`.
- **Request dispatch** reads `(object_id, on_fn)` from `client.objects`, checks liveness in `state.objects` (without holding any borrow), and calls `on_fn(...)`.
- **Client disconnect cleanup** iterates the client's collected `(wayland_id, object_id, disconnect_fn)` entries; for each entry whose `object_id` is still live in `state.objects`, it calls `disconnect_fn(...)` with `state.objects` completely intact, then removes all entries afterward.
- `State::insert_object<O: Object>` no longer depends on `Object::id()` and returns `ObjectId` directly for internal objects (`XToplevel`, `XSelectionSourceObject`, tests); `Client::insert_object` reads `O::wayland_id()` before inserting.

### 2.3 Safe Object Access & Multi-Object Mutation

- **Single-object access:** Handlers borrow `id.rref(state)` / `id.try_ref(state)` / `id.ref_mut(state)` / `id.try_ref_mut(state)` strictly around the lines that read or mutate fields of `Self`, copy out any small `Copy` IDs/values needed, let the borrow end, and then call `state.*(...)` normally.
- **Multi-object simultaneous mutable access (pure object-only mutations):** `IndexMap` provides safe, zero-`unsafe` `get_disjoint_mut<const N: usize>(&mut self, keys: [K; N]) -> Option<[&mut V; N]>` backed by Rust's standard `[T]::get_disjoint_mut` (validating generations/variants in a pre-pass before `[T; N]::map`, rejecting duplicate/aliased indices and out-of-bounds without needing unstable `array_try_map`), plus a typed pair helper on `IndexMap<ObjectId, Box<dyn Object>>`. During M1–M6, `get_disjoint_mut` panics on `ValueOrEmpty::Grabbed` (matching `try_get_mut`).
- **Sequential short ID-first borrows for `&State`-reading paths:** Helpers that call `&State` or `&mut State` routines while coordinating 2–3 objects — notably XDG/decoration configure paths (`schedule_configure`, `send_initial_configure`, `send_configure_sequence`, `send_interactive_resize_configure*`, which call `note_published_shell_state` and `send_decoration_configure_if_needed`) — use sequential short ID-first borrows rather than holding `get_disjoint_mut` across `State` calls. Helpers that only existed to bypass a grabbed object (such as `schedule_configure_with_known_decoration`, `release_grabbed_pointer_lock`, `release_grabbed_pointer_confine`, and `begin_managed_toplevel_close_surface`) collapse back into their canonical ID-first counterparts.
- **Hot commit paths (`wl_surface`):** `apply_update` operates on its owned `ContentUpdate` and groups surface-local reads/writes into tight scopes between `state.*` calls, eliminating all 19 `with_ungrabbed` closures in `wl_surface.rs` (2 in `on_commit`, 17 in `apply_update`) and the `active_output_id` re-entrancy hazard.

### 2.4 Synchronous Self-Destruction (`delete_id`)

Today, destroying an object inside its own `on()` marks the `IndexMap` slot `ValueOrEmpty::GrabbedToRemove` and defers `Drop` until `GrabbedObject<Self>` drops at the end of `on()`.

Under ID-first dispatch:
- `client.delete_id(...)` removes the object from `client.objects` and `state.objects` synchronously and drops it immediately (`remove_or_defer` and `ValueOrEmpty::GrabbedToRemove` disappear).
- The 3 sites that currently touch `self` after `client.delete_id(...)` — `WlSurface::delete_self` (reading output membership), `WlSubsurface` destroy (reading its child surface ID), and `ZwpVirtualKeyboardV1` destroy (a dead-code `let _ = self.version;` silencer) — simply copy needed values beforehand (or drop the dead silencer).
- Only two `Drop` impls exist in `wayland_objects/` (`WlSurface::drop` queuing a thread-local SHM invalidation key, and `SharedMemory::drop` calling `munmap`); neither touches `State` or `Client`, so synchronous drop has no ordering hazard.

### 2.5 `Globals` Without `Grab`

`Globals` (`src/globals.rs`) is the only non-object consumer of `Grab` in the codebase. All 72 `Global::bind` implementations (67 production + 5 unit-test) are read-only with respect to `self` (unit structs or immutable `Copy` IDs such as `OutputId`, `SeatId`, `DrmId`).
- Change `Global::bind(&mut self, ...)` to `Global::bind(&self, ...)`.
- Store `Rc<dyn Global>` in plain `IndexMap<GlobalSlotId, Rc<dyn Global>>`.
- Keep `Globals::insert(&mut self, global: Box<dyn Global>) -> GlobalName` converting via `Rc::from(global)` internally so the production `::new()` global constructors do not need to change return types.
- `wl_registry.bind` clones the `Rc<dyn Global>`, releases the map borrow, and calls `global.bind(...)` with `&mut State` (and `wl_fixes` unit tests switch from `try_grab_global` to liveness/read lookup) — eliminating `try_grab_global` and `Box<IndexMap>` from `Globals`.

### 2.6 Incremental Dual-Dispatch Migration Bridge (Zero 166-File M7 Rewrite)

To avoid both a 170-file flag-day change and a second 166-file cleanup rewrite in M7 (while respecting Rust's trait coherence rules):

- **During Milestones M1–M6:**
  - `WaylandObject: Object + ObjectWithId` defines `wayland_id(&self) -> WaylandId`, `on(id: Resolved<Self::Id>, ...)`, and `on_client_disconnect(id: Resolved<Self::Id>, ...)`.
  - `Object` temporarily retains `fn id(&self) -> WaylandId` (for unmigrated objects, `State::insert_object`, and `protocol_generated.rs`), plus two default bridge methods returning `Option<IdOnFn>` and `Option<IdDisconnectFn>` (defaulting to `None`).
  - Legacy `Object::on` defaults to `unreachable!()`; legacy `Object::on_client_disconnect` defaults to `assert!(self.id_disconnect_fn().is_none(), ...)` so any missed direct test call to `.on_client_disconnect(...)` on a migrated object fails loudly instead of silently skipping cleanup.
  - A single declarative macro `impl_object_for_wayland!` in `src/object.rs` (with a `toplevel` arm for `XdgToplevel`) generates the `impl Object for T` bridge for every migrated type: forwarding `Object::id` to `WaylandObject::wayland_id`, returning `Some(dispatch_wayland_on::<T>)` / `Some(dispatch_wayland_disconnect::<T>)`, and overriding `as_toplevel`/`as_toplevel_mut` where requested.
  - `Client` request dispatch, `Client` disconnect cleanup, and unified **test request-dispatch and test disconnect helpers** check `id_on_fn()` / `id_disconnect_fn()` first and run them **without grabbing**; unmigrated objects fall back to the legacy `Grab` path.
  - Every migrated milestone also updates any direct test `.grab()` / `.on()` / `.on_client_disconnect()` callers (including those outside `src/wayland_objects/`) that touch the objects migrated in that milestone, as well as any internal `Object::id()` calls on migrated types (replacing them with `WaylandObject::wayland_id()`). To keep parallel milestones M2–M4 strictly file-disjoint, M1 routes all cross-milestone test dispatch sites (tests in one milestone's file that dispatch requests onto objects owned by another milestone) through the unified dual-dispatch test helper upfront.
- **In Milestone M7 (Final Cleanup):**
  - Once all 166 real Wayland objects and 32 `fake_obj!` stubs use `WaylandObject` + `impl_object_for_wayland!`, updating **the single `impl_object_for_wayland!` macro** in `src/object.rs` removes `Object::id`, `id_on_fn`, and `id_disconnect_fn` across all 198 protocol types in one 5-line edit — **zero edits to the 166 `wayland_objects/*.rs` files**.
  - `Client::insert_object` is tightened to `O: WaylandObject`, storing `on_fn`/`disconnect_fn` directly in `ClientObjectEntry`; `src/protocol.rs` switches its 2 `EventWriter` methods to `WaylandObject::wayland_id` and regenerates `src/protocol_generated.rs`; `State::insert_object` simplifies to return `ObjectId`; and `Grab`, `GrabbedObject`, `ValueOrEmpty::Grabbed*`, `remove_or_defer`, `with_ungrabbed`, `is_grabbed`, `Box<IndexMap>`, and all `unsafe` in `IndexMap` are deleted.

### 2.7 Post-Migration `PostAction` Removal (M8)

All 11 `impl PostAction` types (`RefreshLockFocus`, `PostXdgPopup`, `PostWlSurface`, `PostXdgToplevel`, `SyncPublishedShellState`, `DismissOrphanedPopups`, `RevertUnnegotiatedDecoration`, `RecheckPointerLock`, `RepositionInputPopups`, `FocusFullscreenWindow`, `RefreshIdleInhibition`) were introduced so focus picking, popup dismissal, decoration/shell sync, IME repositioning, and idle-inhibit checks could run after a grabbed object returned to `state.objects`.

- Keeping `PostAction` intact during M1–M7 preserves exact end-of-request ordering while `Grab` is being removed.
- In M8 (once `Grab` is completely deleted), `trait PostAction`, `dispatcher.post_actions`, `dispatch_post_action`, and all test `drain_post_actions` calls are removed while preserving four specific ordering and non-request invariants:
  1. **Non-request disconnect caller (`ext_session_lock_surface_v1`):** `on_client_disconnect` currently pushes `RefreshLockFocus`, which `ClientAction::Close` never drains (focus recovery already runs after full object/seat teardown in `Close` and `ExtSessionLockV1::on_client_disconnect`). M8 removes this dead dispatch instead of calling `refresh_scene_focus` mid-disconnect while sibling objects are still live.
  2. **Non-request configure callers (`SyncPublishedShellState`):** Inlining `capture::note_window_state` directly into `note_published_shell_state` (taking `&mut State`) also eliminates the two redundant manual `capture::note_window_state` workarounds in `clients.rs` (`reconfigure_mapped_toplevel` and `InteractiveResizeConfigure`).
  3. **FIFO ordering of `RevertUnnegotiatedDecoration` vs `CommitTail` in `WlSurface::on_commit`:** Today `queue_deferred_decoration_revert` pushes `RevertUnnegotiatedDecoration` onto `post_actions` *before* `commit_queue::submit` pushes `apply_update` follow-ups, so FIFO drain runs decoration revert **before** `FocusNewToplevel` / `PlaceDialog` / `RecheckPointerLock` / etc. To preserve exact FIFO order, `on_commit` captures the pending decoration revert at the top, passes a caller-owned `CommitTail` into `commit_queue::submit` (which populates `CommitTail` without draining yet), then runs `RevertUnnegotiatedDecoration` **after** `submit` returns (whether `submit` flushed immediately or queued) and **before** draining `CommitTail`. On validation-error early returns before `submit`, the client is already disconnected via `protocol_violation_disconnect`, so skipping the revert on those error paths is safe (and explicitly noted).
  4. **Commit-queue flush tail & post-`delete_id` ordering (`wl_surface`):** `apply_content` / `apply_update` follow-ups (`RecheckPointerLock`, `ContentTypeChanged`, `RefreshLockFocus`, `PlaceDialog`, `FocusNewToplevel`, `ToplevelDragMapped`, `FocusSuccessorAfterClose`, `CancelTiledDrag`, `DetachToplevelDrag`, `RepositionInputPopups`) are collected into a small typed local `CommitTail` (not a global boxed trait queue) populated across the `commit_queue::flush_client` loop and drained by its caller — covering all 4 `commit_queue` entry points: `WlSurface::on_commit`, `WlSurface::submit_cached_if_parent_desynchronized` (called from `wl_subsurface::SetDesync`), `ClientAction::FlushCommitQueues`, and `ClientAction::AcquireWaitDone`. This guarantees follow-ups run strictly after `apply_commit_role_changes`, `confirm_root_surface_mapped`, `relayout_dirty_workspaces`, `capture::map_window`, and `request_outputs`. In `WlSurface::delete_self`, `ClearFocusAfterDestroy` and `RefreshIdleInhibition` run directly **after** `client.delete_id(...)` (keeping `leave_destroyed_surface_focus` before `delete_id`).

---

## 3. Decisions and Trade-Offs

| ID | Decision | Alternatives Rejected & Why |
|---|---|---|
| **D1** | Pass **`Resolved<Self::Id>`** directly to `WaylandObject::on` and `on_client_disconnect`. | **`ObjectHandle<Self>`:** Duplicate wrapper — all 198 protocol types already implement `ObjectWithId`, and every `State`/`Seat`/`Capture`/`Tiling` API already takes `Resolved<K>`. Passing `Resolved<Self::Id>` avoids conversions and carries `ClientId` + typed protocol IDs.<br>**Raw `ObjectId`:** Loses compile-time type safety and forces repetitive turbofish lookups + `WaylandId` fetches. |
| **D2** | **Split `Object` (arena item) and `WaylandObject: Object + ObjectWithId` (client object)**, using `WaylandObject::wayland_id` + `impl_object_for_wayland!` during transition and `ClientObjectEntry` fn pointers in the final architecture. | **Single `Object` trait with 4 dummy `Id` newtypes:** Keeps fake `WaylandId(0)` and no-op `on()` on `XToplevel` and `XSelectionSourceObject`, and fails to prevent inserting non-Wayland objects into a `Client`.<br>**Hand-written `impl Object` bridge in all 166 files + same `id()` name:** Causes `E0034` ambiguity during M1–M6 and forces a second 166-file edit in M7. |
| **D3** | **Pure ID-first + safe `IndexMap::get_disjoint_mut` + sequential short borrows for `&State` paths + batched commit scopes in `wl_surface`** (keeping `State` unsplit). | **Splitting `State` into `objects` + `WorldState`:** Invasive repo-wide churn across thousands of `state.*` accesses, and still cannot help whenever a helper looks up another object in `state.objects`.<br>**`RefCell<Box<dyn Object>>` per slot:** Trades `Grab` panics for `RefCell` borrow panics — keeps the exact same runtime re-entrancy hazard class. |
| **D4** | **Incremental dual-dispatch bridge (M1–M6) → final `Grab` deletion (M7) → `PostAction` removal (M8).** | **Big-bang signature flip across all 170 types first:** Huge noisy first PR that still requires temporary `grab()` calls and all the same cleanup milestones afterward.<br>**Inlining `PostAction` during M1–M6:** Mixes ordering-sensitive behavior changes with mechanical grab removal; separating M8 makes every ordering check explicit and easy to review. |
| **D5** | **Synchronous drop at `client.delete_id`** (pre-copying needed fields at the 2 live sites and dropping the 1 dead `self.version` silencer). | **Deferring object drop until end of request:** Unnecessary complexity; no `Drop` impl in `wayland_objects/` touches `State` or `Client`. |
| **D6** | **Convert `Globals` to `bind(&self)` + `Rc<dyn Global>`** (converting `Box<dyn Global>` inside `Globals::insert`) in M1. | **Keeping `Grab` solely for `Globals`:** Blocks deleting `Grab`, `Box<IndexMap>`, and `unsafe` from `IndexMap`.<br>**Changing all 66 global constructors to return `Rc<dyn Global>`:** Unnecessary boilerplate across 66 files when `Globals::insert` can convert `Box` → `Rc` in one place. |
| **D7** | **Regenerate `src/protocol_generated.rs` in M7** by switching `src/protocol.rs`'s 2 `EventWriter` methods from `Object::id` to `WaylandObject::wayland_id`. | **Keeping `fn id(&self)` on `Object` permanently:** Forces `XToplevel`, `XSelectionSourceObject`, and test mocks to keep fake `WaylandId(0)` boilerplate forever. |

---

## 4. Open Questions

None — all architectural choices (D1–D7, including M8 `PostAction` removal) are settled.

---

## 5. Milestones

> **Exact protocol coverage:** `1` (M1 canary) + `48` (M2) + `54` (M3) + `25` (M4) + `35` (M5) + `3` (M6) = **166 real Wayland objects**, plus **32** `fake_obj!` stubs in M1 = **198** total protocol interfaces.
>
> **Dependency structure:** `M1` is the foundation. Once `M1` lands, **`M2` is 100% independent of `M3` and `M4`**, and **`M3` and `M4` are independent** (disjoint protocol directories and disjoint `clients.rs` helpers; M3 touches only the fractional-scale helper on `wl_surface`). `M5` builds on `M1` (recommended after `M3`/`M4` to minimize `clients.rs` merge overlap). `M6` (`wl_surface`) depends on `M5` so role commit hooks are already ID-first. `M7` depends on `M2`–`M6`. `M8` depends on `M7`.

### M1 — ID-First Foundation, Dual-Dispatch Bridge, Safe Disjoint Borrows & `Globals` Un-Grabbing
- **Delivers:**
  - `WaylandObject` trait (`wayland_id`, `on`, `on_client_disconnect`), `impl_object_for_wayland!` bridge macro, and conflict-free dual-dispatch bridge in `Client` (request dispatch + disconnect cleanup, with legacy `Object::on_client_disconnect` asserting `self.id_disconnect_fn().is_none()`).
  - Unified test request-dispatch and test disconnect helpers, migrating shared cross-subsystem test dispatchers (including `capture`'s shared `test_dispatch`) and the 5 cross-milestone test dispatch sites (`ext_data_control_device_v1`, `zwlr_data_control_device_v1`, `zwp_linux_dmabuf_v1`, `xwayland_shell_v1`, and `wl_surface` M3/M4-object tests) onto the dual-dispatch helper so M2, M3, and M4 stay strictly file-disjoint.
  - Safe, zero-`unsafe` `IndexMap::get_disjoint_mut` and typed pair lookup.
  - `Globals` migrated off `Grab` (all 72 `Global::bind(&self)` impls — 67 production + 5 unit-test, `Globals::insert` converting `Box<dyn Global>` → `Rc<dyn Global>`, `wl_registry` using `Rc::clone` and `wl_fixes` unit tests updated off `try_grab_global`).
  - All 32 `fake_obj!` stubs and 1 canary protocol object with requests, `delete_id`, `on_client_disconnect`, and unit tests (`zwp_idle_inhibitor_v1`) migrated end-to-end proving request dispatch, disconnect cleanup, self-destruction, and test dispatch.
- **Depends on:** None.
- **Leaves out:** Migrating the remaining 165 real Wayland objects and deleting `Grab`.

### M2 — Zero-Grab Leaf Subsystems: Capture, Foreign Toplevels, Input, Seat, IME, Virtual Input & Idle (48 objects)
- **Delivers:**
  - Full `WaylandObject` ID-first migration (request handlers, disconnect hooks, and unit-test dispatch/disconnect sites) for:
    - Capture & foreign toplevels (13): `ext_image_*`, `ext_output_image_*`, `ext_foreign_toplevel_*`, `zwlr_screencopy_*`, `zwlr_foreign_toplevel_*`.
    - Input, seat, IME, virtual input, idle (excluding M1's `zwp_idle_inhibitor_v1` canary), cursor shape & pointer warp (35): `wl_seat`, `wl_pointer`, `wl_keyboard`, `wl_touch`, `zwp_input_*`, `zwp_text_input_*`, `zwp_virtual_keyboard_*` (dropping its dead post-`delete_id` `self.version` silencer), `zwlr_virtual_pointer_*`, `zwp_pointer_*`, `zwp_relative/locked/confined_pointer_*`, `zwp_keyboard_shortcuts_*`, `zwp_idle_inhibit_manager_v1`, `ext_idle_*`, `ext_transient_seat_*`, `wp_cursor_shape_*`, `wp_pointer_warp_v1`.
  - Conversion of grab-workaround input helpers (`release_grabbed_pointer_confine`, `release_grabbed_pointer_lock`), the internal `Object::id()` call in `zwp_text_input_v3`, and their non-`wayland_objects` test callers (`input/pointer_confine`, `input/pointer_lock`, `seat`).
  - Zero `clients.rs` grab changes required.
- **Depends on:** M1. (Completely independent of M3 and M4.)
- **Leaves out:** Selection/clipboard, surface extensions/color/DMA-BUF, core/output/workspace managers, shell roles, and `wl_surface`.

### M3 — Selection, Clipboard, Surface Extensions, Color Management, DMA-BUF, Presentation, Syncobj & Security Context (54 objects)
- **Delivers:**
  - Full `WaylandObject` ID-first migration for:
    - Selection & clipboard (16): `wl_data_*`, `ext_data_control_*`, `zwlr_data_control_*`, `zwp_primary_selection_*` (plus `detach_drag_offer` in `clients.rs` and XWayland selection-source test callers).
    - Surface extensions, color management, DMA-BUF & frame/buffer protocols (38): `wp_alpha_modifier_*`, `wp_color_manager_v1`, `wp_color_management_*`, `wp_color_representation_*`, `wp_commit_tim*`, `wp_content_type_*`, `wp_fifo_*`, `wp_fractional_scale_*`, `wp_image_description_*`, `wp_linux_drm_syncobj_*`, `wp_presentation*`, `wp_security_context_*`, `wp_single_pixel_buffer_manager_v1`, `wp_tearing_control_*`, `wp_viewport*`, `ext_background_effect_*`, `zwp_linux_dmabuf_*`, `zwp_linux_buffer_params_v1`.
  - Conversion of their helper grabs (`finish_icc_read`, `send_current`, and `send_preferred_fractional_scale_for_object` on `wl_surface`) plus associated test dispatch/disconnect sites.
- **Depends on:** M1. (Independent of M2; disjoint protocol modules from M4.)
- **Leaves out:** Core/output/workspace/gamma/CTM protocols, shell roles, and `wl_surface`.

### M4 — Core Protocols, Outputs, Workspaces, Gamma & CTM (25 objects)
- **Delivers:**
  - Full `WaylandObject` ID-first migration for:
    - Core Wayland (10): `wl_display`, `wl_registry`, `wl_callback`, `wl_compositor`, `wl_fixes`, `wl_region`, `wl_shm`, `wl_shm_pool`, `wl_buffer`, `wl_output`.
    - Outputs, workspaces, gamma & CTM (15): `ext_workspace_*`, `zwlr_output_*`, `zxdg_output_*`, `zwlr_gamma_*`, `hyprland_ctm_*`.
  - Conversion of all workspace/output-manager `sync`/`finish`/`send_static` and gamma invalidation grab sites (both in protocol files and `clients.rs`).
- **Depends on:** M1. (Independent of M2; disjoint protocol modules from M3.)
- **Leaves out:** Shell/role objects and `wl_surface`.

### M5 — Shell, Layer, Decoration, Session-Lock & XWayland Shell Objects (35 objects)
- **Delivers:**
  - Full `WaylandObject` ID-first migration for:
    - Core shell roles (9): `xdg_wm_base`, `xdg_positioner`, `xdg_surface`, `xdg_toplevel`, `xdg_popup`, `zwlr_layer_shell_v1`, `zwlr_layer_surface_v1`, `zxdg_decoration_manager_v1`, `zxdg_toplevel_decoration_v1`.
    - Shell satellites, session lock & XWayland shell (26): `xdg_foreign_v1`/`v2` (8), `xdg_session_*` + `xdg_toplevel_session_v1` (3), `xdg_activation_*` (2), `xdg_wm_dialog_v1` + `xdg_dialog_v1` (2), `xdg_toplevel_drag_*` (2), `xdg_toplevel_icon_*` (2), `xdg_toplevel_tag_manager_v1` (1), `xdg_system_bell_v1` (1), `ext_session_lock_*` (3), `xwayland_shell_v1` + `xwayland_surface_v1` (2).
  - Conversion of all dual/triple-object configure paths (`reconfigure_mapped_toplevel`, `send_initial_configure`, `send_configure_sequence`, `schedule_configure`, interactive resize configure) using sequential short ID-first borrows, collapsing `schedule_configure_with_known_decoration` into `schedule_configure`.
  - Conversion of role commit hooks (including the 4 role-commit grab sites inside `wl_surface`), the internal `Object::id()` call in `xdg_surface`, layer layout/dismissal, `xdg_surface`'s 3 `is_grabbed` and 2 `with_ungrabbed` workarounds, and shell/window/tiling/session/IPC/XWayland test grabs.
- **Depends on:** M1 (recommended after M3/M4 to minimize `clients.rs` merge overlap).
- **Leaves out:** `wl_surface`, `wl_subsurface`, `wl_subcompositor`, `commit_queue`, and final `Grab` deletion.

### M6 — `wl_surface`, `wl_subsurface`, `wl_subcompositor` & `commit_queue` (3 objects)
- **Delivers:**
  - Full `WaylandObject` ID-first migration for `wl_surface`, `wl_subsurface`, and `wl_subcompositor`, plus `commit_queue` and all remaining `WlSurface` grab helpers across `clients.rs`, `zwlr_layer_surface_v1` (`force_unmap_for_role_dismissal`), and `drm` (collapsing `begin_managed_toplevel_close_surface` into `begin_managed_toplevel_close_id`).
  - Batched scoped borrows and `get_disjoint_mut` (for pure parent/child surface mutations) across `apply_update`, `apply_children`, and `detach_subsurface_tree`, eliminating all 19 `with_ungrabbed` calls in `wl_surface`, the `active_output_id` re-entrancy hazard from [GRAB_REVIEW.md](file:///home/sebastien/travaux/tema/docs/reviews/GRAB_REVIEW.md), the internal `Object::id()` call in `wl_surface`, and both post-`delete_id` self-reads (`WlSurface::delete_self` and `WlSubsurface` destroy).
  - Migration of all remaining `WlSurface` / `apply_pending_tree_state` test grabs across `drm`, `seat`, `state`, `tiling`, `clients`, `input`, `scheduler`, `output_management`, `ipc`, `session`, `window`, and `xwayland/xwm` so **zero** production or non-`IndexMap` test `.grab()` / `GrabbedObject` uses remain anywhere in the repository.
- **Depends on:** M5 (role commit hooks already ID-first).
- **Leaves out:** Deleting the now-unused `Grab` machinery, tightening final trait contracts, and removing `PostAction`.

### M7 — Final `Grab` Cleanup: `ClientObjectEntry` Dispatch, `Object` Slimming, Unboxing `IndexMap` & Deleting `Grab`
- **Delivers:**
  - `Client::insert_object` tightened to `O: WaylandObject`, storing `on_fn` and `disconnect_fn` directly in `ClientObjectEntry` and dispatching requests/disconnects straight from `client.objects`.
  - Flip of the single `impl_object_for_wayland!` macro in `object.rs` (zero edits across the 166 `wayland_objects/*.rs` files), `Object` slimmed to pure arena storage/erasure (`as_any`, `as_any_mut`, `into_any`, `as_toplevel`, `as_toplevel_mut`), and removal of fake `id()`/`on()` boilerplate from `XToplevel`, `XSelectionSourceObject`, and test mocks.
  - Regeneration of `src/protocol_generated.rs` after updating `src/protocol.rs`'s 2 `EventWriter` methods to `WaylandObject::wayland_id`, plus updating the 1 `capture` test helper calling `.id()` on `&Box<dyn Object>`.
  - `State::insert_object` simplified to return `ObjectId` across its call sites (~27 mostly-test files).
  - Complete deletion of the temporary dual-dispatch bridge, `ObjectDynExt::call_on`, all 19 remaining dead `is_grabbed` guards (after M5 removes `xdg_surface`'s 3), `with_ungrabbed`/`with_ungrabbed_mut`, `Grab`, `GrabbedObject`, `ValueOrEmpty::Grabbed*`, `remove_or_defer`, `Box<IndexMap>` (replaced by plain `IndexMap`), and the last `unsafe` block in `IndexMap`.
- **Depends on:** M2, M3, M4, M5, M6.
- **Leaves out:** Removing `PostAction` (isolated in M8 for clean ordering verification).

### M8 — Inline and Delete `PostAction`
- **Delivers:**
  - Audit and replacement of all 11 `impl PostAction` types (`RefreshLockFocus`, `PostXdgPopup`, `PostWlSurface`, `PostXdgToplevel`, `SyncPublishedShellState`, `DismissOrphanedPopups`, `RevertUnnegotiatedDecoration`, `RecheckPointerLock`, `RepositionInputPopups`, `FocusFullscreenWindow`, `RefreshIdleInhibition`) per §2.7's ordering and non-request invariants — removing the dead `RefreshLockFocus` dispatch in `ext_session_lock_surface_v1::on_client_disconnect`, collapsing the redundant `capture::note_window_state` calls in `clients.rs`, running `RevertUnnegotiatedDecoration` after `commit_queue::submit` and strictly before draining `CommitTail` (preserving FIFO order), draining a caller-owned `CommitTail` across all 4 `commit_queue` entry points (`on_commit`, `submit_cached_if_parent_desynchronized`, `FlushCommitQueues`, `AcquireWaitDone`), and running `ClearFocusAfterDestroy` / `RefreshIdleInhibition` right after `client.delete_id`.
  - Complete deletion of `trait PostAction`, `dispatcher.post_actions`, `dispatch_post_action`, and all test `drain_post_actions` calls.
- **Depends on:** M7 (zero `Grab`s left anywhere).
- **Leaves out:** Nothing — full architecture goal achieved.
