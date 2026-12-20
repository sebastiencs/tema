---
name: client-scoped-object-identity
overview: "Replace unsafe global lookups of client-local Wayland ids with a hybrid architecture: keep client scope explicit at protocol/input boundaries, store resolved compositor identity in seat/input state, and use only a few typed `State` registries where cross-cutting lookup is genuinely needed."
todos:
  - id: audit-surface-identity
    content: Replace bare `WlSurfaceId` lookups with client-scoped or resolved identity in input/focus and adjacent call paths
    status: pending
  - id: normalize-seat-state
    content: Refactor seat/input state to store `SurfaceFocus` or `ObjectId` instead of naked surface ids where later lookup is required
    status: pending
  - id: reuse-layer-registry
    content: Remove the xdg_popup layer-surface object scan by using `State::layer_surface_object_id()`
    status: pending
  - id: evaluate-xdg-registry
    content: Add a shared `(ClientId, XdgSurfaceId) -> ObjectId` registry only if state-only geometry/layout helpers still need it after identity refactors
    status: pending
  - id: remove-aggregate-scan
    content: Replace CTM manager whole-object-store scan with a dedicated aggregate state field
    status: pending
isProject: false
---

# Client-Scoped Object Identity Plan

## Goal

Make Wayland object identity correct by construction: client-local ids like `WlSurfaceId` and `WlSeatId` must never be treated as globally unique when resolving through `[/home/sebastien/travaux/my_wayland/src/state.rs](/home/sebastien/travaux/my_wayland/src/state.rs)`.

## Architecture

Adopt a hybrid model:

- Protocol/request paths use explicit client-scoped identity: `&Client`, `ClientId + protocol id`, or an already-resolved `ObjectId`.
- Long-lived input/seat state stores resolved compositor identity when possible: `SurfaceFocus` or `ObjectId`, not bare `WlSurfaceId`.
- `State` owns only narrow typed registries that are broadly useful across subsystems.

```mermaid
flowchart LR
    protocolRequest[ProtocolRequest]
    clientScoped[ClientScopedIdentity]
    resolvedObject[ResolvedObjectIdOrSurfaceFocus]
    sharedRegistry[StateTypedRegistry]
    objectStore[StateObjects]

    protocolRequest --> clientScoped
    clientScoped -->|"resolve once"| resolvedObject
    clientScoped -->|"cross-cutting lookup only"| sharedRegistry
    resolvedObject --> objectStore
    sharedRegistry --> objectStore
```



## Core Invariants

- A bare `WlSurfaceId` or `WlSeatId` is never enough to query the global object store.
- Any helper that starts from a protocol id must also carry `ClientId` or `&Client`, unless it operates on a `State` registry keyed by `(ClientId, IdType)`.
- Seat/input state should prefer `SurfaceFocus { client_id, surface_id }` or `ObjectId` over naked protocol ids.
- Existing registries should be reused before adding new ones.

## Targeted Changes

### 1. Eliminate id-only `WlSurfaceId -> ObjectId` resolution

Current duplicated scan sites:

- `[/home/sebastien/travaux/my_wayland/src/input/focus.rs](/home/sebastien/travaux/my_wayland/src/input/focus.rs)`
- `[/home/sebastien/travaux/my_wayland/src/state.rs](/home/sebastien/travaux/my_wayland/src/state.rs)`

Essential problematic shape:

```rust
for (object_id, object) in state.objects.iter() {
    let Some(surface) = object.downcast_ref::<WlSurface>() else {
        continue;
    };
    if surface.surface_id() == surface_id {
        return Some(object_id);
    }
}
```

Plan:

- Remove the notion of global lookup by bare `WlSurfaceId`.
- Where the caller already knows the client, resolve through `Client` helpers.
- Where the caller is storing long-lived focus/seat data, store `SurfaceFocus` or `ObjectId` so no reverse lookup is needed later.

### 2. Normalize input/seat state around stable resolved identity

Key files:

- `[/home/sebastien/travaux/my_wayland/src/input/focus.rs](/home/sebastien/travaux/my_wayland/src/input/focus.rs)`
- `[/home/sebastien/travaux/my_wayland/src/input/types.rs](/home/sebastien/travaux/my_wayland/src/input/types.rs)`
- `[/home/sebastien/travaux/my_wayland/src/seat.rs](/home/sebastien/travaux/my_wayland/src/seat.rs)`

Plan:

- Audit seat and input paths that currently keep only `WlSurfaceId`.
- For popup, keyboard, and activation-related state, prefer `SurfaceFocus` when client identity matters to future lookup.
- Use `ObjectId` only where object liveness and lifecycle semantics are easy to maintain.

### 3. Reuse existing registries before adding new ones

Existing good example:

- `[/home/sebastien/travaux/my_wayland/src/state.rs](/home/sebastien/travaux/my_wayland/src/state.rs)` already has `layer_surface_objects: BTreeMap<ZwlrLayerSurfaceV1Id, ObjectId>`.

Plan:

- Replace the scan in `[/home/sebastien/travaux/my_wayland/src/wayland_objects/xdg_popup.rs](/home/sebastien/travaux/my_wayland/src/wayland_objects/xdg_popup.rs)` with `layer_surface_object_id()`.
- As a rule, add no new registry if an existing typed registry already answers the lookup.

### 4. Add one shared xdg-surface registry if needed

Problem site:

- `[/home/sebastien/travaux/my_wayland/src/state.rs](/home/sebastien/travaux/my_wayland/src/state.rs)` `root_surface_interactive_rect()` resolves an `XdgSurface` by scanning all objects.

Plan:

- Introduce a typed registry only if cross-subsystem state-only access is genuinely needed:
  - `(ClientId, XdgSurfaceId) -> ObjectId`
- Maintain it at xdg-surface create/destroy boundaries.
- Use it in state-only geometry/layout helpers that cannot naturally carry `&Client`.

Rationale:

- `xdg_surface` is a better candidate for a shared registry than `wl_surface`, because state/layout code often reasons about role and geometry without a `Client` handle.

### 5. Replace aggregate scans with aggregate state

Problem site:

- `[/home/sebastien/travaux/my_wayland/src/wayland_objects/hyprland_ctm_control_manager_v1.rs](/home/sebastien/travaux/my_wayland/src/wayland_objects/hyprland_ctm_control_manager_v1.rs)`

Plan:

- Replace `state.objects.iter().any(...)` for CTM manager arbitration with a tiny dedicated state field such as a bool or count.
- Keep aggregate questions out of the generic object store whenever possible.

## Implementation Order

1. Convert obvious incorrect id-only lookups in input/focus and activation-adjacent flows to explicit client-scoped or resolved identity.
2. Change seat/input state to store `SurfaceFocus` or `ObjectId` where that removes later reverse lookups.
3. Replace the `xdg_popup` layer-surface scan with the existing layer-surface registry.
4. Add an xdg-surface registry only if the remaining state-only lookup still cannot be expressed cleanly after steps 1-3.
5. Replace the CTM aggregate scan with dedicated state.

## Success Criteria

- No helper resolves `WlSurfaceId` globally without client scope.
- No input/seat flow depends on scanning `[/home/sebastien/travaux/my_wayland/src/state.rs](/home/sebastien/travaux/my_wayland/src/state.rs)` `objects` by client-local ids.
- `xdg_popup` uses the existing layer-surface registry.
- Any remaining `State::objects` scan has an explicit justification: aggregate check, debug path, or no cleaner lifecycle-safe alternative.

