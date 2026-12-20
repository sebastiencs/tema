# Interactive resize: hit zones, corners and tiled splits

Plan for fixing pointer-driven window resizing. It is split into phases that are
meant to be implemented one at a time, each by a fresh agent. Every phase leaves
the tree building, tested and usable. Read the whole document before starting
any phase; later phases depend on names introduced earlier.

## 0. Why

Observed bugs:

1. The area where a resize can start is exactly the border ring
   (`decorations.border.size` wide). With `border.size = 0` nothing can be
   resized; with a thin border it is hard to hit.
2. Only some edges resize:
   - Corners never work with rounding. With `rounding = 20`, `border.size = 10`
     the only diagonal zone is the 10x10 square at the frame corner, and the
     rounded outer clip (radius ~30) turns that whole square into
     `SurfaceContent` (`classify_window_semantics`,
     `src/input/interaction.rs`, the `root_clip` check).
   - Tiled resize looks only at the leaf's direct parent container
     (`WorkspaceLayout::begin_tiled_resize`, `src/tiling.rs`). A window in a
     vertical stack nested inside a horizontal split cannot be resized
     left/right from its border. A tiled corner only ever resizes one axis.
   - The inner gap between tiles hits no window, so only the two borders
     around a split are grabbable.
3. The hover cursor (`decoration_hover_cursor_icon_names`, only when
   `pointer_focus` is `None`) and the press (`begin_decoration_pointer_action`)
   do not share one decision, so they can disagree.

## 1. Decisions (answered by the user)

| Topic | Decision |
| --- | --- |
| Grab area size | Border ring **plus** a new `decorations.resize_grab_extent` (logical px, default `10`) outside the frame. Works with `border.size = 0`. |
| Inner gap between tiles | A click in the gap (and on the borders around it) resizes **that split**, Jay-style, regardless of which window "owns" it. |
| Tiled edges facing the screen (no neighbour) | **No resize zone**: no resize cursor, press is not intercepted. |
| Corner zone length | `rounding + border.size + 10` along each edge (Hyprland's formula). Includes the curved area just inside the content box. |
| Floating extent over another window | The **top window's zone wins** over content below it. Popups and layer-shell surfaces above it still win. |
| Maximized floating windows | **No edge-resize zones.** |

Additional decisions made while planning (change them here if you disagree
before implementation starts):

- Fullscreen windows: no zones (unchanged).
- Tiled windows get **no per-window zones at all**. All tiled resizing goes
  through split handles (phase 2/3). This is what makes "outer edges do
  nothing" and "gap resizes the split" fall out naturally.
- The mod+drag binding (`MouseBindingAction::ResizeWindow`, thirds of the
  window) keeps its current thirds-based edge choice. For tiled windows the
  chosen edges now resolve through the ancestor walk of phase 1.
- `xdg_toplevel.resize` requests from clients on tiled windows also resolve
  through the ancestor walk.
- There is no titlebar today (`frame_insets` is uniform), so the
  `CompositorMove` branch of `classify_window_semantics` is unreachable. It
  is removed in phase 3. Compositor move stays available through the
  mod+drag binding and `xdg_toplevel.move`.

## 2. Target architecture

### 2.1 Vocabulary

- **Frame**: `DecorationFrameLayout::frame_rect`, the window slot including the
  border. **Content**: `client_window_rect`.
- **Split**: one boundary between two adjacent children of a tiling container.
  Identified by `SplitRef { container: LayoutNodeId, first: usize }` (the
  boundary between `children[first]` and `children[first + 1]`).
- **Split handle**: the screen rectangle where a press grabs a split: both
  borders around the boundary plus the inner gap.
- **Compositor zone**: a point where the compositor, not the client, owns the
  pointer: a floating window's resize edge, or one or two split handles.

### 2.2 One decision point: `CompositorZone` in `ScenePick`

Today three callers decide independently. After the work, the scene pick
computes the zone once and everyone reads it:

```rust
// src/input/types.rs
pub(crate) struct ScenePick {
    pub surface_focus: Option<SurfaceFocusPick>,   // None when a zone wins
    pub window_target: Option<WindowSnapshot>,
    pub zone: Option<CompositorZone>,
}

pub(crate) enum CompositorZone {
    /// Floating window edge or corner. `edges` uses xdg ResizeEdge bits.
    WindowResize { target: WindowSnapshot, edges: u32 },
    /// One split, or two perpendicular splits at a corner.
    SplitResize { workspace: WorkspaceId, splits: SplitPair, cursor_edges: u32 },
}
```

Consumers:

- `refresh_pointer_focus` (`src/input/focus.rs`): uses `surface_focus`, which
  is `None` inside a zone, so the client under the zone gets `leave` and the
  compositor cursor applies.
- `update_idle_pointer_cursor` (`src/seat.rs`): cursor from `zone`.
- Left-button press (`begin_decoration_pointer_action`): starts the grab from
  `zone`.

### 2.3 Modules

| Module | Responsibility |
| --- | --- |
| `src/input/resize_zone.rs` (new) | Pure geometry for floating windows: `floating_resize_edges(&FrameZoneParams, (f64, f64)) -> Option<u32>`, `corner_len`, cursor-edge helpers. No `State` access, fully unit-tested. |
| `src/tiling.rs` | Split model: container rects, `SplitRef`, ancestor walk `split_for_leaf_edge`, split handle rects computed at relayout, `SplitDrag` (replaces `TiledResizeState`), applying a drag step, affected windows. |
| `src/input/pick.rs` | Integrates zones into `scene_pick_at_excluding` in stacking order. |
| `src/input/interaction.rs` | Turns `CompositorZone` into `InteractionIntent`; `classify_window_semantics` goes away. |
| `src/input/grab.rs`, `src/seat.rs` | Grab variant `ResizeSplit` (replaces `ResizeTiled`). |

### 2.4 Grab state

```rust
// replaces PointerInteractiveGrab::ResizeTiled
ResizeSplit {
    workspace: WorkspaceId,
    drags: SplitDragPair,          // 1 or 2 SplitDrag, at most one per axis
    cursor_edges: u32,             // for the cursor shape only
    initial_pointer_pos: (f64, f64),
    origin_window: Option<WindowId>, // window that started it (border/keyboard/protocol); None from a gap
}
```

`SplitDrag` is self-validating: it stores the container id and the node ids of
both children, so it survives index shifts and detects removed nodes.

## 3. Prerequisite (before phase 1)

The working tree has uncommitted work on the tiled-resize snap
(`SNAP_TILED_RESIZE`, `tiled_resize_snap_windows`, `active_tiled_resize`,
`affected_tiled_resize_windows`) in `src/input/grab.rs`, `src/seat.rs`,
`src/state.rs`, `src/tiling.rs`. It must be committed (or discarded) by the
user first; phase 1 rewrites the types it uses. The implementing agent must not
start phase 1 on a dirty tree containing those changes unless the user says so.

Baseline: `cargo build` and `cargo test` pass before starting. Record any
pre-existing failures in the phase summary.

---

## Phase 1: Split model and ancestor walk (tiled, no new hit zones)

**Goal.** Tiled resize works on every edge that has a neighbour somewhere up
the tree, and corners resize both axes. Applies to: border presses (still
through today's classifier), the mod+drag binding, keyboard resize and
`xdg_toplevel.resize`. No change to hit-zone geometry yet.

### 1.1 Store container rects

- Add `pub last_applied_rect: Option<RectI>` to `ContainerNode`
  (`src/tiling.rs`). Set it in `apply_node_layout` in the `Container` arm,
  same as leaves do. Initialise to `None` everywhere a `ContainerNode` is
  built (grep `ContainerNode {`).
- Add `fn node_rect(&self, id: LayoutNodeId) -> Option<RectI>` that returns the
  leaf or container rect. Replace the `leaf_rect` uses in the resize code with
  it (the current code calls `leaf_rect` on siblings that may be containers,
  which returns `None` and silently aborts the resize; this is part of the
  bug).

### 1.2 `SplitRef` and the ancestor walk

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SplitRef { pub container: LayoutNodeId, pub first: usize }

impl WorkspaceLayout {
    /// Nearest split on `edge` (one of EDGE_*) of the subtree rooted at `node`.
    pub fn split_for_node_edge(&self, node: LayoutNodeId, edge: u32) -> Option<SplitRef>;
    /// Up to one split per axis for an edge mask (corners give two).
    pub fn splits_for_window_edges(&self, window: WindowId, edges: u32) -> SplitPair;
}
```

Algorithm for `split_for_node_edge`:

1. `axis = Horizontal` for `EDGE_LEFT`/`EDGE_RIGHT`, `Vertical` for
   `EDGE_TOP`/`EDGE_BOTTOM`. `Horizontal` means children side by side (the old
   `begin_tiled_resize` paired it with left/right).
2. `child = node`; loop: `parent = child.parent()?`; find `index` of `child`
   in `parent.children`. If `parent.axis == axis` and the edge has a neighbour
   there:
   - left/top edge and `index > 0` → return `SplitRef { parent, index - 1 }`;
   - right/bottom edge and `index + 1 < len` → return `SplitRef { parent, index }`.
3. If the axis does not match, **or it matches but that side has no
   neighbour**, set `child = parent` and continue. Reaching the root → `None`.

The extra walk is required. `split_leaf_for_drag` wraps a leaf in a new
container even when the parent already uses that axis, so two horizontal
containers can be nested. The outer edge of the inner container is the next
ancestor split. Stopping at the first matching axis misses it. Sway's
`container_find_resize_parent` (`sway/commands/resize.c`) walks the same way:
it keeps climbing while the parent layout is not parallel or the child is the
first/last sibling on that edge.

`splits_for_window_edges` keeps one split per axis. When both bits of an axis
are set it tries left/top first and falls through to right/bottom when that
side has no neighbour (the old direct-parent preference).

`SplitPair` is `struct SplitPair { horizontal: Option<SplitRef>, vertical:
Option<SplitRef> }` with `is_empty()`. `SplitDragPair` is the same shape for
drags. `begin_window_edge_drags` returns `(WorkspaceId, SplitDragPair)`.

### 1.3 `SplitDrag` replaces `TiledResizeState`

```rust
#[derive(Clone, Copy, Debug)]
pub struct SplitDrag {
    split: SplitRef,
    axis: SplitAxis,
    first_id: LayoutNodeId,
    second_id: LayoutNodeId,
    pair_weight: f64,
    initial_first_weight: f64,
    axis_span: i32,   // main-axis size of first + second, from node_rect
}
```

- `WorkspaceLayout::begin_split_drag(SplitRef) -> Option<SplitDrag>`: reads
  weights and `node_rect` of both children; `None` if `axis_span <= 1`.
- `WorkspaceLayout::apply_split_drag(&mut self, &SplitDrag, delta_px: i32) -> bool`:
  re-resolves `first`/`second` by node id inside the container (indices can
  shift if windows were added or removed during the drag; if either id is gone
  or they are no longer adjacent, return `false`). Positive `delta_px` grows
  the **first** child. Weight math is today's
  (`delta_weight = delta_px / axis_span * pair_weight`, clamp with
  `MIN_CHILD_WEIGHT`). Returns whether a weight changed; marks dirty.
- `WorkspaceLayout::split_drag_affected_windows(&SplitDrag) -> BTreeSet<WindowId>`:
  all leaves under `first_id` and `second_id` (use the existing leaf
  collection helper, `collect_leaf_windows`).
- Pointer delta → `delta_px`: `dx` for `Horizontal`, `dy` for `Vertical`. No
  sign flipping is needed because the split is not relative to a window.
- Keyboard/legacy API: rewrite `WorkspaceLayout::resize_tiled_window(window,
  edges, dx, dy)` on top of `splits_for_window_edges` + `begin_split_drag` +
  `apply_split_drag`. Sign rule to keep today's behaviour: for a right/bottom
  edge `delta_px = dx/dy` (window is `first`), for a left/top edge also
  `delta_px = dx/dy` (window is `second`, moving its left edge right shrinks
  it). Existing tests in `src/tiling.rs`, `src/window.rs`,
  `src/wayland_objects/wl_surface.rs` that call `resize_tiled_window` must keep
  passing unchanged.
- Delete `TiledResizeState`, `begin_tiled_resize`,
  `resize_tiled_window_from_state`, `resize_affected_windows` and
  `test_tiled_resize_state` once callers are migrated; update tests to the new
  API.

### 1.4 State and grab plumbing

- `State::begin_tiled_window_resize(window, edges)` →
  `State::begin_split_drags(workspace, SplitPair) -> Option<SplitDragPair>`
  plus a convenience `State::begin_window_edge_drags(window, edges)` that does
  the ancestor walk. Both call `relayout_dirty_workspaces()` first, as today.
- `State::resize_tiled_window_from_state` →
  `State::apply_split_drags(workspace, &SplitDragPair, dx, dy) -> bool`; keeps
  the snap logic (`sync_window_geometry_goal(.., Warp)` for affected windows).
- Replace `PointerInteractiveGrab::ResizeTiled` / `ActiveGrabState::ResizeTiled`
  with `ResizeSplit` (section 2.4). Update every match:
  `apply_pointer_interactive_grab`, `settle_pointer_interactive_grab`,
  `tiled_resize_active_root_surfaces`, `SeatState::active_tiled_resize`, the
  client-removal cleanup in `src/seat.rs` (the block matching
  `ResizeTiled { root_surface, .. }`), and `start_toplevel_tiled_resize`.
- Client removal: a `ResizeSplit` grab is no longer tied to one client. Drop
  it from the client-removal match. Instead, in
  `apply_pointer_interactive_grab`, abort the grab when every drag in the pair
  fails to re-resolve (container or child ids gone).
- The uncommitted snap work: `affected_tiled_resize_windows` and
  `tiled_resize_snap_windows` take the union of
  `split_drag_affected_windows` over the pair.
- `start_interactive_tiled_resize` (`src/input/grab.rs`): build the pair via
  `begin_window_edge_drags`; return `false` when empty (press falls through
  to the client, as today). Cursor: `resize_cursor_icon_names(edges)` limited
  to the edges that actually resolved (e.g. a top-right press with only a
  vertical neighbour shows `ns-resize`).
- Motion: `apply_split_drags` with `(dx, dy)` from `initial_pointer_pos`.

### 1.5 Tests (in `src/tiling.rs` tests module)

- Nested layout `H[ A, V[ B, C ] ]`: `splits_for_window_edges(C, EDGE_LEFT)`
  is the split between `A` and `V`; `C`'s `EDGE_RIGHT` is `None`;
  `C`'s `EDGE_TOP` is the split `B|C`.
- Corner: `splits_for_window_edges(C, EDGE_TOP | EDGE_LEFT)` returns both.
- `apply_split_drag` on the `A|V` split with `+40` grows `A` and shrinks both
  `B` and `C`; affected windows = `{A, B, C}`.
- Drag survives a window being added to `V` mid-drag (ids re-resolve); drag
  aborts when `V` is removed.
- Existing keyboard-resize tests keep passing.

### 1.6 Acceptance

- `cargo test` green; `cargo clippy` adds no new warnings.
- Manually: in `H[A, V[B, C]]`, pressing on C's left border resizes the
  `A|V` split; C's top-left corner border resizes both splits.

---

## Phase 2: Split handles (geometry only, not wired)

**Goal.** The layout publishes, for every workspace, the screen rectangles of
all split handles, and a pure hit-test function over them. Nothing uses it
yet.

### 2.1 Data

```rust
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SplitHandle {
    pub split: SplitRef,
    pub axis: SplitAxis,
    /// Grab strip: border of first child + inner gap + border of second child,
    /// widened to the minimum width if needed. Spans the container's cross axis.
    pub rect: RectI,
    /// Main-axis centre of the boundary (middle of the gap), for tie-breaks.
    pub center: f64,
}
```

- `WorkspaceLayout` gains `pub split_handles: Vec<SplitHandle>`, rebuilt at the
  end of every relayout of that workspace (the function that walks
  `apply_node_layout` from the root; find where `layout.dirty = false` is
  set). Empty when the workspace has a fullscreen window or a single tile.
- Strip for a `Horizontal` container with children rects `a` (first) and `b`
  (second), border `bw = state.frame_insets().left` (pass it in via the
  existing `decoration_insets` map or as a parameter; tiled frames are uniform):
  - `x1 = a.x2() - bw`, `x2 = b.x + bw`; `y1 = container.y`, `y2 = container.y2()`.
  - Minimum width `min_w = max(resize_grab_extent, 4)`: if `x2 - x1 < min_w`,
    widen symmetrically around the gap centre.
  - `Vertical` is the same with x/y swapped.
- Child rects come from `node_rect` (phase 1). Container rect edges coincide
  with their children's outer frame edges, so nested splits line up.
- No handle on the workspace's outer edges, by construction (decision: outer
  edges have no zone).
- `apply_workspace_layout` takes a private `SplitHandleParams { border,
  grab_extent }`. Relayout passes `state.frame_insets().left` and
  `state.config.decorations.resize_grab_extent` (default
  `RESIZE_GRAB_EXTENT_DEFAULT`, `10`, in `src/config.rs`). A strip narrower
  than `max(grab_extent, 4)` is widened to exactly that span, centered on the
  gap with `round`. Hit testing uses `rect_contains_point`, whose far edge is
  included.

### 2.2 Hit test

```rust
pub fn split_handles_at(handles: &[SplitHandle], p: (f64, f64), corner_len: f64)
    -> Option<(SplitPair, u32 /* cursor edges */)>;
```

1. **Primary**: handles whose `rect` contains `p`. If none → `None`. If
   several (tiny tiles), keep, per axis, the one with the smallest
   `|p_main - center|`. If both axes contain `p` (an intersection) keep both.
2. **Corner capture**: if only one axis matched, look at handles of the other
   axis; take the one with the smallest Chebyshev distance from `p` to its
   `rect`; include it if that distance `<= corner_len`. `corner_len` is the
   same `rounding + border + 10` as floating windows (phase 3).
3. **Cursor edges** (for `resize_cursor_icon_names`): a single horizontal-axis
   split → `Left|Right` cursor (`ew-resize`): return `EDGE_RIGHT`; single
   vertical → `EDGE_BOTTOM`. Two splits → pick the diagonal from which side
   of each handle centre `p` is: (left of the vertical boundary and above the
   horizontal one) or (right and below) → `BottomRight` (`nwse`), otherwise
   `BottomLeft` (`nesw`).

Put `split_handles_at` in `src/tiling.rs` (it is layout geometry) or a small
`src/tiling/split_handles.rs` if `tiling.rs` gets too large; it must not touch
`State`.

### 2.3 Tests

- `H[A, B]` with `inner_gap = 10`, `border = 2`: one handle, `rect.width = 14`,
  full container height. Point in the gap hits it; point in `A`'s content does
  not; point on `A`'s outer left border does not.
- `inner_gap = 0`, `border = 0`, extent `10`: handle widened to 10px.
- `H[A, V[B, C]]`: point on the `A|V` strip within `corner_len` of the `B|C`
  strip returns both splits and a diagonal cursor; far from it returns one.
- Fullscreen workspace → no handles.

---

## Phase 3: Unified zones for press and hover (floating + tiled)

**Goal.** One classifier drives press and hover. Floating windows get the
border+extent ring with real corners; tiled windows resize only through split
handles (border and gap alike). Zones still sit *inside the pick result of the
window under the pointer* in this phase; overlapping other windows comes in
phase 4.

### 3.1 Config

- `decorations.resize_grab_extent: i32`, default `10`, clamped to `>= 0` on
  load (`src/config.rs`, `DecorationsConfig`; it uses
  `serde(deny_unknown_fields)`, so add the field to the struct and its
  `Default`). Document in `config.toml.example` next to
  `[decorations.border]`. Live reload must work (read from `state.config` at
  use time, never cached). `SplitHandleParams::from_state` reads it, which is
  the workspace relayout and the predictive layout.
- `const RESIZE_CORNER_LEEWAY: i32 = 10;` in `resize_zone.rs`.
- Floating zones use `frame_rect_global` / `content_rect_global`, including when
  `decoration_layout()` is `None` (`border.size = 0`, so the frame equals the
  content). Curved corners still resolve. The outward extent is not picked
  until phase 4.
- A popup hit under a zone suppresses the zone and keeps the popup's
  `surface_focus`. Phase 4 states the same rule for the extent outside the frame.

### 3.2 `src/input/resize_zone.rs`

```rust
pub(crate) struct FrameZoneParams {
    pub frame: RectI,            // DecorationFrameLayout::frame_rect
    pub content: RectI,          // client_window_rect
    pub extent: i32,             // resize_grab_extent
    pub corner_len: i32,         // corner_len(rounding, border)
    pub content_clip: Option<RootSurfaceClip>, // State::root_surface_window_clip, unwrapped
}

pub(crate) fn corner_len(rounding: i32, border: i32) -> i32 {
    rounding.max(0) + border.max(0) + RESIZE_CORNER_LEEWAY
}

pub(crate) fn floating_resize_edges(p: &FrameZoneParams, pos: (f64, f64)) -> Option<u32>;
```

Rules for `floating_resize_edges` (all in `f64`, no `round()`; today's
rounding shifts the left/top boundary by half a pixel):

1. `grab = frame` inflated by `extent` on every side. Outside `grab` → `None`.
2. Let `c = content`, `k = min(corner_len, c.width / 2, c.height / 2)` so a
   small window is not all corners.
3. Inside `c`: return a corner only if `content_clip` is set and the point is
   outside the clip (the transparent curved corner); the corner is the
   quadrant of `c` containing the point. Otherwise `None` (client content).
4. Above `c` (`y < c.y`): `Top`, plus `Left` if `x < c.x + k`, `Right` if
   `x >= c.x2() - k`.
   Below `c` (`y >= c.y2()`): same with `Bottom`.
   Beside `c`: `Left` if `x < c.x` else `Right`, plus `Top` if `y < c.y + k`,
   `Bottom` if `y >= c.y2() - k`.
5. Return the `ResizeEdge` bit combination (`ResizeEdge::*` as `u32`).

Unit tests (no `State`): every edge and corner, the extent outside the frame,
`border = 0` still gives a zone of `extent`, a curved-corner point inside
`content` with a clip, a point in content far from corners → `None`, a 30x30
window clamps `k`.

### 3.3 Zone computation in the pick

In `src/input/pick.rs`, extend `ScenePick` with `zone: Option<CompositorZone>`
(types in section 2.2, put them in `src/input/types.rs`). In `pick_roots`, when
a root is selected (its surface or `window_target_rect` contains the point),
compute its zone:

- Floating window (`!state.window_is_tiled(window)`), allowed by
  `window_allows_compositor_interaction`, **not maximized**, not fullscreen:
  `floating_resize_edges` from the committed frame and content rects (a missing
  `decoration_layout()` still has a content box, so a curved corner works with
  `border.size = 0`). In this phase the hit still requires the point inside
  `window_target_rect`, i.e. inside the frame; the outward extent is activated
  in phase 4.
- Tiled window: `split_handles_at(&workspace.layout.split_handles, p,
  corner_len)` on its workspace. `p` is the pointer mapped into that root's
  logical layout, the same point used for `window_target_rect`.
- If a zone is found and the root's own surface hit is a popup, drop the zone
  and keep the popup focus. Otherwise set `surface_focus = None`. (Inside a
  floating curved corner the client's input region is still under the pointer;
  the zone must win.)

### 3.4 Wire consumers

- `window_hit_at` / `WindowHit`: replace `semantics: HitSemantics` with the
  pick's `zone`. Keep `binding_resize_edges` (thirds) for mod+drag.
- `begin_decoration_pointer_action`:
  - `WindowResize { target, edges }` → `InteractionIntent::StartResize(target, edges)`
    (floating path, `start_interactive_resize`, unchanged).
  - `SplitResize { workspace, splits, cursor_edges }` → new
    `InteractionIntent::StartSplitResize { workspace, splits, cursor_edges,
    origin: Option<WindowSnapshot> }`, handled in `apply_interaction_intent`
    by a new `start_interactive_split_resize` (builds drags with
    `State::begin_split_drags`, starts the `ResizeSplit` grab, compositor
    cursor). Keyboard focus follows `prepare_window_for_pointer_grab`, which
    leaves focus alone when the window refuses it (tooltip, utility, `WM_HINTS`
    input off). From a gap, don't change focus.
- `start_window_grab` with a tiled window and `StartResize(_, edges)` (mod+drag
  and `xdg_toplevel.resize`): convert to the split path through
  `begin_window_edge_drags` (phase 1).
- Hover: `decoration_hover_cursor_icon_names` reads `zone`:
  `WindowResize` → `resize_cursor_icon_names(edges)`, `SplitResize` →
  `resize_cursor_icon_names(cursor_edges)`.
- Pointer focus: `refresh_pointer_focus` already uses `surface_focus`; since it
  is `None` inside a zone, the client gets a leave and
  `update_idle_pointer_cursor` shows the resize cursor. Check that the
  client-cursor path (`visible_cursor_owner_client`) behaves.
- Delete `classify_window_semantics`, `HitSemantics`, the `CompositorMove`
  border branch, `border_resize_height`/`top_resize_limit`, and the
  `root_surface_clip` check that blocked corners. Grep for `titlebar_rect`:
  remove it if nothing else reads it.

### 3.5 Tests

- Update `visual_box_receives_pointer_hits_and_resize_edges` (`pick.rs`) and
  add: floating corner with `rounding = 20, border = 10` resolves to a
  diagonal; maximized floating window → no zone; tiled outer border → no zone
  and the press is not intercepted (an SSD border has no client surface, so
  focus stays empty; content on that outer side keeps the client); tiled
  border next to a neighbour → `SplitResize`. The new cases live next to the
  existing hit tests in `src/seat.rs`.
- Hover and press agree: a test that compares `decoration_hover_cursor_icon_names`
  with the intent produced at the same point for a grid of points.

### 3.6 Acceptance

- Floating: all 4 edges and 4 corners resize, including with rounding.
- Tiled: every inner border resizes the right split (including nested); outer
  borders do nothing; corners next to two splits resize both.
- Known gap at the end of this phase: with `border.size = 0` there is no frame
  ring, so floating windows only resize from curved corners; the outward
  extent arrives in phase 4. Say so in the phase summary.

---

## Phase 4: Zones beyond the window (extent and gaps)

**Goal.** The floating extent outside the frame and the tiled gap work, with
correct stacking: popups and layers above win; a floating window's extent
wins over whatever is below it; split handles sit just above the tiled
windows.

### 4.1 Floating extent in the pick

In `pick_roots`, for each root in top-down order, *before* testing its surface:

- If it is an eligible floating window (same rules as 3.3), compute
  `floating_resize_edges` with the point; this now also matches the ring
  outside the frame. If `Some`, return immediately. A popup of this root
  keeps `surface_focus` and the zone is `None` (same rule as phase 3). Any
  other hit is dropped: `surface_focus: None`, `window_target: Some(target)`,
  `zone: WindowResize`.
- `Role` has no popup variant (`XdgSurface` covers toplevels and popups).
  Walk subsurface `parent_surface` links, then `State::popup_parent_surface`
  (`is_popup_root_surface`), until this root or a surface that is not a popup.
- Keep `window_target_rect` unchanged for focus semantics; do not inflate it.
  The extent only produces a zone, never a focus target.

### 4.2 Gap handles in the stacking order

Tiled windows and floating windows share `CompositionTier::Content`; layers
use `Background`/`Bottom`/`Top`/`Overlay` (`src/scene/output_composition.rs`).
The handle layer must sit above tiled windows and below floating ones:

- Compute once per pick: `handle_hit = split_handles_at(...)` on the active
  workspace of the pointer's output (`pointer_output` +
  the output→active-workspace lookup in `State`, ~`src/state.rs:1312`).
- While walking roots top-down, the first time a root is a tiled window, or
  has tier `Bottom`/`Background`, or the walk ends: if `handle_hit` is
  `Some`, return `SplitResize` with `surface_focus: None`. `window_target` is
  the tiled window whose frame contains the point (the border, or a handle
  widened into that tile); a pure gap leaves it `None`.
- Roots above that point (floating windows, `Top`/`Overlay` layers, popups)
  are tested normally first and win. `compose_output` entries carry `tier`;
  `pick_roots` receives `(root, tier)` pairs. The output-less fallback path
  (`compose_global_root_order`) passes no tier and no handle hit.
- A pure gap has `window_target: None`. Hover
  (`decoration_hover_cursor_icon_names`) and press
  (`window_interaction_intent_at`) read `scene_pick.zone` directly, so the gap
  still sets the resize cursor and starts `StartSplitResize` with
  `origin: None`. `window_hit_at` still requires a window; mod+drag does not
  start from a gap.

### 4.3 Tests

- Floating window over a tiled window: point 5px outside the floating frame,
  over tiled content → `WindowResize` of the floating window; tiled client
  gets no pointer focus.
- Popup of the floating window inside that extent → popup gets focus, no zone.
- Gap between two tiles → `SplitResize`; same point with a floating window
  covering it → floating window's content/zone.
- A `Top` layer surface (bar) over a gap → bar wins.
- `border.size = 0`, floating: zone of width `extent` outside the content.

### 4.4 Acceptance

- Manual on the user's config (`border.size = 10`, `rounding = 20`,
  gaps 10): floating windows grab up to 10px outside the border; tiled gaps
  resize; the bar and popups keep working; hovering shows the right cursor
  everywhere a press would resize, and nowhere else.

---

## Phase 5: Cleanup and documentation

- The old helpers are already gone (`classify_window_semantics`,
  `HitSemantics`, `border_resize_height`, `top_resize_limit`, `titlebar_rect`).
  `resize_edges_for_pointer` stays. Mod+drag and `xdg_toplevel.resize` use it
  on the binding rect.
- `config.toml.example` already documents `resize_grab_extent`: the extra
  pixels outside a floating frame, tiled resize through the split's borders
  and gap, and edges with no neighbour left alone.
- `ARCHITECTURE.md` section 18, "Interactive resize": `CompositorZone` is the
  one decision for press and hover, split handles, the `ResizeSplit` grab,
  and the stacking order.
- This file stays at the repository root, next to the other `*_PLAN.md`
  files. There is no `docs/` folder.

## Notes for implementing agents

- Work phase by phase; stop after your phase, run `cargo build`, `cargo test`,
  `cargo clippy`, and report what changed and anything left undone.
- Commit messages in this repo are one plain sentence ending with a period
  (see `git log`).
- Keep geometry pure and tested; keep `State` access at the edges
  (`pick.rs`, `interaction.rs`, `grab.rs`).
- Do not cache config values; read `state.config` when computing zones so
  reloads apply.
- If a phase's assumption here turns out wrong in the code, fix the plan
  section in this file as part of the phase so later agents see it.
