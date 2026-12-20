# Tiled content during resize: stretch while waiting, anchor otherwise

Plan for fixing the "far edge moves" artifact when a tiled window changes size.
It is split into phases that are meant to be implemented one at a time, each by
a fresh agent. Every phase leaves the tree building, tested and usable. Read the
whole document before starting any phase; later phases use names introduced
earlier.

## 0. The problem

A tiled window's tile (its layout slot) changes immediately on every resize
step: the border, shadow and rounded clip jump to the new tile. The client only
gets a configure with the new size and answers later (a few ms for fast apps,
30-100 ms for Electron/Firefox, never for a hung app). Meanwhile its old-size
buffer is placed at the **tile's top-left**:

- `build_committed_root_geometry`, tiled branch (`src/root_geometry.rs`, the
  `if let Some(allocation) = layout_allocation` arm): `computed_root_pos =
  content_rect_global.origin - window_geometry.origin`.

So when the top or left edge moves, the whole content shifts with it and the
opposite (bottom/right) side shows an empty strip (tile grew) or is cut off by
the hard SSD clip (tile shrank), until the client commits the new size. The
mouse resize repeats this every step, so the far edge jitters.

Floating windows don't have it: their frame is derived from the buffer
(`inflate_rect_with_insets(logical_window_rect_global, ..)`) and
`apply_resize_anchor` moves them on commit, so frame and content change
together.

Hyprland (checked in `~/github/Hyprland`) has the same artifact: it warps the
window box and draws the old buffer from the box's top-left (crop if larger,
gap if smaller during interactive resize). We do better.

## 1. Decisions (answered by the user)

| Topic | Decision |
| --- | --- |
| Approach | **C with A fallback**: while the client has not answered the new size, stretch its last buffer to fill the tile exactly. When it has answered with a size that still doesn't fill the tile, draw it unscaled, pinned to the tile edges that did not move. |
| Scope of stretching | **Every tiled size change**: mouse drag, keyboard resize, relayouts from windows opening/closing/moving, layout animations. |
| Leftover area when the client's answer doesn't fill the tile | **Nothing** (transparent, as today). |
| Cap on stretch ratio | **None.** |
| Config option | **None**, always on. |

Additional decisions made while planning (change them here before
implementation if you disagree):

- **Floating windows are unchanged.** Their frame already follows their
  buffer, so both mechanisms are no-ops for them; the code must not special-case
  them beyond "only tiled roots".
- **Fullscreen windows are excluded** (no stretch, no anchor; today's
  placement).
- **Xwayland windows get A only, never C.** Tema has no `_NET_WM_SYNC_REQUEST`
  support (no match for `SYNC_REQUEST` in `src/xwayland` / `src/x11`), so
  there is no reliable "the app answered" signal. If sync-request support is
  added later, phase 3's signal is the one place to extend.
- **Popups keep today's behaviour**: they are part of the root's surface tree
  and are scaled together with it (`map_layout_rect` already scales "popups
  that stick out" around the origin). Pointer mapping uses the same pair, so
  input stays consistent. Popups rarely exist during a resize.
- **Subsurfaces** (video, browser compositing layers) scale together with the
  main surface; that keeps them aligned with it.
- **Window capture** (`src/capture.rs`, toplevel capture) is out of scope: it
  keeps capturing the unscaled buffer.
- `SNAP_TILED_RESIZE` is unchanged.

## 2. Target architecture

### 2.1 Vocabulary

- **Tile frame**: `CommittedRootGeometry::layout_rect_global` for a tiled
  window (the layout slot including the border).
- **Tile content**: `content_rect_global()` (tile frame minus decoration
  insets). What the client was asked to fill.
- **Client content**: where the client's *current* buffer's window geometry
  sits in global space: `logical_window_rect_global()` once phase 1 makes it
  the real placement. Its size is the committed window-geometry size.
- **Visual frame**: `geometry_animation.visual_rect()` (animated or snapped
  box), falling back to the tile frame. **Visual content**: visual frame minus
  insets.
- **Content basis**: the tile content rect the client's current buffer size
  was produced for (last time sizes matched). Used to know which tile edges
  moved since.

### 2.2 Two independent pieces, one decision point

```
               placement (A)                    scale (C)
tile ──► anchored client content rect ──► mapped into visual content box
          (root_pos, committed geometry)      (render + pointer, one pair)
```

- **Placement (A)** lives in geometry: `build_committed_root_geometry` places a
  tiled client's buffer pinned to the tile edges that did not move since the
  content basis. Everything that reads `root_pos` (render, input, popups,
  frame callbacks, outputs) follows automatically. Unscaled.
- **Scale (C)** lives in one function, `State::window_render_mapping(root)`,
  which returns the rectangle pairs the renderer and the pointer code use.
  While the client is still answering a size request, the content pair maps
  the client content rect onto the visual content box: a stretch. Otherwise it
  is today's animation mapping (or identity).

Because C maps *from* the anchored placement, A and C compose without special
cases: when stretching stops, the content is drawn exactly where A put it.

### 2.3 The mapping type

```rust
// src/render/visual.rs (pure types/helpers live next to map_layout_rect)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RectMapping { pub logical: RectI, pub visual: RectI }

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WindowRenderMapping {
    /// Border, shadow, rounded clip: tile frame -> visual frame.
    pub frame: Option<RectMapping>,
    /// Surfaces of the root tree and pointer coordinates:
    /// client content -> visual content.
    pub content: Option<RectMapping>,
}
```

`None` means identity. Each is `None` when `logical == visual`.

## 3. Prerequisites

- `cargo build` and `cargo test` pass on a clean tree; record pre-existing
  failures.
- The resize work in `RESIZE_PLAN.md` is committed (it is, as of `bc727e3`).

---

## Phase 1: Anchor placement (option A) for tiled windows

**Goal.** A tiled client's buffer is placed against the tile edges that did not
move since its size last matched. No scaling yet. After this phase, dragging
the top edge leaves the content's bottom fixed; the gap/crop appears only at
the dragged edge.

### 1.1 Content basis

- Add to `ManagedWindowState` (`src/state.rs`):
  ```rust
  /// Tile content rect the client's current buffer size was produced for.
  /// Updated whenever the committed window-geometry size equals the tile
  /// content size. `None` until that first happens.
  pub tiled_content_basis: Option<RectI>,
  ```
  Initialise to `None` everywhere `ManagedWindowState` is built (grep
  `resize_anchor: None,` to find them: `src/state.rs`,
  `src/input/pointer_lock.rs`, `src/wayland_objects/xdg_session_manager_v1.rs`).
  Clear it when the mode changes (`set_window_floating`,
  `float_window_for_drag`, `retile_window_after_drag`) and when entering
  fullscreen. Do not clear it when a floating `resize_anchor` is dropped:
  those sites are not leaving tiling.
- `State::refresh_tiled_content_basis(&mut self, root) -> bool`: if the root
  is a tiled, non-fullscreen managed window and the committed window-geometry
  size equals `content_rect_global()` size, set `tiled_content_basis =
  Some(content_rect_global())`. Return whether it changed.
- Call it:
  1. after a root commit, next to `apply_resize_anchor` in the commit path
     (`src/wayland_objects/wl_surface.rs`, the block that calls
     `apply_resize_anchor` / `snap_settled_floating_geometry` /
     `clear_resize_anchor_if_idle`);
  2. at the end of `relayout_dirty_workspaces_with_motion`
     (`src/tiling.rs`) for every window whose allocation changed. This makes
     a pure move (tile moved, size unchanged, buffer already that size) update
     the basis immediately, so moves never anchor.

### 1.2 Anchor rule (pure)

New pure function in `src/root_geometry.rs`:

```rust
/// Global top-left of the client content inside `tile_content`, for a buffer
/// whose window geometry is `client_size`.
pub fn anchored_content_origin(
    tile_content: RectI,
    basis: Option<RectI>,
    client_size: (i32, i32),
) -> (i32, i32);
```

Per axis (x shown; y is the same with top/bottom):
- No basis, or sizes equal (`client_size.0 == tile_content.width`) →
  `tile_content.x`.
- `left_moved = tile_content.x != basis.x`,
  `right_moved = tile_content.x2() != basis.x2()`.
- If `left_moved && !right_moved` → pin right:
  `tile_content.x2() - client_size.0`.
- Otherwise → pin left: `tile_content.x`.

So: top drag pins bottom; left drag pins right; right/bottom drags, moves and
"both edges moved" keep today's top-left placement.

Unit tests: every case above, plus a client larger than the tile (pin right
gives an origin left of `tile_content.x`; that's intended: the overflow is on
the dragged side and the hard clip hides it).

### 1.3 Use it in the geometry builder

In `build_committed_root_geometry`, tiled branch, replace the origin used for
`computed_root_pos`:

```rust
let client_size = effective_window_geometry.map(|g| (g.width, g.height));
let origin = match client_size {
    Some(size) if !allocation.fullscreen && is_tiled => anchored_content_origin(
        content_rect_global, basis, size),
    _ => (content_rect_global.x, content_rect_global.y),
};
computed_root_pos = (origin.0 - window_geometry.x, origin.1 - window_geometry.y);
```

- `basis` comes from `state.managed_window(surface_id)` (read-only; the
  builder already takes `&State`).
- Check the geometry cache (`resolve_committed_root_geometry_with_overrides`,
  `cached_geometry_reusable_for_overrides`, `mark_root_geometry_dirty`): the
  basis is a new input, so changing it must invalidate the root's cached
  geometry. `refresh_tiled_content_basis` calls `mark_root_geometry_dirty(root)`
  when it changes.
- `content_rect_global()` stays the tile content rect. It comes from
  `layout_rect_global` and does not follow `root_pos`.
  `logical_window_rect_global()` is the client window geometry translated by
  `root_pos` (it is not the tile content; a mismatched buffer is a different
  size, see the server-side decoration geometry test). Add
  `client_content_rect_global` as that same projection, so later phases have
  a name for the placed buffer. For floating windows it equals
  `content_rect_global()`; assert this in a test.
- If the root position changed because of the anchor, the commit path already
  sends `position_changed` / output updates for floating anchors. Tiled
  `root_pos` is computed rather than stored, so `sync_anchored_root_position`
  writes it onto the surface and the same `moved` flag drives that refresh.
  Damage the new buffer at the previous surface position: a geometry rebuild
  already uses the anchored origin, unlike the floating anchor which moves
  the surface after the first bounds read.

### 1.4 Tests

- Geometry test: tiled window, basis = tile content, tile top moves up by 40
  with an unchanged buffer → `root_pos.y` is 40 lower than the tile content
  top, i.e. buffer bottom == tile content bottom.
- Same for left edge → pinned right.
- After a commit with the new size, basis updates and placement is the tile's
  top-left again.
- Pure move (tile translated, same size): basis follows, placement follows
  the tile, no anchor offset.
- Floating windows: geometry unchanged by this phase (existing floating
  anchor tests in `src/tiling.rs` keep passing).

### 1.5 Acceptance

- `cargo test` green, `cargo clippy` adds no warnings.
- Manual: drag a tiled window's top edge with a slow client (e.g. Firefox):
  the bottom of the content stays still; the mismatch is only at the top.

---

## Phase 2: One source for render/pointer mappings (pure refactor)

**Goal.** Every place that maps a window between logical and visual space gets
its rectangles from one function. No behaviour change.

### 2.1 Current duplicates to replace

1. `src/drm.rs`, in the per-root scene item builder (~line 8760):
   `logical_layout = committed_root_geometry(..).layout_rect_global`,
   `visual_layout = geometry_animation.visual_rect()`, then
   `geometry_scale`, `place_visual_frame`, `allow_direct_scanout`,
   `scale_scene_items_into_visual_box`.
2. `State::geometry_scale_for_surface` (`src/state.rs` ~2670), used by
   `logical_pointer_for_surface` / `visual_pointer_for_surface`.
3. `src/input/grab.rs` ~line 445 (direct floating move keeps the grabbed point
   under the cursor): reads `root_geometry_cache` + `visual_rect()`.
4. `src/input/pick.rs` (~1240-1300): those `visual_rect()` uses are test
   assertions of the animation itself, not a layout/visual pair. Left as they
   are. `geometry_sample_influence` also calls `place_visual_frame` with a
   caller-supplied rect for damage bounds, not the window's mapping.

### 2.2 New API

- Types `RectMapping` and `WindowRenderMapping` (section 2.3) in
  `src/render/visual.rs`, with `RectMapping::map_rect`, `map_point`,
  `unmap_point` wrapping the existing free functions.
- `State::window_render_mapping(&self, root) -> WindowRenderMapping`. In this
  phase: `frame = content = Some((layout_rect_global, visual_rect))` when they
  differ, exactly today's pair.
- Renderer: `place_visual_frame` uses `mapping.frame`;
  `scale_scene_items_into_visual_box` uses `mapping.content`;
  `allow_direct_scanout` requires both `None`.
- Pointer: `logical_pointer_for_surface` / `visual_pointer_for_surface` use
  `mapping.content` of the surface's root. Delete `geometry_scale_for_surface`.
- `grab.rs` direct move: `mapping.frame`. The move request is dispatched
  while the toplevel object is grabbed, and `State::toplevel` panics in that
  state, so the mapping reads the geometry cache instead of rebuilding. An
  empty cache falls back to the intent's `target_rect`, which is what this
  path did before.

### 2.3 Tests

Existing tests must pass unchanged. Add one test asserting that for a window
mid-animation, `window_render_mapping` returns the same pair the old code
computed.

---

## Phase 3: "Client is answering a size" signal

**Goal.** A single predicate telling whether a tiled window's current buffer
size is still in transition (tema asked for a size and the client has not
answered it yet), as opposed to "the client answered and chose its size".

### 3.1 Semantics

`XdgSurface::size_request_pending(&self, committed_size: (i32, i32)) -> bool`
is true when any of:

1. a configure **with a size different from `committed_size`** is in
   `pending_configures` (sent, not acked);
2. `deferred_resize_configure` is set (a newer size is waiting to be sent);
3. `resize_throttle` is set (acked/sent but not yet committed). This is what
   `resize_configure_outstanding()` already covers for 2 and 3; reuse it.
4. the newest acked toplevel configure has a real size different from
   `committed_size`, and no commit has followed that ack
   (`last_acked_committed`). Ordinary layout configures do not set
   `resize_throttle` — only the throttled resize paths do — so this is what
   keeps the request pending between ack and commit.

It is false once the client has committed after the newest size configure,
whatever size it committed. The commit marks that ack as committed and
clears the throttle.

Check how `PendingConfigure` stores the toplevel size (look at the
`pending_configures.push_back(PendingConfigure { .. })` sites and
`apply_acked_configure`). A configure with size `0x0` (client chooses)
counts as "no size request".

### 3.2 State wrapper

```rust
/// True while tema has asked this tiled window for a size it has not answered yet.
pub(crate) fn tiled_size_answer_pending(&self, root: Resolved<WlSurfaceId>) -> bool;
```

- `false` for floating, fullscreen, non-managed and Xwayland roots (decision:
  Xwayland gets A only).
- Uses the committed window-geometry size from the root's committed geometry.

### 3.3 Tests (in `src/wayland_objects/xdg_surface.rs` tests)

- configure(new size) sent → true; acked → still true; commit with that size
  → false.
- configure(new size), client acks and commits a *different* size (min size)
  → false.
- throttled: second size deferred while first is in flight → true until the
  deferred one is sent, acked and committed.
- state-only configure (activated) with the same size → false.
- Hung client (never acks) → stays true.

---

## Phase 4: Stretch (option C)

**Goal.** While `tiled_size_answer_pending(root)`, the client's buffer fills
the visual content box exactly. Otherwise placement from phase 1 applies,
unscaled (plus any running layout animation, as today).

### 4.1 Mapping rule

In `State::window_render_mapping(root)`:

```
frame_logical  = tile frame (layout_rect_global)
visual_frame   = geometry_animation.visual_rect() or tile frame
frame          = (frame_logical -> visual_frame), None if equal

visual_content = visual_frame shrunk by decoration_insets
content_logical =
    if tiled && !fullscreen && tiled_size_answer_pending(root)
        client_content_rect_global()          // stretch: old buffer -> box
    else
        content_rect_global()                 // tile content -> box (insets stay unscaled)
content        = (content_logical -> visual_content), None if equal
```

Notes for the implementer:
- In the non-stretch case this maps tile content → visual content instead of
  today's tile frame → visual frame. For a running animation these differ by
  how the border insets are scaled; the new form keeps surfaces exactly inside
  the border during animations. That is intended; adjust tests that pinned
  the old values and say so in the summary.
- When not stretching and the client content is smaller/larger than the tile
  content (client refused the size), the mapping is identity (or the
  animation's), and phase 1's anchored placement shows unscaled. That is the A
  fallback; nothing extra to do.
- `map_layout_rect` maps any rect, including subsurfaces/popups outside the
  content rect, by scaling around the logical origin. That is the intended
  behaviour for subsurfaces and popups (section 1).
- Rounded clip: `place_visual_frame` repositions the clip to the visual content
  rect; the stretched buffer now fills it exactly. Verify the hard SSD clip
  (`WindowClip::Frame`) uses that visual content rect and not the tile content.

### 4.2 Renderer consequences to verify

- Opaque regions and direct scanout are already dropped for scaled items
  (`scale_scene_items_into_visual_box`); scanout is re-enabled once mapping is
  identity again.
- **Damage at the end of a stretch**: when the client commits its new size,
  mapping goes from stretch to identity. The commit damages the new buffer
  area, which equals the tile content in the matched case. Verify with the
  mock renderer (`src/render/mock.rs`) or an existing damage test that the
  whole visual content box is repainted on that transition; if not, damage
  `root_surface_visual_damage_rect(root)` when `window_render_mapping` changes
  between frames (store the last mapping per root in the drm scene state, or
  damage whenever `tiled_size_answer_pending` flips, from the commit path).
- **Damage at the start**: relayout already damages old and new visual
  rects for affected windows; confirm with a test.
- Sampling: stretched textures use the existing linear sampler (text is a
  bit soft while stretched). Check that the Vulkan path
  (`src/render/vulkan/pipeline.rs`) and GLES path both handle non-1:1 item
  bounds today (they do for animations).

### 4.3 Pointer

No new code: `logical_pointer_for_surface` already uses `mapping.content`
(phase 2), so a click on a stretched window lands at the right buffer
coordinate. Add a test: stretched tiled window, pointer at the visual content
bottom-right maps to the buffer's bottom-right.

### 4.4 Tests

- Tiled window, tile grows by 40 at the top, configure pending →
  `mapping.content == (client content rect (anchored, old size) -> visual
  content)`; `mapping.frame` is `None` when snapped.
- Same window after ack+commit of the new size → `mapping.content == None`.
- After ack+commit of a smaller size (min-size client) → `None`, and
  `client_content_rect_global()` is pinned per phase 1.
- Floating window during interactive resize → no stretch (unchanged).
- Xwayland tiled window → never stretched.
- Fullscreen → never stretched.

### 4.5 Acceptance

- Manual on the user's setup (`border.size = 10`, `rounding = 20`, gaps 10):
  - Drag a tiled top edge with foot and with Firefox: content always touches
    all four sides of the border; no edge jumps; text slightly soft while
    dragging, sharp when the app catches up.
  - Open a third window in a split (relayout with animation): the shrinking
    tiles squash their old content smoothly instead of being cropped.
  - A fixed-size or min-size app in a too-small tile: after it answers, it is
    drawn unscaled, pinned to the edges that didn't move, with the leftover
    area empty.
  - Click inside a window while it is stretched (e.g. right after releasing a
    drag on a slow app): the click lands on the right element.

---

## Phase 5: Cleanup and documentation

- Dead-code pass: `geometry_scale_for_surface` was already removed in phase 2.
  The remaining `layout_rect_global` uses next to `visual_rect()` are
  `window_render_mapping` itself, `geometry_sample_influence` (damage samples,
  deliberately not the window pair), animation damage, and tests. Nothing
  further to delete.
- `ARCHITECTURE.md` section 18, "Tiled content during resize": content basis
  and anchor placement, `window_render_mapping` as the single source of
  logical↔visual mappings (render and input), the stretch gate
  (`tiled_size_answer_pending`), Xwayland limitation.
- Doc comments on `SNAP_TILED_RESIZE` and `apply_split_drags`: stretching
  hides the client latency during a snapped resize.
- The plan stays at the repo root, with the other plans.

## Notes for implementing agents

- Work one phase at a time; stop after it, run `cargo build`, `cargo test`,
  `cargo clippy`, and report what changed, what you verified manually or
  could not, and anything left undone.
- Commit messages in this repo are one plain sentence ending with a period
  (see `git log`).
- Keep the rules pure and unit-tested (`anchored_content_origin`, the mapping
  rule); keep `State` access at the edges.
- If an assumption in this plan is wrong in the code, fix the relevant section
  of this file in the same phase so later agents see it.
