---
name: explicit-scene-output-composition
overview: "Replace the current procedural scene ordering path with an explicit Option B2 architecture: a global scene model plus per-output composition view, with concrete module boundaries, type definitions, migration steps, and deletion checkpoints so the old helpers do not survive as hidden debt."
todos:
  - id: add-scene-modules
    content: Add the new `scene` module files and core types exactly as specified, without leaving global ordering authority in existing files.
    status: completed
  - id: move-scene-authority
    content: Move root classification and global scene entry construction out of `tiling.rs`, `state.rs`, and `zwlr_layer_surface_v1.rs` into the new scene model.
    status: completed
  - id: add-output-composer
    content: Introduce `OutputCompositionView` and switch all output-facing ordering consumers to it before changing render flattening.
    status: completed
  - id: switch-renderer-and-input
    content: Make DRM, input pick, and focus consume the new APIs and delete the replaced ordering/visibility helpers immediately after cutover.
    status: completed
  - id: delete-legacy-paths
    content: Remove the old helper functions and any temporary wrappers once the new call path is authoritative.
    status: completed
isProject: false
---

# Explicit Scene / Output Composition Plan

## Decision
Implement **Option B2** as a strict two-stage architecture:

1. build a compositor-owned **global scene model**
2. derive a per-output **output composition view** from that model

Do **not** implement a generic actor graph.
Do **not** keep the current procedural ordering helpers as permanent wrappers.
Do **not** let `drm.rs` or input code keep discovering the scene on their own.

The implementor should treat this as an authority transfer, not an additive refactor.

## What Is Wrong Today
Today the stack is assembled procedurally across four layers:

1. `tiling.rs` computes managed order:
   - `WorkspaceLayout::tiled_scene_order()`
   - `WorkspaceLayout::floating_scene_order()`
   - `tiling::managed_scene_order()`
2. `state.rs` re-exports that through `State::tiling_scene_root_surfaces()`
3. `zwlr_layer_surface_v1.rs` mixes layer-shell layout with global root ordering in `ordered_scene_root_surfaces_with_snapshot()`
4. `drm.rs` starts rendering from `ordered_scene_root_surfaces(state)` inside `collect_render_items()`

The exact current path is:

```text
WorkspaceLayout::tiled_scene_order / floating_scene_order
  -> tiling::managed_scene_order
  -> State::tiling_scene_root_surfaces
  -> ordered_scene_root_surfaces_with_snapshot
  -> drm::collect_render_items
```

Additional consumers of the same implicit scene path:

- [`/home/sebastien/travaux/my_wayland/src/input/pick.rs`](/home/sebastien/travaux/my_wayland/src/input/pick.rs) uses `ordered_scene_root_surfaces(state)`
- [`/home/sebastien/travaux/my_wayland/src/input/focus.rs`](/home/sebastien/travaux/my_wayland/src/input/focus.rs) uses `tiling_scene_root_surfaces()`, `root_surface_is_visible()`, and `ordered_scene_root_surfaces_with_snapshot(...)` in `topmost_exclusive_layer_focus_with_snapshot(...)`
- [`/home/sebastien/travaux/my_wayland/src/wayland_objects/wl_surface.rs`](/home/sebastien/travaux/my_wayland/src/wayland_objects/wl_surface.rs) uses `root_surface_is_visible()` when deciding initial focus behavior
- [`/home/sebastien/travaux/my_wayland/src/clients.rs`](/home/sebastien/travaux/my_wayland/src/clients.rs) uses `root_surface_is_visible()` when refreshing outputs and reconfiguring mapped toplevels

This is the debt that must be removed.

## Current Source Anchors
### Managed ordering today
[`/home/sebastien/travaux/my_wayland/src/tiling.rs`](/home/sebastien/travaux/my_wayland/src/tiling.rs):

- `WorkspaceLayout::tiled_scene_order()` returns DFS order of managed tiled leaves
- `WorkspaceLayout::floating_scene_order()` returns the floating stack directly
- `tiling::managed_scene_order()` merges active workspaces per output and special-cases fullscreen

### Global root ordering today
[`/home/sebastien/travaux/my_wayland/src/wayland_objects/zwlr_layer_surface_v1.rs`](/home/sebastien/travaux/my_wayland/src/wayland_objects/zwlr_layer_surface_v1.rs):

- `compute_layer_layout()` computes layer placements and per-output usable bounds
- `ordered_scene_root_surfaces_with_snapshot()` appends `background`, `bottom`, managed roots, unmanaged roots, `top`, `overlay`
- popup roots are skipped here with `state.is_popup_root_surface(root_surface)`
- visibility is filtered here via `state.root_surface_is_visible(root_surface)`

The scene layer cannot call this code directly today because `compute_layer_layout(...)` and `ComputedLayerLayout` are private.
The migration must therefore export a **minimal layer-layout wrapper API** rather than reaching into private layer-shell internals from `scene/model.rs`.

### Visibility shortcut today
[`/home/sebastien/travaux/my_wayland/src/state.rs`](/home/sebastien/travaux/my_wayland/src/state.rs):

- `root_surface_is_visible()` is not just “active workspace and not hidden by fullscreen”
- if `root_surface_workspace(surface) == Some(workspace_id)`, visibility is gated by active-workspace membership and that workspace's mapped fullscreen root
- if `root_surface_workspace(surface) == None`, visibility falls through to `true`
- therefore many roots without workspace assignment are currently treated as visible by default
- `tiling_scene_root_surfaces()` simply returns `tiling::managed_scene_order(self)`
- `popup_child_surfaces()` and `surface_scene_origin()` already encode attachment/origin logic that the new scene layer must reuse, not duplicate
- `root_surfaces()` is the live root-surface registry

### Render flattening today
[`/home/sebastien/travaux/my_wayland/src/drm.rs`](/home/sebastien/travaux/my_wayland/src/drm.rs):

- `collect_render_items()` begins from `ordered_scene_root_surfaces(state)`
- `collect_surface_snapshots()` recursively includes subsurfaces and popup children
- `push_scene_items_from_snapshots()` performs output-bounds filtering and texture/direct-scanout setup
- current root filtering excludes cursor roots but does **not** exclude dnd-icon roots, so dnd icons are currently still reachable from the root walk

### Render planning today
[`/home/sebastien/travaux/my_wayland/src/drm/render_planner.rs`](/home/sebastien/travaux/my_wayland/src/drm/render_planner.rs):

- `collect_output_render_plan()` computes output bounds, calls `collect_render_items(...)`, then translates into local coordinates
- `build_frame_plan()` reasons about damage and direct scanout after scene items are already produced

This means scene semantics and output semantics are still upstream of the render planner and need a proper home.

## Target Ownership Model
### `tiling.rs` owns only managed layout policy
`tiling.rs` may continue to answer:

- tiled order within a workspace
- floating stack order within a workspace
- fullscreen root for a workspace
- geometry allocation and relayout

`tiling.rs` must **stop** answering compositor-wide questions like:

- what the full scene stack is
- what roots are visible on output `O`
- what the final z-order is across layer-shell, unmanaged roots, and overlays

### `scene/model.rs` owns the compositor scene model
This file becomes the only place that answers:

- which roots are scene participants
- what role/tier each participant belongs to
- which workspace/output/group associations matter for composition
- which root owns which popup/subsurface attachment tree
- whether a scene participant is logically eligible for composition

Important v1 boundary:

- `SceneModel` contains **no layer entries at all**
- layer-shell participants are supplied to output composition exclusively through `SceneLayerLayout`
- this avoids duplicating layer state between a live global model and snapshot-aware composition

### `scene/output_composition.rs` owns per-output composition
This file becomes the only place that answers:

- which scene entries participate on output `O`
- what their final z-order is on that output
- which tiers are suppressed by fullscreen/session state
- what output-local bounds and composition-space translation apply

### `drm.rs` owns only render flattening
`drm.rs` should no longer classify root types or discover order. It should accept already-composed entries and turn them into:

- surface snapshots
- scene items
- frame elements
- scanout candidates

Session / shell UI / lock-surface note for v1:

- no `SessionOverlay`-style scene roles are introduced in v1
- any existing or future session/lock/shell UI that is currently composed outside the root scene stack must remain on its existing special path until a later dedicated scene role is introduced
- deleting `ordered_scene_root_surfaces*` must not implicitly delete or orphan those special paths

## New Modules To Add
Create exactly these files:

- [`/home/sebastien/travaux/my_wayland/src/scene/mod.rs`](/home/sebastien/travaux/my_wayland/src/scene/mod.rs)
- [`/home/sebastien/travaux/my_wayland/src/scene/model.rs`](/home/sebastien/travaux/my_wayland/src/scene/model.rs)
- [`/home/sebastien/travaux/my_wayland/src/scene/output_composition.rs`](/home/sebastien/travaux/my_wayland/src/scene/output_composition.rs)
- [`/home/sebastien/travaux/my_wayland/src/scene/focus_order.rs`](/home/sebastien/travaux/my_wayland/src/scene/focus_order.rs)
- [`/home/sebastien/travaux/my_wayland/src/scene/visibility.rs`](/home/sebastien/travaux/my_wayland/src/scene/visibility.rs)

Do **not** start with extra files unless a later slice proves they are necessary.

## Minimal Export From Layer-Shell Code
Do **not** make `compute_layer_layout(...)` and `ComputedLayerLayout` broadly visible unless there is no narrower option.

Preferred approach:

- add a `pub(crate)` wrapper in [`/home/sebastien/travaux/my_wayland/src/wayland_objects/zwlr_layer_surface_v1.rs`](/home/sebastien/travaux/my_wayland/src/wayland_objects/zwlr_layer_surface_v1.rs)
- the wrapper returns only the data the scene layer needs
- `scene/model.rs` must use `SceneLayerLayout` only; it must not import or depend on `ComputedLayerLayout`

Recommended wrapper shape:

```rust
pub(crate) struct SceneLayerPlacement {
    pub output_id: OutputId,
    pub rect: RectI,
    pub layer: LayerShellLayer,
}

pub(crate) struct SceneLayerLayout {
    pub background_roots: Vec<Resolved<WlSurfaceId>>,
    pub bottom_roots: Vec<Resolved<WlSurfaceId>>,
    pub top_roots: Vec<Resolved<WlSurfaceId>>,
    pub overlay_roots: Vec<Resolved<WlSurfaceId>>,
    pub usable_by_output: BTreeMap<OutputId, RectI>,
    pub placements_by_root: BTreeMap<Resolved<WlSurfaceId>, SceneLayerPlacement>,
}

pub(crate) fn scene_layer_layout(
    state: &State,
    snapshot: Option<LayerLayoutObjectSnapshot<'_>>,
) -> SceneLayerLayout;
```

The implementor should populate placement/output ownership from the same layer-layout pass instead of rediscovering layer bounds later in output composition.

## Exact Type Plan
### `scene/model.rs`
Add these core enums/structs first.

```rust
pub type SceneEntryId = u64;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum SceneRole {
    WorkspaceRoot,
    UnmanagedRoot,
}

#[derive(Clone, Debug)]
pub struct SceneEntry {
    pub id: SceneEntryId,
    pub root_surface: Resolved<WlSurfaceId>,
    pub role: SceneRole,
    pub workspace_id: Option<WorkspaceId>,
}

#[derive(Clone, Debug, Default)]
pub struct SceneModel {
    pub entries: Vec<SceneEntry>,
}
```

Use a simple integer `SceneEntryId` initially. Do **not** over-design scene identity at v1.

### `scene/output_composition.rs`
Add these types:

```rust
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CompositionTier {
    Background,
    Bottom,
    Content,
    Top,
    Overlay,
}

#[derive(Clone, Debug)]
pub struct ComposedEntry {
    pub scene_entry_id: SceneEntryId,
    pub root_surface: Resolved<WlSurfaceId>,
    pub tier: CompositionTier,
    pub output_id: OutputId,
    pub global_bounds: Option<RectI>,
    pub participates_in_input: bool,
    pub participates_in_protocol_visibility: bool,
    pub participates_in_render: bool,
    pub allow_direct_scanout: bool,
}

#[derive(Clone, Debug)]
pub struct OutputCompositionView {
    pub output_id: OutputId,
    pub usable_bounds: RectI,
    pub entries: Vec<ComposedEntry>,
}
```

Keep this type root-centric. Do **not** move subsurfaces/popups into flat top-level composed entries; they remain attachment subtrees under a root entry.

### `scene/visibility.rs`
Add explicit queries, replacing the single visibility shortcut:

```rust
pub struct CompositionEvalContext<'a> {
    pub state: &'a State,
    pub output_id: OutputId,
    pub snapshot: Option<LayerLayoutObjectSnapshot<'a>>,
}

pub enum CompositionSource<'a> {
    SceneEntry(&'a SceneEntry),
    LayerRoot {
        root_surface: Resolved<WlSurfaceId>,
        placement: &'a SceneLayerPlacement,
    },
}

pub fn render_participates(
    ctx: &CompositionEvalContext<'_>,
    source: CompositionSource<'_>,
) -> bool;
pub fn protocol_visible(
    ctx: &CompositionEvalContext<'_>,
    source: CompositionSource<'_>,
) -> bool;
pub fn input_participates(
    ctx: &CompositionEvalContext<'_>,
    source: CompositionSource<'_>,
) -> bool;
pub fn composition_allows_direct_scanout(
    ctx: &CompositionEvalContext<'_>,
    source: CompositionSource<'_>,
) -> bool;
```

The implementor should keep these separate even if v1 implementations partially share logic.

Rules these functions must implement explicitly:

- `CompositionSource::SceneEntry(entry)` with `entry.workspace_id == Some(workspace_id)` means workspace-governed participation; active-workspace and fullscreen rules may apply
- `CompositionSource::SceneEntry(entry)` with `entry.workspace_id == None` does **not** imply invisible; these roots use role-specific rules
- `UnmanagedRoot` with `workspace_id == None` participates on every output whose bounds intersect the root's committed global geometry
- popup roots are not top-level scene entries in v1, so visibility helpers do not need to classify them as standalone roots
- cursor-role and dnd-icon roots are excluded from the v1 scene model entirely and therefore never reach these helpers
- `CompositionSource::LayerRoot { .. }` uses the snapshot-aware `SceneLayerPlacement` data and `layer_surface_keyboard_focus_with_snapshot(...)` to derive render/input/protocol participation for layer-backed entries

`ComposedEntry` field population must be explicit:

- `participates_in_render = render_participates(&ctx, source)`
- `participates_in_protocol_visibility = protocol_visible(&ctx, source)`
- `participates_in_input = input_participates(&ctx, source)`
- `allow_direct_scanout = composition_allows_direct_scanout(&ctx, source)`

For v1, `composition_allows_direct_scanout(...)` should default to:

- `true` for `CompositionSource::SceneEntry` values whose roles are `WorkspaceRoot` or `UnmanagedRoot` and are not composition-suppressed
- `false` for all `CompositionSource::LayerRoot` values

This is only a composition-level policy bound. DRM remains the final authority.

## Exact Builder Functions
### In `scene/model.rs`
Implement exactly these functions first:

```rust
pub fn build_scene_model(state: &State) -> SceneModel;
fn collect_workspace_scene_entries(
    state: &State,
    entries: &mut Vec<SceneEntry>,
    next_id: &mut SceneEntryId,
);
fn collect_unmanaged_scene_entries(
    state: &State,
    managed_roots: &BTreeSet<Resolved<WlSurfaceId>>,
    entries: &mut Vec<SceneEntry>,
    next_id: &mut SceneEntryId,
);
```

### Rules for `build_scene_model`
Implement this algorithm exactly:

1. compute managed roots by reproducing `tiling::managed_scene_order(state)` exactly:
   - iterate `state.outputs.iter()` in its existing order
   - resolve `state.active_workspace_for_output(output_id)` for each output
   - if that workspace has a mapped fullscreen root, append that fullscreen root once and `continue`
   - otherwise append `workspace.layout.tiled_scene_order()` followed by `workspace.layout.floating_scene_order()`
   - deduplicate with a `BTreeSet`, preserving the first occurrence exactly as `tiling::managed_scene_order(...)` does today
2. add one `SceneEntry` per managed root with role `WorkspaceRoot`, preserving that exact managed-root order in `SceneModel.entries`
3. walk `state.root_surfaces()` in its existing order and add unmanaged non-layer roots that are not managed roots, not popup roots, not cursor roots, not dnd icon roots, and not layer-surface roots
4. append those unmanaged entries after the managed prefix, preserving the filtered `state.root_surfaces()` order exactly
5. do **not** add layer roots to `SceneModel`; they will be composed from `SceneLayerLayout` only

This preserves today’s order semantics initially while moving authority.

`SceneModel.entries` ordering contract for v1:

- the `WorkspaceRoot` prefix must match `tiling::managed_scene_order(state)` entry-for-entry
- the `UnmanagedRoot` suffix must match `state.root_surfaces()` order after applying the explicit exclusions and removing managed roots
- parity tests must assert both parts explicitly, including the workspace-group / multi-output case where the same workspace contributes through multiple outputs

Additional v1 builder rules:

- do **not** add cursor roots to `SceneModel`
- do **not** add dnd-icon roots to `SceneModel`
- do **not** add popup roots as top-level `SceneEntry`s
- do **not** add layer roots to `SceneModel`

Dnd policy for v1:

- dnd-icon roots are intentionally excluded from the scene model
- DRM must gain an explicit dedicated dnd render path so this exclusion does not remove them from the compositor output
- this dedicated path is analogous to a special overlay/render append path, not a reason to put dnd roots back into the root-scene walk

Behavior-parity note for v1:

- do **not** add a new “no committed geometry means non-participating” rule during Slice 1 if the slice is still described as behavior-preserving
- if the compositor later wants to tighten unmanaged-root participation when committed geometry is missing, do that in a separate deliberate cleanup slice with dedicated tests

### Important classification rule
Do **not** use a generic `classify_root_role(...)` helper that rediscovers layer or managed membership from `state` alone.

Role assignment must stay local to the collection passes:

- `collect_workspace_scene_entries(...)` assigns `WorkspaceRoot`
- `collect_unmanaged_scene_entries(...)` assigns `UnmanagedRoot`
- output composition assigns layer tiers directly from `SceneLayerLayout` buckets

Do **not** invent extra roles in v1.

## Exact Output Composer Plan
### Public API
In `scene/output_composition.rs`, implement:

```rust
pub fn compose_output(
    state: &State,
    scene: &SceneModel,
    output_id: OutputId,
    snapshot: Option<LayerLayoutObjectSnapshot<'_>>,
) -> OutputCompositionView;

pub fn compose_global_root_order(
    state: &State,
    scene: &SceneModel,
    snapshot: Option<LayerLayoutObjectSnapshot<'_>>,
) -> Vec<Resolved<WlSurfaceId>>;

pub fn composed_roots_front_to_back(view: &OutputCompositionView) -> &[ComposedEntry];
pub fn composed_roots_back_to_front(view: &OutputCompositionView) -> impl DoubleEndedIterator<Item = &ComposedEntry>;
```

Add these focus-order APIs in `scene/focus_order.rs`:

```rust
pub struct WorkspaceFocusOrder {
    pub roots_front_to_back: Vec<Resolved<WlSurfaceId>>,
}

pub fn build_workspace_focus_order(
    state: &State,
    scene: &SceneModel,
    workspace_id: WorkspaceId,
    snapshot: Option<LayerLayoutObjectSnapshot<'_>>,
) -> WorkspaceFocusOrder;
```

`WorkspaceFocusOrder` is **not** a full-scene ordering artifact.
It exists specifically to preserve the current managed-only fallback keyboard-focus behavior from `topmost_focus_candidate_for_workspace(...)`.
It must contain only `WorkspaceRoot` entries in the same relative order those roots have today under `tiling::managed_scene_order(...)`.

### `compose_output(...)` algorithm
Implement exactly this order:

1. build the layer-backed slice with `scene_layer_layout(state, snapshot)`
2. compute `usable_bounds` from that layer layout, including the snapshot-aware case
3. determine the output’s active workspace with `state.active_workspace_for_output(output_id)`
4. build five phase lists separately:
   - `background_entries`
   - `bottom_entries`
   - `content_entries`
   - `top_entries`
   - `overlay_entries`
5. populate `background_entries`, `bottom_entries`, `top_entries`, and `overlay_entries` from `SceneLayerLayout` for this output
6. iterate non-layer `scene.entries` in scene-model order and append eligible non-layer entries to `content_entries`
7. convert scene/layer roles to `CompositionTier`
8. populate all `ComposedEntry` flags from the explicit helper functions
9. concatenate the phase lists in this exact final order:
   - `background_entries`
   - `bottom_entries`
   - `content_entries`
   - `top_entries`
   - `overlay_entries`

Snapshot rule:

- `snapshot` exists to preserve snapshot-aware focus/layer policy
- render code passes `snapshot = None`
- focus code may pass `Some(snapshot)` when reproducing current `ordered_scene_root_surfaces_with_snapshot(...)` behavior
- the global `SceneModel` remains snapshot-free for non-layer participants in v1
- layer entries are **never** read from `SceneModel`
- when `snapshot.is_some()`, the entire layer portion of composition is rebuilt from `scene_layer_layout(state, Some(snapshot))`
- snapshot-aware callers must derive both layer ordering and usable bounds from that same snapshot-aware layer layout

### `compose_global_root_order(...)` algorithm
Implement this helper specifically for global-order consumers that currently depend on `ordered_scene_root_surfaces(...)` / `ordered_scene_root_surfaces_with_snapshot(...)`.

Algorithm:

1. call `scene_layer_layout(state, snapshot)`
2. start an empty `Vec<Resolved<WlSurfaceId>>`
3. append `background_roots`
4. append `bottom_roots`
5. append non-layer scene roots from `scene.entries` in scene-model order, filtering with the explicit semantic replacement for the old global `root_surface_is_visible()` behavior
6. append `top_roots`
7. append `overlay_roots`
8. deduplicate with a `seen` set only as a defensive invariant, preserving first occurrence

Global-order contract for v1:

- the final order must match `ordered_scene_root_surfaces_with_snapshot(state, snapshot)` entry-for-entry for equivalent live state
- this helper is the required migration target for pick and any other consumer that needs one compositor-global front-to-back root order
- do **not** try to reconstruct this global order by concatenating per-output `OutputCompositionView`s; the tier merge must be defined directly here

### Output-membership rules
For v1, use these rules exactly:

- layer entries participate only on the output indicated by `SceneLayerLayout.placements_by_root`
- `WorkspaceRoot` participates only if `entry.workspace_id == active_workspace_for_output(output_id)`
- `UnmanagedRoot` scene inclusion and global-order eligibility do **not** depend on committed root geometry
- for output-local composition, if committed global geometry is available, `UnmanagedRoot` participation is evaluated independently on every output whose bounds intersect that geometry
- if committed global geometry is unavailable, do **not** introduce a new v1 rule that removes the root from `SceneModel` or from `compose_global_root_order(...)`
- when committed global geometry is unavailable, leave `ComposedEntry.global_bounds = None` and do not invent a new rect-ownership policy solely for this refactor
- popup roots do not become independent composed roots in v1; they stay attached to their parent root via `collect_surface_snapshots()` attachment recursion
- if an unmanaged root intersects multiple outputs, use the canonical rect-ownership helper standardized in `state.rs` only for decisions that require a single owner

Do **not** introduce a second rect/output ownership policy in the scene layer.
Instead, audit and standardize the existing output-ownership helpers already living in [`/home/sebastien/travaux/my_wayland/src/state.rs`](/home/sebastien/travaux/my_wayland/src/state.rs), such as `primary_output_for_rect(...)` and related helpers, and pick one canonical ownership rule there.

Use that canonical `state.rs` ownership helper for:

- single-owner unmanaged-root decisions in output composition
- tests that validate output ownership policy
- any other place in the migration that needs one owning output rather than “all intersecting outputs”

If the canonical helper’s tie-break semantics change, call that out explicitly as a deliberate policy change instead of silently introducing a second helper with different behavior.

For input and protocol flags on composed entries, use these defaults in v1:

- `CompositionSource::SceneEntry` with role `WorkspaceRoot`: all three flags track the explicit visibility helpers for the output's active workspace
- `CompositionSource::SceneEntry` with role `UnmanagedRoot`: when a usable committed geometry exists, render/input/protocol participation is evaluated independently for every intersecting output; do not collapse it to a single best-output owner for render participation
- missing committed geometry must not by itself remove an unmanaged root from the global scene order or from subtree-based hit testing
- `CompositionSource::LayerRoot`: derive `global_bounds` from `SceneLayerLayout.placements_by_root`; derive flags from explicit visibility helpers and `layer_surface_keyboard_focus_with_snapshot(...)`

`OutputCompositionView` is a general composed-participant view, not a render-only filtered list.
It must include all participants that belong to the output, even when `participates_in_render == false`.
Render code filters by `participates_in_render`; protocol/input callers inspect their own flags.

`OutputCompositionView` is still root-centric.
It defines top-level ordering and per-root participation flags, but it does **not** by itself replace subtree-aware output membership checks for:

- popup recursion during rendering
- per-surface output membership / `wl_surface.enter` / `leave` style refresh
- any protocol visibility rule that currently walks subsurfaces or popup trees

For those decisions, use subtree-aware bounds and recursion downstream from the composed root:

- subsurface/local tree bounds for subsurfaces
- popup recursion through `popup_child_surfaces(...)`
- per-surface intersection against the current output bounds

### Fullscreen suppression rules
Implement workspace-governed fullscreen policy in `compose_output(...)`, not in `state.rs`.

For v1:

- if the output’s active workspace has a mapped fullscreen root, non-fullscreen `WorkspaceRoot` entries assigned to that workspace are suppressed
- layer entries keep their existing layer-shell ordering semantics because they are composed directly from `SceneLayerLayout`
- `UnmanagedRoot` handling in v1 preserves current default-visible behavior: fullscreen workspace suppression applies to workspace-governed roots, not to unmanaged roots with `workspace_id == None`, unless a later deliberate policy change is introduced and tested separately

This deliberately moves fullscreen visibility policy out of `root_surface_is_visible()` while preserving current layer-shell semantics.

Fullscreen parity requirement:

- the resulting effective `WorkspaceRoot` participation/order must match the fullscreen short-circuit behavior of `tiling::managed_scene_order(...)`
- it is acceptable for `SceneModel` to still contain non-fullscreen workspace roots, but `render_participates(...)` and composition ordering must reproduce the same entry-for-entry visible result as the old managed-order path
- parity tests must verify this explicitly for fullscreen workspaces

## Exact Changes To Existing Files
### 1. `src/scene/mod.rs`
Export:

```rust
pub mod model;
pub mod output_composition;
pub mod focus_order;
pub mod visibility;

pub use model::{build_scene_model, SceneEntry, SceneEntryId, SceneModel, SceneRole};
pub use output_composition::{compose_output, ComposedEntry, CompositionTier, OutputCompositionView};
pub use focus_order::{build_workspace_focus_order, WorkspaceFocusOrder};
```

### 2. `src/state.rs`
Add narrow scene entry points only:

```rust
pub fn build_scene_model(&self) -> SceneModel;
pub fn compose_output_view(
    &self,
    scene: &SceneModel,
    output_id: OutputId,
    snapshot: Option<LayerLayoutObjectSnapshot<'_>>,
) -> OutputCompositionView;
pub fn build_workspace_focus_order(
    &self,
    scene: &SceneModel,
    workspace_id: WorkspaceId,
    snapshot: Option<LayerLayoutObjectSnapshot<'_>>,
) -> WorkspaceFocusOrder;
```

These should just delegate to the scene module.

Do **not** add new scene logic directly into `state.rs`.

### 3. `src/wayland_objects/zwlr_layer_surface_v1.rs`
Keep:

- `compute_layer_layout()`
- `output_usable_bounds()`
- `output_usable_bounds_with_snapshot()`
- new minimal export `scene_layer_layout(...)`

Remove authority from:

- `ordered_scene_root_surfaces()`
- `ordered_scene_root_surfaces_with_snapshot()`

Migration rule:
- after scene model cutover, these functions must either be deleted or reduced to temporary wrappers used nowhere outside tests
- by the end of the migration they should be deleted

### 4. `src/tiling.rs`
Keep:

- `WorkspaceLayout::tiled_scene_order()`
- `WorkspaceLayout::floating_scene_order()`
- workspace fullscreen state

Delete:

- `managed_scene_order()`

Replacement:
- scene model builder will directly iterate outputs/workspaces and call the workspace layout helpers it needs
- do not keep `managed_scene_order()` as an intermediate global scene helper

### 5. `src/drm.rs`
Replace this path:

```text
ordered_scene_root_surfaces(state)
  -> for each root_surface
      collect_surface_snapshots(...)
      push_scene_items_from_snapshots(...)
```

with this path:

```text
compose_output(state, &scene, output_id, None)
  -> for each composed root
      collect_surface_snapshots(...)
      push_scene_items_from_snapshots(...)
  -> append dedicated dnd icon render items
```

Concrete function changes:

- add `collect_render_items_for_output_view(...)`
- keep `collect_surface_snapshots(...)` unchanged at first
- keep `push_scene_items_from_snapshots(...)` unchanged at first
- add a dedicated dnd render helper, e.g. `collect_dnd_render_items(...)`, because dnd roots are excluded from `SceneModel`
- make `collect_render_items(...)` a short-lived wrapper if necessary, then delete it

The dedicated dnd helper must use the same seat/dnd source of truth that already drives visible dnd icon output refresh and dnd-surface ownership; do not introduce a second independent dnd-state pipeline in DRM.

Exact temporary signature:

```rust
fn collect_render_items_for_output_view(
    state: &mut State,
    drm_id: DrmId,
    drm_crtc_id: u32,
    output_id: OutputId,
    output_bounds: RectI,
    frame_time_msec: u32,
    view: &OutputCompositionView,
) -> (
    Vec<SceneItem>,
    Vec<SceneItem>,
    Vec<RecordedFrameElement>,
    Vec<DeferredRelease>,
    Option<CursorPlaneCandidate>,
    Option<u32>,
);
```

This is a real render-entrypoint redesign, not just a rename of the old `collect_render_items(...)` shape:

- old path discovered roots from global ordering helpers and only knew `output_bounds`
- new path consumes `OutputCompositionView`, `output_id`, and a prebuilt scene/output policy result
- dnd rendering becomes an explicit side path instead of an accidental consequence of the old root walk

When iterating `view.entries`, treat `ComposedEntry.allow_direct_scanout` as a composition-level upper bound only:

- DRM must still AND it with the existing per-surface checks already inside `push_scene_items_from_snapshots(...)` and `surface_allows_direct_scanout(...)`
- `allow_direct_scanout = true` does **not** guarantee scanout by itself
- `allow_direct_scanout = false` means “composition forbids scanout for this root even if the buffer would otherwise qualify”

### 6. `src/drm/render_planner.rs`
Change `collect_output_render_plan(...)` to:

1. resolve `logical_output_id`
2. compute `global_bounds`
3. accept `scene: &SceneModel` from the caller rather than rebuilding it internally
4. build `view = state.compose_output_view(scene, logical_output_id, None)` or `compose_output(state, scene, logical_output_id, None)`
5. call `collect_render_items_for_output_view(...)`
6. keep translation and `build_frame_plan(...)` unchanged

Important rule:
- scene/output composition must happen before render-item collection
- do not push scene assembly deeper into `build_frame_plan()`
- if a future caller renders several outputs within one scheduling tick, it must share one `SceneModel` across those outputs rather than rebuilding per output

For non-render callers:

- focus and pointer-pick code must build from current `State` at the time of the decision
- do not reuse a `SceneModel` across unrelated pointer/focus decisions unless it is guaranteed to reflect the same current state snapshot
- correctness is mandatory; caching is optional and can be added later

Damage rule:

- `OutputCompositionView` is an ordering/participation/output-membership artifact only
- per-output damage, occlusion, and redraw decisions remain downstream in render planning
- do not entangle damage derivation with v1 scene ordering types

### 7. `src/input/pick.rs`
Replace:

- `ordered_scene_root_surfaces(state)`

with:

- `build_scene_model(state)`
- `compose_global_root_order(state, &scene, None)`
- reverse iteration over that merged list

Exact v1 behavior:

- do **not** switch this path to “pick one output first, then inspect only that output view”; that would be a behavior change
- preserve the old global topmost-hit semantics by iterating the compositor-global order returned by `compose_global_root_order(...)`
- `compose_global_root_order(...)` must preserve the old global tier contract exactly: `background -> bottom -> content -> top -> overlay`
- within the `content` tier, preserve the exact scene-model order contract defined above for managed and unmanaged roots
- iterate the global list topmost-first (reverse order over the stored front-to-back list)
- do **not** add a new per-output `participates_in_input` gate in this slice; preserve the old pick eligibility semantics and let the global-order helper plus existing hit-testing logic decide the winner
- keep a defensive skip for cursor/dnd roots during migration even though the v1 scene model should already exclude them
- preserve both `ScenePick.surface_focus` and `ScenePick.window_target`
- compute `root_hit` with existing `hit_test_subtree(...)`
- compute `window_target_for_root` from committed root geometry / `window_target_rect()` and `build_window_target(...)`, preserving current behavior even when subtree hit-testing misses
- if either `root_hit` or `window_target_for_root` is present, return immediately for that root; topmost-first iteration over the global list replaces the old back-to-front-plus-overwrite behavior without changing the winner

Do **not** change subtree hit testing in the same slice.

### 8. `src/input/focus.rs`
Replace both `topmost_focus_candidate_for_workspace(...)` and `topmost_exclusive_layer_focus_with_snapshot(...)`.

Also update the caller `normalize_keyboard_focus_with_snapshot(...)` so requested focus, popup-grab behavior, and snapshot-aware exclusive-layer focus continue to compose in the same order they do today.

Define an explicit replacement for the old fallback-focus predicate used by `focus_candidate_matches_workspace(...)`.
For v1, a fallback keyboard focus candidate must satisfy all of:

- the root still exists
- the root belongs to the target workspace
- the root is considered mapped for that role/path
- the root participates in input for the relevant output/workspace context

Fullscreen suppression and inactive-workspace suppression must come through that explicit input-participation rule rather than the removed `root_surface_is_visible()` shortcut.
This replacement predicate is the required semantic substitute for the old `exists + workspace match + mapped + root_surface_is_visible()` check.

For `topmost_focus_candidate_for_workspace(...)`, do **not** assume one output view is enough.

New rule:

- build `WorkspaceFocusOrder` for the target workspace
- determine the workspace's output set from existing workspace-group/output relationships
- assert via parity tests that this output set is exactly the set of outputs that would contribute that workspace's managed roots under the old `tiling::managed_scene_order(...)` traversal
- build one output-composition view per output in that set using `snapshot = None`
- restrict this path to `WorkspaceRoot` entries only so fallback keyboard focus preserves the same surface set it uses today
- merge those managed roots in the exact `state.outputs.iter()` traversal order used today by `tiling::managed_scene_order(...)`
- deduplicate roots with a seen set, preserving the first occurrence
- store the merged list in front-to-back order in `WorkspaceFocusOrder.roots_front_to_back`
- select the **frontmost / topmost** matching root by iterating `roots_front_to_back` in reverse and returning the first root that still satisfies the fallback-focus predicate

This preserves the existing managed-only merged-order behavior instead of changing fallback keyboard focus to either “primary output only” or “full composed scene order”.

For `topmost_exclusive_layer_focus_with_snapshot(...)`:

- build `scene = state.build_scene_model()`
- for each relevant output, build `compose_output(state, &scene, output_id, snapshot)`
- keep `layer_surface_keyboard_focus_with_snapshot(...)` as the single source of truth for exclusive layer keyboard policy
- collect only entries whose root resolves to `LayerKeyboardFocus::Exclusive`
- consider only entries whose underlying layer-shell placement is `LayerShellLayer::Top` or `LayerShellLayer::Overlay`
- preserve the old global tier-first ordering exactly:
  - gather all `LayerShellLayer::Top` exclusive entries across outputs first
  - then gather all `LayerShellLayer::Overlay` exclusive entries across outputs
  - within each tier, use the deterministic output order produced by `compute_layer_layout(...)` / `scene_layer_layout(...)`
- inspect the merged list in reverse and return the first matching root

Do not keep a separate fallback path that still calls `ordered_scene_root_surfaces_with_snapshot(...)`.

`focus_candidate_matches_workspace(...)` must stop depending on `root_surface_is_visible()`.

### 9. `src/wayland_objects/wl_surface.rs`
Replace `should_focus_new_toplevel_on_map(...)` visibility check.

Current behavior uses `root_surface_is_visible(root_surface)`.
New behavior should use:

- scene/protocol visibility helper from `scene/visibility.rs`
- the existing popup-grab guard
- the new root's resolved workspace
- the currently focused root's workspace, preserving today's comparison semantics
- the same permissive fallback when no focused root exists

Do **not** replace this with active-output / active-workspace matching in v1; that would be a behavior change.

### 10. `src/clients.rs`
Replace both uses of `root_surface_is_visible(root_surface)` with explicit calls:

- output refresh path should treat a root as visible only if it has `participates_in_protocol_visibility == true` in at least one active output composition view
- reconfigure-mapped-toplevels path should use the same protocol-visibility rule unless a single owning output is explicitly required
- when a single owning output is required for a root that spans multiple outputs, use the canonical rect-ownership helper already standardized in `state.rs` rather than ad hoc per-call-site logic
- update any MRU/pointer-based keyboard fallback helpers that still rely on `focus_candidate_matches_workspace(...)` so they stop inheriting the removed shortcut semantics indirectly

### 11. `src/main.rs`
Add the new scene module at the crate root:

```rust
mod scene;
```

## What Must Be Deleted
Delete these symbols by the end of the refactor:

- `tiling::managed_scene_order`
- `State::tiling_scene_root_surfaces`
- `zwlr_layer_surface_v1::ordered_scene_root_surfaces`
- `zwlr_layer_surface_v1::ordered_scene_root_surfaces_with_snapshot`
- `State::root_surface_is_visible`

If a temporary wrapper is necessary during migration, it must be removed in the very next slice.

Clarified migration rule:

- no duplicate authoritative scene-order API may remain inside a subsystem after that subsystem's migration slice lands
- overlap across subsystems is allowed only while another subsystem still has live non-test callers
- delete legacy helpers only when `rg` shows zero non-test callers

## Migration Slices
### Slice 1: Add the new scene module and preserve behavior
Files:
- `src/scene/mod.rs`
- `src/scene/model.rs`
- `src/scene/output_composition.rs`
- `src/scene/focus_order.rs`
- `src/scene/visibility.rs`
- `src/state.rs`
- `src/main.rs`

Tasks:
1. add new scene types
2. implement `build_scene_model(state)` with the exact managed-root ordering contract of `tiling::managed_scene_order(...)`
3. implement `compose_output(state, &scene, output_id, snapshot)` with `snapshot` support for focus-only callers
4. implement `compose_global_root_order(state, &scene, snapshot)` as the explicit replacement for `ordered_scene_root_surfaces[_with_snapshot](...)`
5. add delegation entry points in `state.rs`
6. define explicit role-specific semantics for `workspace_id == None`
7. add parity tests comparing old and new ordering results for representative live-state and snapshot-aware cases
8. add parity coverage explicitly for `topmost_focus_candidate_for_workspace(...)`

Do not change DRM/input yet.

Exit criteria:
- new scene path exists
- parity tests show `build_scene_model(...)` reproduces the old managed and unmanaged root ordering contracts for the states covered in slice-1 fixtures
- parity tests show `compose_global_root_order(state, &scene, snapshot)` matches `ordered_scene_root_surfaces_with_snapshot(state, snapshot)` entry-for-entry for equivalent live-state fixtures
- snapshot-aware parity is verified against `compose_output(..., Some(snapshot))` and the focus helpers built on it, not against `build_scene_model(...)` alone
- old path still drives callers for one slice only

### Slice 2: Move render authority
Files:
- `src/drm/render_planner.rs`
- `src/drm.rs`

Tasks:
1. add `collect_render_items_for_output_view(...)`
2. build `scene = state.build_scene_model()` once per render attempt in the `drm.rs` caller around `collect_output_render_plan(...)`
3. change `collect_output_render_plan(...)` to accept `&SceneModel`
4. build output view with `snapshot = None`
5. iterate composed entries instead of `ordered_scene_root_surfaces(state)`
6. preserve `collect_surface_snapshots(...)` and texture import logic initially
7. add the dedicated dnd render path because dnd roots are no longer present in `SceneModel`
8. add an interim cross-subsystem parity check if input still uses old ordering during this slice

Exit criteria:
- DRM no longer depends on `ordered_scene_root_surfaces()`
- `drm.rs` does not compute global composition order
- cursor roots are still excluded from the normal root walk
- dnd icons still render via the dedicated dnd path driven from the same seat/dnd state that already governs visible dnd icon output refresh
- direct scanout still depends on existing DRM checks in addition to `ComposedEntry.allow_direct_scanout`
- if Slice 3 has not landed yet, interim parity checks cover render vs pick/focus agreement for representative states

Delete at end of slice if unused:
- `ordered_scene_root_surfaces()`
- `ordered_scene_root_surfaces_with_snapshot()`

Do not delete these helpers at the end of Slice 2 if `rg` still shows non-test input callers. They are expected to remain temporarily until Slice 3 lands.

### Slice 3: Move input authority
Files:
- `src/input/pick.rs`
- `src/input/focus.rs`

Tasks:
1. make pick path iterate output composition view back-to-front
2. make focus candidate selection use `WorkspaceFocusOrder`
3. migrate `topmost_exclusive_layer_focus_with_snapshot(...)` to snapshot-aware output composition
4. stop using `tiling_scene_root_surfaces()` in input code
5. stop using `ordered_scene_root_surfaces_with_snapshot(...)` in input code
6. update MRU and pointer-keyboard fallback paths that still depend on `focus_candidate_matches_workspace(...)`

Exit criteria:
- input hit testing and focus no longer depend on global ordering helpers from layer-shell or tiling

Delete at end of slice if unused:
- `State::tiling_scene_root_surfaces`
- `tiling::managed_scene_order`

### Slice 4: Split visibility semantics
Files:
- `src/scene/visibility.rs`
- `src/state.rs`
- `src/wayland_objects/wl_surface.rs`
- `src/clients.rs`
- `src/input/focus.rs`
- any remaining call sites from `rg root_surface_is_visible\(`

Tasks:
1. implement explicit `render_participates`, `protocol_visible`, `input_participates`
2. update remaining callers to use the appropriate query
3. remove `root_surface_is_visible()`
4. update `state.rs` tests that currently assert on `root_surface_is_visible()`

Exit criteria:
- no remaining call sites of `root_surface_is_visible()`
- fullscreen suppression lives in output composition
- render/input/protocol are no longer tied to one boolean
- semantics for `workspace_id == None` are explicit and tested

Delete at end of slice:
- `State::root_surface_is_visible`

### Slice 5: Cleanups and renames
Files:
- all touched files

Tasks:
1. remove temporary wrappers
2. rename any transitional helpers to final names
3. add tests only where they protect the new architecture boundary

Exit criteria:
- no legacy scene-order wrappers remain
- all callers use scene/output APIs directly

## Tests To Add Or Update
Add targeted tests, not broad churn.

### `scene/model.rs` tests
Add tests for:

- managed roots from active workspaces are included once
- popup roots are excluded as top-level scene entries
- unmanaged non-layer roots are included after managed roots
- layer roots do **not** appear in `SceneModel` at all

### `scene/output_composition.rs` tests
Add tests for:

- output composition filters entries to the correct output
- final composition order is exactly `background -> bottom -> content -> top -> overlay`
- layer bucket order and exported placement data from `scene_layer_layout(...)` are reflected correctly in composed layer entries
- fullscreen suppresses non-fullscreen workspace-governed content while preserving existing layer-shell ordering semantics
- unmanaged root assignment chooses the output intersecting committed bounds
- snapshot-aware composition preserves exclusive top/overlay layer ordering for focus callers
- multi-output exclusive top/overlay focus precedence is preserved by the merged global ordering rule

### input tests
Update or add tests so that:

- pick order follows `OutputCompositionView` reverse order
- focus fallback preserves managed-only merged workspace-group ordering rather than assuming a single output or full-scene ordering
- `topmost_exclusive_layer_focus_with_snapshot(...)` behavior is preserved via snapshot-aware composition
- `normalize_keyboard_focus_with_snapshot(...)` still combines requested focus, popup handling, and exclusive top/overlay layer focus in the same order as today
- `topmost_focus_candidate_for_workspace(...)` parity is covered explicitly against the old managed-order behavior

### interim parity tests
If Slice 2 lands before Slice 3, add a short-lived parity test set that compares:

- what renders on an output under `OutputCompositionView`
- what `scene_pick_at(...)` / focus helpers still consider topmost under the old path

This temporary gate exists only to keep the render/input authority split honest until Slice 3 closes it.

### render tests
Add at least one focused test around the new render entrypoint so that:

- composed-root order is preserved in generated `SceneItemState` order
- cursor roots are excluded from the normal composed-root render walk
- dnd icons still render through the dedicated dnd path even though they are excluded from `SceneModel`
- `allow_direct_scanout` is ANDed with existing DRM-side eligibility checks rather than replacing them
- multi-output roots with effects preserve `RecordedFrameElement` ordering parity across the migration

### `state.rs` migration tests
Update the existing tests around `root_surface_is_visible()` so they assert the new explicit semantics instead:

- workspace-governed roots stop participating when their workspace is inactive
- roots with `workspace_id == None` follow role-specific visibility policy rather than the removed shortcut

### `seat.rs` integration tests
Update the `scene_pick_at(...)` / `surface_focus_pick_at(...)` integration tests in [`/home/sebastien/travaux/my_wayland/src/seat.rs`](/home/sebastien/travaux/my_wayland/src/seat.rs) so they continue to validate the new pick ordering derived from `OutputCompositionView`.

### `input/interaction.rs` touch points
Treat [`/home/sebastien/travaux/my_wayland/src/input/interaction.rs`](/home/sebastien/travaux/my_wayland/src/input/interaction.rs) as a semantic consumer of `scene_pick_at(...)` and review its behavior during Slice 3 parity testing.

## Hard Rules For The Implementor
- do not keep two authoritative scene-order APIs alive inside a subsystem after that subsystem's slice lands
- do not move layer-shell global ordering logic into the new scene module by copying code blindly; extract the minimum classification and keep layer layout itself where it is
- do not implement a second copy of `compute_output_layout` or other layer ordering logic in `scene/model.rs`; that file may only classify and assemble from `scene_layer_layout(...)` buckets
- do not let `state.rs` become a second home for scene semantics
- do not introduce a generic transform/effect node hierarchy
- do not flatten popup roots into independent top-level scene entries in v1
- do not change surface subtree snapshot recursion until the root-entry architecture is stable
- do not silently change multi-output workspace focus semantics to “one output only”
- do not add `SessionOverlay` / `CursorOverlay` style roles until there is a real collection path for them
- keep `layer_surface_keyboard_focus_with_snapshot(...)` as the single source of truth for exclusive layer keyboard policy; scene/focus code may change ordering and plumbing, not that policy definition
- after Slice 2, `drm.rs` must not import or call `ordered_scene_root_surfaces*`; verify with `rg` before closing the slice
- after each slice, run `rg` for removed symbols and delete remaining imports/call sites in the files touched by that slice before proceeding

## Final End State
At the end of this plan, the architecture must be:

- `tiling.rs`: managed layout only
- `zwlr_layer_surface_v1.rs`: layer layout only
- `scene/model.rs`: authoritative compositor scene model
- `scene/output_composition.rs`: authoritative per-output composition view
- `scene/focus_order.rs`: authoritative workspace-group focus ordering policy
- `scene/visibility.rs`: explicit input/render/protocol participation rules
- `drm.rs`: render flattening only
- input code: consumes composed output views

If any of the deleted symbols still exist at the end except in tests being actively migrated, the refactor is not complete.