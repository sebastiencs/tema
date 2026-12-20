# Waybar support — implementation plan

## Goal

Waybar (`~/github/Waybar`) already runs on tema: every global it binds exists
(xdg-output v3, layer-shell v5, idle-notify v2, idle-inhibit, wlr-foreign-toplevel v3,
ext-workspace v1). Three gaps remain. This plan closes them:

| Gap | Waybar behaviour today | After this plan |
|---|---|---|
| ext-workspace `id` event never sent | `{id}` format and the default sort fall back to the workspace name | `id` = `Workspace.stable_id` |
| ext-workspace `urgent` state bit never sent | `.urgent` CSS class never appears | set when a window on the workspace was activated without getting focus |
| `ext_background_effect_manager_v1` absent | `"blur": true` on a bar logs "Compositor does not support ext-background-effect-v1" | the compositor blurs behind the bar's blur region |

**Out of scope (decided):** the `active` bit, `deactivate`, the `hidden` bit (tema has no hidden
workspaces: never send it, document it), IPC changes for urgency, X11 urgency hints, the system
bell as an urgency source, closing-window blur for client-requested blur.

Each phase below compiles on its own, ships with tests and leaves the tree green. Do them **in
order**, one commit per phase. Every design choice is already made here. If something turns out to
be wrong against the code, stop and report it rather than improvising.

Build/test: `cargo test` (plain). The protocol bindings file is regenerated with
`cargo test regenerate_protocol_generated -- --ignored` (see the header of `src/protocol.rs`).
Spec XML: `/usr/share/wayland-protocols/staging/ext-background-effect/ext-background-effect-v1.xml`
and `.../staging/ext-workspace/ext-workspace-v1.xml`.

## Decisions already made

1. **Blur scope:** real blur, honoured for the root surface of layer surfaces, xdg toplevels and
   xdg popups, through one shared region-shaped effect element. Subsurface/other roles get an
   accepted-but-inert object (the spec allows "compositor policies").
2. **Capability:** `blur` is advertised only while `state.config.effects.blur.enabled` is true and
   only once rendering exists (phase 8 flips it). Blur radius/passes come from
   `config.effects.blur`; the client only supplies the region.
3. **Urgency source:** an `xdg_activation_v1.activate` with a valid token whose target window is on a
   workspace that is not the active one of its group. Cleared when the window gains keyboard focus
   or goes away or moves to an active workspace. A workspace is urgent iff any of its windows is.
4. **id:** send `Workspace.stable_id` (`workspace-N`) unchanged, same string as IPC.
   Known caveat, document in `README.md`/`config.toml.example` comment: Waybar's default sort is
   by id and compares strings (`workspace-10` before `workspace-2`), so users should set
   `"sort-by-coordinates": true` in their Waybar `ext/workspaces` module config.
5. **hidden:** never sent.

## Existing code you need to know

- ext-workspace objects: `src/wayland_objects/ext_workspace_{manager,group_handle,handle}_v1.rs`.
  `ExtWorkspaceHandleV1::sync` (`ext_workspace_handle_v1.rs:79`) diffs against `sent_*` fields and
  emits events; `state_bits` (`:53`) builds the state mask. Every state change reaches clients via
  `ClientManagerAction::WorkspaceStateChanged` (see `publish_workspace_state_changed` in
  `ext_workspace_manager_v1.rs:32`).
- `Workspace` struct: `src/state.rs:576` (already has `stable_id`). `workspace_is_active`
  (`state.rs:2113`). `root_surface_workspace` (`state.rs:1371`). `ManagedWindowState`
  (`state.rs:593`), `WindowId` in `src/window.rs`.
- xdg-activation: `src/wayland_objects/xdg_activation_v1.rs`, `Activate` arm. Today it raises the
  window inside its workspace layout and sets keyboard focus; it never considers workspace
  visibility.
- Keyboard focus change hook: `set_keyboard_focus_with_snapshot` in `src/input/focus.rs:29`; it
  already calls `crate::capture::sync_activated_from_keyboard_focus` (`src/capture.rs:2384`).
- Surface double buffering: `wl_surface.rs` has `Pending` (`:238`) copied into `OnScreen` on
  commit (`activate_blocked_state` around `:3700`, and the non-blocked path near `:1781`/`:1827`).
  `wp_alpha_modifier_surface_v1` is the template: `set_pending_alpha_multiplier` at `:1428`,
  `clear_alpha_modifier_object`, `alpha_modifier_object: Option<Resolved<…>>` field.
  `wp_alpha_modifier_v1.rs` and `wp_alpha_modifier_surface_v1.rs` are the protocol-object template.
- Region values: `src/region.rs` (`RectI`, `DamageRegion`), `RegionValue` snapshot used by
  `set_input_region` (`wl_surface.rs:1680-1720`, `snapshot_region_request`).
- Blur rendering today: only `EffectElement::WindowBlurBackdrop { ring: RoundedRing, style, alpha }`
  (`src/render/recipe.rs:62`), pushed by `push_root_surface_effect_elements` (`src/drm.rs:8058`)
  in `FramePhase::UnderWindow`, drawn in `src/render/gles/pipeline.rs:1007`
  (`build_blurred_backdrop`) and `src/render/vulkan/draw.rs:1047` (`prepare_blur`), with extents
  in `src/render/blend.rs:138` and planner/translate/scale/closing handling in `src/drm.rs`
  (`:6338, :8793, :9009, :9606, :9869, :9907`) and `src/drm/render_planner.rs:979,1025`.
  The compiler lists every `match` that needs the new variant: use it.
- Codegen list of protocol XMLs: `src/protocol.rs` `gen()` around line 398; the
  ext-background-effect line is **commented out** (`:410`).
- Globals registered in `src/globals.rs`; add new ones the same way as
  `WpAlphaModifierV1Global`.

---

## Phase 1 — ext-workspace `id` event

**Files:** `src/wayland_objects/ext_workspace_handle_v1.rs`.

1. Add `sent_id: Option<String>` to `ExtWorkspaceHandleV1` (init `None`).
2. In `sync`, before the `Name` block, emit
   `ext_workspace_handle_v1::Event::Id { id: workspace.stable_id.clone() }` if `sent_id` differs
   (stable_id never changes, so this fires once per handle; keep the diff pattern for consistency).
   The generated `Event::Id { id: String }` already exists (`protocol_generated.rs:20260`).
   Spec: `id` is sent at most once and before `done` for that workspace; the first `sync`
   after `workspace` creation (see `create_missing_workspace_resources`) satisfies this.
3. Tests (in the existing test module of `ext_workspace_manager_v1.rs`, helper `handles()`):
   - first sync emits `Id` exactly once with the workspace's `stable_id`;
   - second sync emits no `Id`;
   - a re-created handle (after `release_workspace_handle`) emits `Id` again.
4. Docs: add the Waybar sorting caveat (decision 4) to `README.md`.

Done when: `cargo test` green; `Id` precedes `Name` in event order in the test.

## Phase 2 — urgency state model (no source yet)

**Files:** `src/state.rs`, `src/window.rs` (only if the window flag lives there).

1. Add `urgent: bool` to `ManagedWindowState` (`state.rs:593`, default `false`). If constructing
   sites are numerous, add it through `Default`/the constructor, not by touching every literal.
2. State API (all on `State`, in `state.rs` next to `workspace_is_active`):
   - `pub fn set_window_urgent(&mut self, window: WindowId, urgent: bool) -> bool` — returns true if
     the flag changed.
   - `pub fn workspace_is_urgent(&self, workspace_id: WorkspaceId) -> bool` — any managed window
     whose `workspace_id` matches has `urgent == true`.
   - `pub fn clear_urgency_for_focused_window(&mut self) -> Option<WorkspaceId>` — clears the flag
     of the window that currently owns keyboard focus; returns the workspace to republish.
   - Clear urgency when a window moves to a workspace that is active, and when workspace
     activation makes the window's workspace active and the window is the group's focused window
     (reuse whatever `activate_workspace` already uses to pick the focused window; verify).
3. Hook clearing into keyboard focus change: at the end of `set_keyboard_focus_with_snapshot`
   (`src/input/focus.rs`), after `state.seat.keyboard_focus = new_focus`, call
   `clear_urgency_for_focused_window`; if it returned a workspace, dispatch
   `ClientManagerAction::WorkspaceStateChanged` (the function already receives `dispatcher`).
   Do not call `publish_workspace_state_changed` here: it relayouts and re-enters focus.
4. Window destruction already removes the `ManagedWindowState`, so urgency vanishes with it; the
   workspace handle's next `sync` sees the new state. Add a test proving it.
5. Tests in `state.rs` tests: set/clear, `workspace_is_urgent` with two windows, window removal,
   workspace move.

Done when: all new queries unit-tested; nothing user-visible changes yet.

## Phase 3 — urgent bit + activation source

**Files:** `ext_workspace_handle_v1.rs`, `xdg_activation_v1.rs`.

1. `state_bits` (`ext_workspace_handle_v1.rs:53`): add
   `ext_workspace_handle_v1::State::Urgent as u32` when `state.workspace_is_urgent(id)`.
   **Do not touch the `Active` bit logic** (explicitly out of scope). Never set `Hidden`.
2. `xdg_activation_v1.rs`, `Activate` arm, after token validation and `resolve_activation_target`:
   - Resolve the window (`state.window_for_root(focus.surface)`) and its workspace
     (`state.root_surface_workspace`).
   - If a window exists, its workspace is `Some(ws)` and `!state.workspace_is_active(ws)`:
     call `state.set_window_urgent(window, true)`, **skip** the raise/keyboard-focus code and
     the output redraw request, then dispatch `ClientManagerAction::WorkspaceStateChanged` if the
     flag changed, and `return Ok(())`. tema never switches workspaces on activation.
   - Otherwise behaviour is unchanged (raise, focus).
3. Tests (the `xdg_activation_v1.rs` test module has `insert_mapped_surface` etc.):
   - activation of a window on a non-active workspace sets urgent, does not change keyboard
     focus, the workspace handle emits `State { urgent }` on next sync;
   - activation on the active workspace keeps today's behaviour;
   - focusing that window later (activate the workspace, keyboard focus lands) clears the bit and
     emits `State` without urgent.
4. Capability: `Activate` capability logic unchanged.

Done when: a client calling `xdg_activation_v1.activate` for a window on another workspace
makes `waybar` show the `urgent` class (manual check optional).

## Phase 4 — ext-background-effect protocol objects (no effect, capability 0)

**Files:** `src/protocol.rs`, `src/globals.rs`, new
`src/wayland_objects/ext_background_effect_manager_v1.rs`,
`src/wayland_objects/ext_background_effect_surface_v1.rs`, `src/wayland_objects/mod.rs`,
`src/wayland_objects/wl_surface.rs`.

1. Uncomment the XML line in `src/protocol.rs:410`, regenerate
   (`cargo test regenerate_protocol_generated -- --ignored`), commit the generated diff in this
   same commit. Check `git diff --stat src/protocol_generated.rs`: only the two new interfaces
   should be added.
2. Manager global (`ExtBackgroundEffectManagerV1Global`, version 1), modelled on
   `wp_alpha_modifier_v1.rs`. On bind send
   `Event::Capabilities { flags: background_effect_capabilities(state) }` where
   `background_effect_capabilities` is a free function in the manager file returning `0` for now
   (phase 8 changes this one function). Register in `globals.rs`.
3. `get_background_effect { id, surface }`: if the surface already has an object, protocol error
   `background_effect_exists` (spec enum `error`) via `client.send_protocol_error`; else
   create `ExtBackgroundEffectSurfaceV1` and store `Resolved<…>` in a new
   `WlSurface::background_effect_object: Option<Resolved<ExtBackgroundEffectSurfaceV1Id>>`
   (same pattern as `alpha_modifier_object`, with `set_/clear_` helpers).
4. `ExtBackgroundEffectSurfaceV1` requests:
   - `set_blur_region { region: Option<WlRegionId> }`: if the surface is gone, error
     `surface_destroyed`; else snapshot the region (reuse `snapshot_region_request`, a
     `None` region means "remove effect") into `WlSurface::pending.blur_region:
     Option<Option<RegionValue>>` (`None` = unchanged, `Some(None)` = cleared). Copy semantics:
     the `wl_region` may be destroyed immediately.
   - `destroy`: clears `pending.blur_region = Some(None)` (applied on next commit), clears the
     surface's object slot, `delete_id`.
   - `on_client_disconnect`: same clearing as `wp_alpha_modifier_surface_v1.rs`.
5. Commit: on commit move `pending.blur_region` into `OnScreen::blur_region: Option<RegionValue>`
   in **every** place `alpha_multiplier` is moved (grep `alpha_multiplier` in `wl_surface.rs`:
   `:1781, :1827, :2269, :2507, :2589, :3444, :3718` — each is a copy site; missing one is the
   usual bug). `Some(None)` clears, `None` keeps.
6. Tests: exists-error, destroy-clears-on-next-commit, region double-buffering (set, no commit →
   unchanged on_screen), region copy semantics, surface destroyed → `surface_destroyed` error,
   capabilities event is `0` on bind.

Done when: Waybar with `"blur": true` binds the global, sets a region, and logs no warning;
nothing is drawn.

## Phase 5 — compositor-side blur model

Goal: turn committed `OnScreen::blur_region` into a global-coordinate, output-ready region the
renderer can consume. **No rendering yet.**

**Files:** `src/render/visual.rs` (types), `src/state.rs` / `src/scene/*` (query), `src/drm.rs`
(recording only).

1. New type in `src/render/visual.rs`:
   ```rust
   /// Rects in global compositor coordinates, already clipped to the surface and to its
   /// rounded clip when it has one, sorted by (y, x), non-overlapping, capped.
   pub struct BlurRegion { pub bounds: RectI, pub rects: Rc<[RectI]> }
   ```
   with `BlurRegion::from_surface_region(region, surface_rect_global, max_rects)`,
   `translate`, `scaled(FractionalScale)`. Cap at 256 rects (Waybar rasterises corners as 1-px
   spans, ~2·radius rects): when exceeded, collapse by merging row spans into their bounding
   rects per band of N rows (document the rule, unit-test it).
2. Query: `State::root_surface_blur_region(root: Resolved<WlSurfaceId>) -> Option<BlurRegion>`:
   - `None` unless `config.effects.blur.enabled` and the root is a layer surface, xdg toplevel
     or xdg popup (decision 1) with `on_screen.blur_region` non-empty;
   - converts surface-local → global using the same origin the scene uses for that root's
     texture item (find it where `SceneItemState.bounds` is computed for roots; do not recompute
     positions in a second place).
3. Recording: where `push_root_surface_effect_elements` pushes window effects, add a sibling
   `push_client_blur_element` that, for each root with a blur region, pushes
   `RecordedFrameElement::Effect { phase: FramePhase::UnderWindow, element:
   EffectElement::SurfaceBlurBackdrop { … } }` **immediately before that root's texture
   element** so z-order is "under the surface, over everything below it". Layer surfaces and
   popups have no `RootSurfaceVisualState`: do not invent one, build the element from the
   `BlurRegion` directly. Add the `EffectElement::SurfaceBlurBackdrop { region: BlurRegion,
   style: BlurVisualStyle, alpha: u8 }` variant in `src/render/recipe.rs` here and make
   every exhaustive `match` compile with the minimal correct behaviour:
   `blend.rs::element_rect` → `region.bounds` padded exactly like `WindowBlurBackdrop`;
   `translate_effect_element` / `scale_effect_element` → `region.translate/scaled` and
   `style.scaled`; renderers → `todo!()-free` no-op (`continue`/`None`) with a comment
   "wired in phase 6/7"; closing-snapshot freeze code ignores it.
4. `alpha` is the surface's effective alpha (`effective_alpha` in `recipe.rs`), so a
   translucent bar fades its blur too.
5. Tests: region clipping to surface bounds, translation, fractional scale, 256 cap, disabled
   when `effects.blur.enabled = false`, ignored for subsurfaces.

Done when: a recorded frame for a layer surface with a blur region contains the new element
(assert in a `drm.rs` recipe test, patterned on the existing blur tests near `drm.rs:12005`).

## Phase 6 — GLES rendering

**Files:** `src/render/gles/pipeline.rs`, `src/render/gles/renderer.rs` (`build_blurred_backdrop`).

1. Refactor, no behaviour change first: split `build_blurred_backdrop` so the "blur the framebuffer
   content under `bounds`" part takes a plain `RectI` and the masking is separate. Existing window
   path keeps passing `ring.outer.outer_rect` and its ring mask. Land this as its own commit if
   it is more than ~50 lines.
2. `SurfaceBlurBackdrop`: blur once over `region.bounds`, then composite the blurred texture
   once per `region.rects` entry using the item's source rect (sub-texture of the blurred
   result, scissor to the rect). No new shader: it is the existing textured draw with
   `RenderItemMask::None`, one `RenderItem` per rect, `blend: true`, `alpha`.
3. Respect `output_transform` exactly as the window path does.
4. Tests: use the existing GLES smoke/compare harness (`src/render/gles/smoke.rs`) to assert a
   2-rect region produces blurred pixels inside and untouched pixels outside.

## Phase 7 — Vulkan rendering

**Files:** `src/render/vulkan/draw.rs` (`prepare_blur`), `src/render/vulkan/effects.rs`,
`src/render/vulkan/compare.rs`.

Mirror phase 6: factor the blur-over-bounds part of `prepare_blur`, add the per-rect composite
(one `QuadDraw` per rect with scissor via `effect_scissors`). Extend `compare.rs` so the GLES
and Vulkan outputs of a region blur are compared (see existing blur case at `:688`).

## Phase 8 — damage, planner, scanout, capability on

**Files:** `src/drm.rs`, `src/drm/render_planner.rs`, the manager file from phase 4.

1. Damage/extents: a blur region change (new commit, config change, move) must damage
   `region.bounds` padded by `radius*passes*4` (same rule as `blend.rs`). Verify via the
   planner tests (`render_planner.rs:979-1025` are the window equivalents: add region ones).
2. A surface with an active blur element must not be direct-scanned-out nor placed on a plane
   below translucent content: check how `WindowBlurBackdrop` already forces this
   (`has_effects`, `recipe.rs`) and make the new variant take the same path.
3. `background_effect_capabilities(state)` returns `Capabilities::Blur` iff
   `state.config.effects.blur.enabled`. On config reload, resend `Capabilities` to every bound
   manager (find where config reload dispatches to clients — mirror how outputs/state changes are
   pushed with a `ClientManagerAction`; add `BackgroundEffectCapabilitiesChanged`). When the
   capability disappears, `State::root_surface_blur_region` already returns `None`, so the effect
   stops being drawn (spec: "no longer applied").
4. Manual verification (document in the commit message): run tema with
   `effects.blur.enabled = true`, Waybar with `"blur": true` and a translucent bar background
   (`window#waybar { background: rgba(30,30,30,0.5); border-radius: 10px; }`). The blur must
   follow the rounded corners with no rectangular ghost, and disappear on config disable.
5. ARCHITECTURE.md: add a short section describing the client blur path, the `BlurRegion`
   type and the capability rule.

---

## Risks and notes for the implementer

- **Phase 4 step 5** (commit copy sites) and **phase 5 step 3** (every `EffectElement` match) are
  the two places where a silent omission yields wrong behaviour rather than a compile error for
  the first one: grep, then test.
- Fractional scaling: regions are logical; scale them with the same helper used for rings
  (`scale_effect_element`), never ad hoc.
- Do not add the old window-blur ring path to this feature; the two coexist (window blur is
  config-driven, client blur is protocol-driven). A toplevel that has both gets both (acceptable;
  mention in ARCHITECTURE.md).
- Everything is optional for Waybar to *run*; phases 1–3 give correct workspace display, phases
  4–8 give blur.
