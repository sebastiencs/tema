# Draw the drag icon and IME popups: one overlay step (option 3a)

Work directly on the `xdg-protos` branch in `/home/sebastien/travaux/xdg-protos`,
on top of `4464bb3` ("Skip drag icon and cursor output refresh when their
outputs are unchanged"). Do the phases **in order, one commit per phase**.
Each phase must build and keep `cargo test` green before the next one.
Touch only the files a phase names. Commit subjects: short, imperative, no
prefix, like the existing history.

Line numbers are from `4464bb3`; search by function name if they drifted.

---

## Background (read once)

### The bug
While Firefox drags a tab, the 170×108 tab thumbnail (a `wl_surface` with the
drag-icon role) is never visible. Since the drag performance fixes the drag
itself works (no lag, no `SYN_DROPPED`, no flip-watchdog lines), but the icon
is still not drawn.

### Why
Frame building in `src/drm.rs` keeps two parallel lists per output:

- `items: Vec<SceneItem>` — the textures, with damage, scanout info, frame
  callback surfaces and presentation feedbacks.
- `frame_elements: Vec<RecordedFrameElement>` — **what is actually painted and
  in which order**. `RecordedFrameElement::Texture { phase, item_index }`
  points into `items`; `RecordedFrameElement::Effect { .. }` draws borders,
  shadows, blur, dim.

`build_output_frame_recipe` (≈ `drm.rs:8427`) builds the painted frame only
from `frame_elements`. An item that has no `Texture` element is never painted,
even though it still counts for damage and still gets frame callbacks (that is
why Firefox keeps sending thumbnails).

In `collect_render_items_for_output_view` (≈ `drm.rs:8128`) windows and layers
record both lists. Two later steps only append to `items`:

```rust
// ≈ drm.rs:8199–8216
collect_input_popup_render_items(state, drm_id, drm_crtc_id, output_id, output_bounds,
                                 &mut items, &mut retired_candidates);
collect_dnd_render_items(state, drm_id, drm_crtc_id, output_id, output_bounds,
                         &mut items, &mut retired_candidates);
```

Neither takes `frame_elements`, so **IME input popups and the drag icon are
both invisible**. The software cursor does it right: it is carried as a
separate `software_cursor_items` list into `render_planner::build_frame_plan`,
and `incorporate_software_cursor` (≈ `src/drm/render_planner.rs:227`) appends
the items *and* pushes `Texture { phase: FramePhase::Overlay, .. }` elements
for them, unless a hardware cursor plane is used.

### The fix (decided)
Replace the two calls with one ordered overlay step,
`collect_overlay_render_items`, which:
1. returns early while the session is locking/locked/abandoned
   (`state.session_lock.input_gated()`), for **both** overlays;
2. appends IME popups, then the drag icon (same order as jay,
   `~/github/jay/src/gfx_api.rs` ≈ 1235–1270, and as Hyprland, which draws the
   drag icon last in its monitor pass);
3. records a `Texture { phase: FramePhase::Overlay, item_index }` element for
   every item it appended.

The software cursor is still added later by `incorporate_software_cursor`,
so the final paint order is: workspace content and layers → IME popups →
drag icon → software cursor.

Things that need **no** change (do not touch them):
- Damage: overlay items stay in `items`, so `scene_change_damage` keeps
  covering the icon's old and new positions.
- Direct scanout: disabled when there is more than one item
  (`render_planner.rs` ≈ 182–194), so a visible icon already prevents it.
- Frame callbacks / presentation feedback: built from `items` by
  `collect_submission_metadata`; unchanged.
- The fallback plans at `drm.rs` ≈ 5842 and ≈ 5964 clone `frame_elements`,
  so they get the overlay elements for free.
- The locked screen is drawn by a separate path (`collect_protected_scene`,
  ≈ `drm.rs:6490`) and drags are cancelled on lock
  (`seat::gate_for_session_lock` calls `cancel_active_drag`). The lock check
  in the overlay step only closes the short window between those.

`FramePhase` (`src/render/recipe.rs:38`) is a label used for effect handling;
paint order is the order of `frame_elements`. Use `FramePhase::Overlay`, like
the software cursor.

Out of scope: toplevel-drag previews, UI drag highlight, a separate overlay
item list carried into `build_frame_plan` (that was option 3b), putting the
icon on a hardware plane.

---

## Phase 0 — Baseline (no commit)

1. `cd /home/sebastien/travaux/xdg-protos && git status` → clean (untracked
   plan files are fine). `git log -1 --oneline` → `4464bb3` or a later commit
   the user approved.
2. `cargo build` and `cargo test`. Write down tests that already fail; do not
   fix them; report them at the end.

---

## Phase 1 — Pure helper that records appended items as overlay elements

**File:** `src/drm.rs`.

### Change
Add, next to `push_scene_item_frame_elements` (≈ `drm.rs:7237`):

```rust
/// Run `append`, then record every item it added as an overlay texture, in
/// order. Overlays (IME popups, the drag icon) are painted above windows and
/// layers and below the software cursor, which `incorporate_software_cursor`
/// adds later.
fn append_overlay_items(
    items: &mut Vec<SceneItem>,
    frame_elements: &mut Vec<RecordedFrameElement>,
    append: impl FnOnce(&mut Vec<SceneItem>),
) {
    let start = items.len();
    append(items);
    frame_elements.extend((start..items.len()).map(|item_index| {
        RecordedFrameElement::Texture { phase: FramePhase::Overlay, item_index }
    }));
}
```

It must not touch anything already in `items` or `frame_elements`. It is not
called yet; add `#[cfg_attr(not(test), allow(dead_code))]` only if the build
warns, and remove it in Phase 2.

### Tests
Add a new `#[cfg(test)] mod overlay_tests` at the end of `src/drm.rs` (or
inside an existing test module that already imports `SceneItem`,
`RecordedFrameElement`, `FramePhase`). Build fake items with a copy of
`make_surface_scene_item` (≈ `drm.rs:10935`, in an existing test module;
move it to a shared spot or copy it — your choice, say which in the summary).

1. `append_overlay_items_records_only_new_items_as_overlay`:
   `items = [content(1)]`, `frame_elements = [Texture { Content, 0 }]`.
   Call with a closure pushing `overlay(2)` and `overlay(3)`. Assert
   `frame_elements == [Texture{Content,0}, Texture{Overlay,1}, Texture{Overlay,2}]`
   and `items.len() == 3`.
2. `append_overlay_items_with_nothing_appended_records_nothing`: closure does
   nothing → both lists unchanged.

Commit: "Add a helper that records appended items as overlay frame elements".

---

## Phase 2 — One ordered overlay step for IME popups and the drag icon

**File:** `src/drm.rs`.

### Changes
1. Add, next to `collect_input_popup_render_items` (≈ `drm.rs:8270`):

   ```rust
   /// Everything drawn above windows and layers and below the software
   /// cursor, in paint order: IME input popups, then the drag-and-drop icon.
   /// Each item is recorded as a frame element; an item that is only pushed
   /// to `items` is never painted.
   fn collect_overlay_render_items(
       state: &mut State,
       drm_id: DrmId,
       drm_crtc_id: u32,
       output_id: OutputId,
       output_bounds: RectI,
       items: &mut Vec<SceneItem>,
       frame_elements: &mut Vec<RecordedFrameElement>,
       retired_candidates: &mut Vec<RetiredBufferCandidate>,
   ) {
       // While locking/locked the desktop is hidden; no overlay may show.
       if state.session_lock.input_gated() {
           return;
       }
       append_overlay_items(items, frame_elements, |items| {
           collect_input_popup_render_items(
               state, drm_id, drm_crtc_id, output_id, output_bounds, items, retired_candidates,
           );
           collect_dnd_render_items(
               state, drm_id, drm_crtc_id, output_id, output_bounds, items, retired_candidates,
           );
       });
   }
   ```
   If the borrow checker rejects capturing `state` and `retired_candidates`
   in the closure, keep the same behaviour without the closure:
   `let start = items.len();` → the two calls → push the elements for
   `start..items.len()`, and make Phase 1's helper take the start index
   instead (`fn push_overlay_frame_elements(frame_elements, start, end)`);
   update Phase 1's tests in this commit. Say which shape you used.

2. Remove the lock check at the top of `collect_input_popup_render_items`
   (`if state.session_lock.input_gated() { return; }`, ≈ `drm.rs:8279`); it is
   now done once for both overlays. `collect_dnd_render_items` gets no check
   of its own.

3. In `collect_render_items_for_output_view` replace the two calls
   (≈ `drm.rs:8199–8216`) with:
   ```rust
   collect_overlay_render_items(
       state,
       drm_id,
       drm_crtc_id,
       output_id,
       output_bounds,
       &mut items,
       &mut frame_elements,
       &mut retired_candidates,
   );
   ```
   It must stay **after** the workspace content and composed entries and
   **before** the cursor-plane / software-cursor block, exactly where the two
   calls were.

4. Check there is no other caller of `collect_input_popup_render_items` or
   `collect_dnd_render_items` (`grep -n` both names in `src/`). If there is,
   stop and report it instead of changing it.

5. Remove any `allow(dead_code)` added in Phase 1.

### Tests
Building real overlay items needs a DRM backend, which tests do not have, so
these functions are covered by Phase 1 and Phase 3 tests plus the manual check
below. If you find a test helper that puts `state.session_lock` into a gated
phase without DRM, add `overlay_step_is_skipped_while_session_is_locked`
(locked state, empty `items`/`frame_elements`, call
`collect_overlay_render_items` with any ids → both lists stay empty; the early
return happens before any DRM access). Otherwise skip it and say so.

Commit: "Draw IME popups and the drag icon through one overlay step".

### Manual check (ask the user; you cannot run tema)
- Drag a Firefox tab: the thumbnail follows the pointer, above the window,
  under the cursor.
- If they use an input method (fcitx/ibus) with a candidate popup: it is now
  visible.

---

## Phase 3 — Paint-order test: content → overlays → software cursor

**File:** `src/drm.rs` (test module only).

This locks the order the fix relies on, using the real recipe builder and the
real cursor step. `build_output_frame_recipe` is private to `drm.rs` and
`render_planner::incorporate_software_cursor` is `pub(super)`, so both are
reachable from a test module inside `src/drm.rs`.

### Tests
Use fake items as in Phase 1. For the cursor item, copy the idea of
`cursor_item` in `src/drm/render_planner.rs` (≈ 444): an item whose
`state.key` is `SceneItemKey::Cursor`.

1. `overlays_paint_above_content_and_below_software_cursor`:
   - `items = [content(1)]`, `frame_elements = [Texture{Content,0}]`;
   - `append_overlay_items` (or the Phase 2 replacement) adds `ime(2)`,
     `icon(3)`;
   - `software_cursor_items = [cursor]`;
     `render_planner::incorporate_software_cursor(&mut items, &mut software_cursor_items, &mut frame_elements, false)`;
   - `let recipe = build_output_frame_recipe(&items, &frame_elements);`
   - assert the recipe has 4 texture elements, and that the items they point
     at are, in order, content 1, ime 2, icon 3, cursor. Compare via
     `frame_elements` item indices → `items[i].state.key`, since
     `FrameElement::Texture` holds a converted element.
2. `overlays_still_paint_when_cursor_is_on_a_hardware_plane`: same, but
   `incorporate_software_cursor(..., true)` → recipe has 3 textures
   (content, ime, icon), no cursor.

Commit: "Test overlay paint order against content and the software cursor".

---

## Phase 4 — Guard: every scene item must be painted (tests and debug builds)

**File:** `src/drm.rs` (and `src/drm/render_planner.rs` only if step 1 finds a
caller there).

Goal: if someone later adds items without frame elements again, debug builds
and `cargo test` fail loudly instead of silently dropping pixels.

### Step 1 — audit first (no code yet)
List every caller of `build_output_frame_recipe` (`grep -n` in `src/`; at
`4464bb3` there are at least ≈ `drm.rs:5539` area (a per-item capture/flatten
path) and ≈ `drm.rs:5884` (submission)). For each, confirm that every index
`0..items.len()` is referenced by at least one
`RecordedFrameElement::Texture { item_index, .. }` at that point:
- the submission path gets `items` after `incorporate_software_cursor`, so
  cursor items are included only when they were appended — check;
- the capture/flatten path pushes elements for every item it adds — check;
- `collect_protected_scene` (lock screen) records elements for all items —
  check whether its output reaches `build_output_frame_recipe`.

**If any caller deliberately keeps an item without a texture element, stop
here, do not add the guard, and report which item and why.** The user decided
to add the guard only once it is confirmed nothing is skipped on purpose.

### Step 2 — the guard
At the top of `build_output_frame_recipe`:
```rust
#[cfg(debug_assertions)]
{
    let mut painted = vec![false; items.len()];
    for element in frame_elements {
        if let RecordedFrameElement::Texture { item_index, .. } = element {
            debug_assert!(
                *item_index < items.len(),
                "frame element points past the scene items: {item_index} >= {}",
                items.len()
            );
            if let Some(slot) = painted.get_mut(*item_index) {
                *slot = true;
            }
        }
    }
    if let Some(missing) = painted.iter().position(|painted| !painted) {
        debug_assert!(
            false,
            "scene item {missing} ({:?}) has no frame element and would never be painted",
            items[missing].state.key
        );
    }
}
```
(If `SceneItemKey` is not `Debug`, print the index only.) Release builds are
unaffected.

### Tests
1. Run the full `cargo test`. Any newly failing test means a real path drops
   an item: fix the path if it is clearly the same bug (an item appended
   without an element), otherwise stop and report.
2. Add `recipe_guard_rejects_item_without_frame_element`:
   `#[test] #[should_panic(expected = "has no frame element")]`, two fake
   items, one `Texture` element for index 0 only →
   `build_output_frame_recipe` panics in test builds.
3. Add `recipe_guard_accepts_fully_recorded_scene`: two items, two elements →
   no panic.

Commit: "Assert in debug builds that every scene item is painted".

---

## Phase 5 — Final verification

1. `cargo build` (no new warnings in touched code) and `cargo test`.
2. Summary for the user: commits, tests added, pre-existing failures from
   Phase 0, the closure-vs-index choice in Phase 2, the Phase 4 audit result.
3. Ask the user to run a **debug** build of tema (so the Phase 4 guard is
   active) and:
   - drag a Firefox tab around one output and across outputs if they have
     two: the thumbnail is visible, above windows, under the cursor, and
     disappears when the drag ends or is cancelled (Esc);
   - open an IME candidate popup if they use one: it is visible;
   - use the desktop normally for a few minutes (windows opening/closing,
     workspace switch, screenshot/screencast if used): tema must not hit the
     "has no frame element" assertion. If it does, the message names the item
     that is dropped — report it.
