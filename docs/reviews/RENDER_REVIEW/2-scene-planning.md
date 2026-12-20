## Review: frame collection and planning (tema)

### How the path is structured
`collect_output_render_plan` (`src/drm/render_planner.rs:13`) is the single entry. If `session_lock.blank()` is `Some` it builds a protected scene (lock blank + lock surface tree). Otherwise `compose_output` (`src/scene/output_composition.rs:69`) produces tiered root entries (Background, Bottom, Content, Top, Overlay) and `collect_render_items_for_output_view` (`src/drm.rs:10530`) walks them. Each root goes through `collect_surface_snapshots`, which calls `take_render_state_at` and so consumes surface damage and presentation feedbacks. `push_scene_items_from_snapshots` then imports a texture per surface and computes opaque/scanout flags, and effect elements are interleaved in `frame_elements`. Items are translated to output-local, scaled to physical, and `build_frame_plan` computes damage against `pipeline.last_scene()`, per-item damage, and the scanout decision. Both renderers ignore `FramePhase` and paint `frame_elements` in recorded order, clipped to `frame.damage ∩ item bounds ∩ item.damage.extents().unwrap_or(item_bounds)` (`src/render/gles/pipeline.rs:459-467`, `src/render/vulkan/draw.rs:771-777`).

Nothing was built or run; every finding is from reading code.

---

### Findings

**1. Hardware cursor forces full-output damage every frame** — major, confidence high
- `src/drm/render_planner.rs:124-136` and `:375-385`; `src/drm.rs:8973-8998`; `src/drm.rs:10654-10668`; `src/drm/output_pipeline.rs:406`.
- Quote: `collect_submission_metadata(&items, &software_cursor_items)` chains both lists into `scene`; `scene_change_damage(output_bounds, &items, output.pipeline.last_scene(), ...)` then tests `current_order != previous_order || items.len() != last_scene.len()`.
- Scenario: the seat0 cursor is on the cursor plane and visible on this output. `collect_software_cursor_items` still runs unconditionally, so `software_cursor_items` is non-empty. `incorporate_software_cursor` returns early when the plane is active, so `items` has N entries while `scene` (stored as `last_scene` at flip) has N+1. Next frame the comparison fails and the whole output is damaged and repainted, on every frame, including pure cursor-motion frames.
- Fix: compare against only the painted item states (keep cursor states separately for frame callbacks), or exclude software-cursor states from `last_scene` when the plane carried the cursor.

**2. Every SHM surface is re-uploaded to a new GPU texture on every plan** — major (perf), confidence high
- `src/drm.rs:9300` (`import_client_texture(drm, buffer)` per snapshot) and `:9200-9216`; `src/render/vulkan/mod.rs:130-134`; `src/render/gles/renderer.rs:228-241`.
- Quote: `fn import_shm(...) { self.reap(); VulkanTexture::import_shm(&self.device, image).map(|texture| Rc::new(texture) ...) }` — no cache, unlike `import_dmabuf` (cached by `source.id`).
- Scenario: any frame on an output re-uploads every visible SHM buffer in full (a 4K SHM wallpaper is about 33 MB), regardless of damage, including frames that end as `NoPresent`. Combined with finding 1, each cursor move re-uploads everything.
- Fix: cache the texture per `BufferContent` (weak-keyed) and re-upload only the surface damage, or only when the content changed.

**3. Surface damage and presentation feedback are consumed by the first output that plans, and dropped when the surface is culled there** — major, confidence high on the code path, medium on user-visible impact
- `src/wayland_objects/wl_surface.rs:4051-4062`; `src/drm.rs:8698-8705`; `src/drm.rs:11305`; `src/drm.rs:9287-9289`.
- Quote: `state.presentation_feedbacks = std::mem::take(&mut self.on_screen.presentation_feedbacks); self.on_screen.damage.clear();` and later `if !bounds_visible_on_output(bounds, output_bounds, content_mapping) { continue; }`.
- Scenario (a): a window, software-cursor surface or DnD icon is visible on outputs A and B and the client re-attaches the same `wl_buffer` (common for SHM), or commits twice between B's frames with mixed refresh rates. A's plan takes the damage; on B the `content_key` (`Buffer(wl_buffer id)`) is unchanged and damage is empty, so B shows stale pixels.
- Scenario (b): a root is rendered on A (`render_participates` is true via `motion_hits`, or the window straddles) but one of its surfaces lies entirely on B. A's plan takes that surface's damage and feedbacks, then hits `continue`. The damage is lost for B, and the `wp_presentation_feedback` (a plain `Copy` id) never gets `presented` or `discarded`. The import-failure `continue` at `:9300-9306` drops them the same way.
- This is masked whenever B's frame has effects, because that forces a full redraw (finding 5); the feedback loss is not masked.
- Assumed, not verified: `root_surface_motion_bounds` includes shadow influence, as the `visibility.rs` module doc says.
- Fix: keep per-output damage (a commit sequence compared per output), and cull before taking, or hand culled feedbacks back for discard.

**4. Window opacity below 255 leaves the item flagged opaque, so occlusion removes damage from items beneath** — major when triggered, confidence high on logic; config-dependent
- `src/drm.rs:9366-9385`, contrasted with `apply_workspace_motion` at `:11144-11150`; `src/drm/render_planner.rs:170-179`.
- Quote: `let opaque = !opaque_region.is_empty(); (SceneItemMask::None, opaque_region, opaque)` followed only by `multiplier_hides_opaque_region(..., surface_state.alpha_multiplier)`. The `alpha` parameter (`visual.effects.opacity_alpha`, from inactive opacity or fade animations) is never consulted. `apply_workspace_motion` does clear `opaque`/`opaque_region` and sets `state_has_alpha` for the same situation.
- Scenario: no effect elements on the output (`rounding = 0`, no border, shadow or blur ring; or popups, which use `inherit_root_clip = false`). A translucent XRGB window T sits over window U or the wallpaper. Damage straddles T's edge (U commits, or the software cursor crosses). U's damage becomes `base ∩ U − T.opaque_region`; the renderer clips U to the extents of that remainder, so the part of the cleared damage under T is not repainted. T is then blended over the clear colour or a lower layer.
- With the example config (`rounding = 10`, border 2) this is hidden: the root clip sets `opaque = false`, and effects disable the occlusion path.
- Fix: treat `alpha < u8::MAX` like `alpha_multiplier < u32::MAX` when computing `opaque`/`opaque_region`.

**5. Any effect element disables damage tracking for the whole output** — minor (perf), confidence high; looks intentional
- `src/drm.rs:8873-8875` (`has_effects || had_effects_last_frame`); `src/drm/render_planner.rs:163-168` and `:217-220`.
- Scenario: with the example config (border 2, rounding 10, blur enabled) every decorated window pushes effect elements, so every frame is a full-output redraw with `preserve_contents = false`. ARCHITECTURE.md:683 describes padded blur damage, which this path never uses.
- Fix: derive effect damage from element bounds (old ∪ new, padded for blur and shadow) instead of full output.

**6. Any layer-shell surface on the output prevents direct scanout; fullscreen windows are painted under Top-layer surfaces** — minor, confidence high on code
- `src/drm/render_planner.rs:186-190` (`items.len() == 1`); `src/scene/output_composition.rs:139-144` and `:200-227`; `src/scene/visibility.rs:119`.
- Scenario: a fullscreen opaque dmabuf window plus a wallpaper client (Background layer) gives two items, so `sole_fullscreen` is false and scanout or tearing never engages. Nothing culls fully occluded items, and layer roots are not filtered when the workspace has a fullscreen window (no `fullscreen` handling in `compute_layer_layout`). The tier order also puts Top-layer bars above a fullscreen window.
- Fix: drop items fully covered by an opaque item above before the scanout test, and decide whether fullscreen should sit above the Top tier.

**7. Closing snapshot of a window hidden behind a fullscreen window is drawn over the fullscreen window** — minor/major (visual), confidence medium
- `src/drm.rs:9955-9984` (`closing_snapshot_eligible` checks `managed.mapped`, buffer and role, but not render visibility); `src/drm.rs:10447-10455` (filter is only `snapshot.workspace_id() != workspace_id`); `src/scene/model.rs:76-82` and `src/scene/visibility.rs:335-353` (hidden siblings).
- Scenario: workspace has a fullscreen video and a hidden terminal that exits. The snapshot is created and appended after the workspace's entries, so the close animation plays on top of the fullscreen surface and blocks scanout for its duration.
- Not verified: whether some caller of `begin_managed_toplevel_close_*` pre-filters hidden windows.
- Fix: require the window to currently participate in render (`fullscreen_allows_root`) before capturing or appending.

**8. Closing capture ignores colour transform, alpha mode and YUV representation** — minor, confidence medium
- `src/drm.rs:10402-10420` (`color: None, alpha_mode: 0, yuv: None`) versus the live path at `:10872-10895`.
- Scenario: on an output whose description differs from the surface's (HDR/PQ or ICC), the live window is drawn through `surface_output_color`, but the snapshot is rendered untransformed and then composited with `color: None`, so colours jump when the close animation starts. Captured border and shadow colours also skip `map_effect_colors`.
- Assumed, not verified: `capture_transparent` applies no colour conversion itself.
- Fix: build capture elements with the same colour/representation fields as `scene_item_to_texture_element`, using the plan output's description.

**9. `derive_logical_size` overflows on a client-chosen buffer scale** — minor (abort in dev builds), confidence high
- `src/transform.rs:231-235`: `width: (transformed.width + buffer_scale - 1) / buffer_scale`; `SetBufferScale` only rejects `scale < 1` (`src/wayland_objects/wl_surface.rs` ~4603-4621).
- Scenario: a client sets `buffer_scale = i32::MAX` and commits a buffer wider than 1. `[profile.dev]` has overflow checks and `panic = "abort"`, so the compositor aborts. In release it wraps to a negative logical size (e.g. -1); the downstream effects of that were not traced.
- Fix: use `i64` or `div_ceil`, and reject non-multiple sizes or cap the scale.

**10. Smaller per-frame costs** — minor, confidence high
- seat0 named cursor: `seat_cursor_cache_key` returns `None` for seat0 (`src/drm.rs:9033-9035`), so `:8907-8925` calls `upload_rgba` every frame on every output showing the cursor, even when the cursor plane displays it.
- `lock_blank_item` (`src/drm.rs:8615-8647`) uploads a 1×1 texture per frame and sets `damage: from_rect(bounds)`, so every locked frame is a full redraw.
- `render_state_at` rebuilds the opaque region from `RegionSpec` ops every frame per surface (`wl_surface.rs:4026-4030`). `DamageRegion::add_rect` is O(n) with allocations per rect and no cap (`src/region.rs:129-145`), while `on_screen.damage` accumulates across commits for surfaces never collected (`wl_surface.rs:3079`). A client sending thousands of disjoint damage or region rects gets quadratic work, and `build_frame_plan` clones `base_damage` per item (`render_planner.rs:149-179`).
- `collect_surface_snapshots` clones the stack Vec and each `SurfaceRenderState` (`src/drm.rs:8704`, `:8727`), and recurses once per subsurface nesting level with no depth bound in this code. Not verified: whether subsurface creation caps depth.
- `Drm::add_framebuffer` runs for a scanout candidate every frame, even while `is_waiting_for_flip` discards it (`src/drm.rs:9348-9358`, `render_planner.rs:195`).

**11. Low-confidence observations**
- Protected (locked) frames have no cursor: `collect_protected_output_render_plan` passes `Vec::new()` and `None` (`render_planner.rs:270-278`). The comment at `drm.rs:7380` suggests this is intentional, but pointer-driven lockers show no cursor. Not verified whether the plane is kept elsewhere.
- `logical_render_bounds` (`render_planner.rs:295-302`) supports an output missing from the layout, but the unlocked path then calls `compose_output`, which `expect`s `state.output_bounds` (`output_composition.rs:77-82`, `visibility.rs:375-379`). If a lit output is ever planned while out of the layout and unlocked, this aborts. Not verified reachable (`output_lit` gate).
- `scanout_sync_ok` (`src/drm.rs:9320-9327`) accepts only `AcquireSync::None | SyncFile`. If a `TimelinePoint` acquire from `wp_linux_drm_syncobj` reaches `on_screen.sync` unchanged, explicit-sync clients never scan out. Not verified.
- `map_layout_rect` rounds x and width independently (`src/render/visual.rs:434-443`), unlike the edge-based rounding in `output_scale.rs`. Adjacent subsurfaces of a stretched window can show a 1 px seam or overlap during geometry animations.
- `scale_scene_items` scales `opaque_region` with round-to-nearest (`src/drm.rs:11070`) rather than inward, so a client opaque sub-rect can claim a partially covered physical pixel at fractional scales (1 px, only on the occlusion path).
- The closing capture scales surfaces window-locally (`drm.rs:10369`, `capture_pixel_size`), while the live frame scales output-locally. At fractional scales sizes can differ by 1 px, so the snapshot is resampled.

### Checked and found sound
- Session lock: `blank()` is `Some` in every non-Unlocked phase, so desktop items never reach a locked output. Overlays are gated by `input_gated()`, protected plans never scan out, and toplevel capture is gated at `drm.rs:6969`.
- Scanout candidacy correctly excludes alpha, clips, colour transforms, YUV, non-identity transforms, viewport or size mismatch, software cursors, overlays, closing snapshots and effects.
- Damage scaling is outward (`scaled_out`); geometry uses shared-edge rounding.
- Moved, resized, alpha, mask and colour changes damage old and new bounds; add, remove or restack damages the whole output.
- Buffer-damage to surface-damage conversion rounds outward (`from_f32_bounds`).

### Not read
- `src/region.rs:560-822` (pointer-confinement helpers and tests).
- Test modules: `src/drm.rs` from 11451, `src/scene/visibility.rs:470-739`, `src/scene/model.rs:230-490`, `src/scene/output_composition.rs:300-534`, `src/render/visual.rs:620-987`, `src/transform.rs:380-481`, `src/buffer_content.rs` tests (skimmed only).
- Outside the slice, only spot-checked: renderer internals beyond the clip/blend lines cited, `kms_submit`, the commit queue and sync conversion, `compute_layer_layout`, and `capture_transparent`.
