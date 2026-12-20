## Structure

Per-window state lives in `ManagedWindow` (`focus_animation`, `lifecycle_animation`, `geometry_animation`, state.rs:716-718). Closes are `State::closing_snapshots: Vec<RetainedClosingSnapshot>`, and each workspace group holds one `transition: Option<WorkspaceGroupTransition>`. All are built on `RetargetableTrack` (track.rs): Q16 `UnitValue` progress, absolute `Instant` sampling, cubic-bezier easing clamped to [0,1].

Only the `VisualAnimationPump` model mutates progress (drm.rs:6607-6685). `Kick` advances everything; `KickOutput` advances what intersects one output and is dispatched by the scheduler on every `FrameCompleted`, including `NoPresent` (output_scheduler.rs:421). A pump pass either queues damage and requests `RequestFrameReason::Animation` frames, or, when active with no damage, sends `ScheduleAnimation`, which is a frame request with a one-refresh timing hint (output_scheduler.rs:239-260). Render reads cached samples only (`window_render_mapping`, `workspace_motion_for_output`, `append_closing_snapshots`).

## Findings

### 1. Interactive move/resize renders a stale pose — major, confidence medium
- **Where:** visual_animation/window.rs:534-551 and 568-579; input/grab.rs:869-900 (`place_root`), grab.rs:218-221, grab.rs:498-506; state.rs:4463-4465; state.rs:3194-3205.
- **Code:** `self.pending = Some(PendingGeometry { rect, motion });` — and `visual_rect()` reads only `position.current_*`.
- **Scenario:** pointer motion during a floating move calls `place_root`, which moves the root, calls `sync_window_geometry_goal(window, Warp)` and requests a frame, but does not kick the pump. The Warp is applied only in `advance_with_introduction` (window.rs:592), which runs at the next `KickOutput` after a frame completes. The frame rendered in between maps the new logical rect back onto the old `visual_rect()` (state.rs:3204-3205), so the window is drawn at its previous position. With a hardware cursor shown the `NoPresent` shortcut is not taken (drm.rs:7539-7541), so that stale frame is flipped. The window trails the cursor by an extra frame, and the final position lands one frame after the pointer stops. Interactive resize and split drags behave the same.
- **Not verified:** that no other action in the pointer-motion chain dispatches `Kick`. I found kick sites only in clients.rs:3290/3457, config.rs:1853/2347, dbus.rs:734, drm.rs:10003, focus.rs:127, gesture.rs:544, ext_workspace_manager_v1.rs:37, wl_surface.rs:3611/3654/3686.
- **Fix:** apply `Warp` goals synchronously in `set_goal`, or apply pending goals at the start of `render_frame`.

### 2. Closing snapshots are drawn on any DRM device and outlive their device — major on multi-GPU, confidence medium
- **Where:** drm.rs:10447-10455 and 10488 (`append_closing_snapshots`); state.rs:3646-3653; udev.rs:458-491 and 198-199.
- **Code:** `if snapshot.workspace_id() != workspace_id { continue; }` … `texture: snapshot.texture()` — `snapshot.drm_id()` is never compared with the rendering `drm_id`.
- **Scenario A:** capture requires all intersecting outputs to share one device (drm.rs:10043-10052). Afterwards a `windowsOut` slide pose, a workspace translation, or a workspace moved to another output can bring `bounds` onto an output of another device, and that device's renderer then samples the first device's texture.
- **Scenario B:** a DRM backend is removed while a snapshot exists. Nothing purges `closing_snapshots`. Later `release_closing_snapshot` finds `state.drm.try_get(drm_id)` is `None` and drops the texture with whatever context is current; `GlTexture::drop` calls `gl::DeleteTextures` (gles/import.rs:100-113), which can delete an unrelated texture name in another device's context.
- **Assumed:** textures are not shareable across renderers.
- **Fix:** skip snapshots whose `drm_id` differs from the rendering device, and drop a backend's snapshots with its context bound in `remove_drm_backend`.

### 3. Animations that intersect no output are advanced only by a global `Kick` — minor, confidence medium-high
- **Where:** state.rs:3325-3347 and 3484; drm.rs:6669-6684.
- **Code:** `if !include_snapshot(snapshot.motion_bounds()) { continue; }`
- **Scenario:** an output is removed or the layout shrinks while a closing snapshot or window animation is in flight. `KickOutput` on the remaining outputs filters it out, so it stays `active` and the snapshot keeps its texture until some unrelated global `Kick`. There is no busy loop, because the per-output pass reports `has_active_animations = false`.
- **Fix:** advance or finish items that intersect no output from every per-output pass, or purge them on output removal.

### 4. Global `Kick` decides wakeups from global damage, not per output — minor (latent), confidence high on logic, low on reachability
- **Where:** drm.rs:6654-6661.
- **Code:** `if result.has_active_animations && has_no_damage { for output_id in active_animation_output_ids(state) {`
- **Scenario:** output A has an animation producing damage, and a `Kick` starts an animation on output B. The first tick is always zero progress with no damage, so B gets neither a frame request nor `ScheduleAnimation`; B's animation runs only if something else requests a B frame.
- **Reachability:** every kick site I read also requests frames on the affected outputs (focus.rs:126, config.rs:1852, gesture.rs:543), so I could not build a real freeze.
- **Fix:** schedule a wakeup for each active output that received no damage rect.

### 5. Closing snapshot ignores the window's in-flight pose — minor, confidence high
- **Where:** drm.rs:10027-10035 and 10301-10310; state.rs:3475.
- **Code:** `let visual = state.root_surface_visual_state(surface_id);` then `rects.push(influence)`; later `lifecycle_pose(close_style, snapshot.bounds(), output)`.
- **Scenario:** a window is closed mid-open (popin at 90%, or a slide still off-screen) or mid-move. The snapshot is captured and placed at the logical rect, so the image jumps to its final position and size before fading. Alpha is continuous because `opacity_alpha` includes the lifecycle factor.
- **Related:** the close pose is computed from capture bounds that include shadow and popups, so popin centre and slide distance differ from the open pose, which uses the frame rect.
- **Fix:** start the snapshot at `geometry_animation.visual_rect()` and derive the close pose from the frame rect.

### 6. Floating window resized by its client during an active animation can settle stretched — minor, confidence medium
- **Where:** state.rs:2605-2608 (`snap_settled_floating_geometry`); wl_surface.rs:3581; state.rs:3204-3216.
- **Code:** `if !managed.geometry_animation.settled_away_from(committed) { return false; }`
- **Scenario:** a floating dialog maps, the popin starts (410 ms by default), and the client commits a different size before it settles. `settled_away_from` is false while active, so the goal keeps the old size. After settling, `visual_rect != layout_rect_global`, so `mapping.frame` and `mapping.content` stay `Some`: the content is scaled into the old box and direct scanout stays off (drm.rs:11291-11293). It heals only on the next qualifying commit or the next `relayout_dirty_workspaces` over the active workspace (tiling.rs:1543-1551).
- **Not verified:** whether such a commit always dispatches `WorkspaceStateChanged` (the condition above wl_surface.rs:3535).
- **Fix:** re-check `settled_away_from` when the animation settles in the pump, or retarget size on commit while active.

### 7. A workspace switch during a transition discards the running one — minor, confidence high
- **Where:** state.rs:2168-2182 and 1986-1992.
- **Code:** `group.transition = Some(WorkspaceGroupTransition::pending(previous, next, direction));`
- **Scenario:** A→B is at 50% and the user switches to C. The A/B transition is replaced; A vanishes and B snaps to progress 0 of the new slide. `begin_workspace_swipe` likewise drops a running timed transition (`group.transition = None`). Reversal A→B→A is handled correctly through `request_goal`.
- **Fix:** carry the current visual offset of the outgoing workspace into the new transition.

### 8. Workspace style `fade` still slides — minor, confidence medium on intent
- **Where:** visual_animation/workspace.rs:179-203; state.rs:2125-2140.
- **Code:** `translation_x: -sign * self.outgoing.scale_i32(width)` unconditionally; only `if !fades { motion.alpha = u8::MAX; }` depends on style.
- **Scenario:** with the shipped default `style = "fade"` (config.toml.example:167-179) workspaces slide and fade, identical to `slidefade`. Hyprland's `fade` is a crossfade with no motion.
- **Fix:** zero `translation_x` when the resolved style is `AnimationStyle::Fade`.

### 9. `speed` has no upper bound — minor, confidence high
- **Where:** animation_config.rs:455-459 and 137-146.
- **Code:** `if !speed.is_finite() || speed <= 0.0 { bail!(…) }`
- **Scenario:** `speed = 100000` gives a 10^7 ms duration. A new window starts at alpha 0 (window.rs:132-135) and stays near-invisible for hours while the pump runs every refresh.
- **No panic:** `started_at + duration` (track.rs:183) cannot overflow at the 1.8e16 s maximum.
- **Fix:** clamp the duration to a few seconds.

### 10. `KickOutput` does full per-window work on every frame completion — minor (perf), confidence high
- **Where:** output_scheduler.rs:421-423; state.rs:3325-3332 and 3376-3462.
- **Code:** `.filter(|surface| self.root_surface_motion_bounds(*surface).is_some_and(…))` over all managed windows.
- **Scenario:** every `FrameCompleted` on every output builds `root_surface_visual_state` up to three times per managed window (state.rs:3150-3154, then 3392), plus a `BTreeSet`, a `Vec` of windows and a `BTreeSet` of advanced surfaces, even when nothing is animating.
- **Related:** `RectMapping::between` is `Some` for a pure translation, so `scale_scene_items_into_visual_box` (drm.rs:11346-11354) clears `opaque`/`opaque_region` and forces full item damage for every moving window.
- **Fix:** keep an "any animation, pending goal or transition" flag and return early; keep opaque regions when the mapping has scale 1.

### 11. Progress is sampled at pump time, not presentation time — minor, confidence medium
- **Where:** drm.rs:6624 and 6630.
- **Code:** `self.advance_and_schedule(state, dispatcher, Instant::now());`
- **Scenario:** the sample taken at flip-complete is shown one refresh later. A global `Kick` between vblanks (focus change, map) re-samples at an arbitrary instant, so step sizes are uneven for that frame. This interacts with known (c): early `ScheduleAnimation` wakeups shift the sample time further.
- **Fix:** sample at the scheduler's predicted presentation time.

### 12. Animation damage rects omit some drawn area — minor (latent behind known (a)/(b)), confidence high
- **Where:** state.rs:3392 and 3443-3447; state.rs:3455-3460 with 3131-3140.
- **Code:** `let damage_rect = self.root_surface_visual_damage_rect(surface);` (the logical rect).
- **Scenario:** alpha-only changes damage the logical influence rect even when the window is drawn at a different visual pose. Pose changes damage only frame plus shadow, while popups and subsurfaces outside the frame are also moved by `map_layout_rect`. This becomes visible once partial repaint works.
- **Fix:** damage the union of the mapped surface-tree bounds at the old and new pose.

### 13. Invisible snapshots are captured and kept — minor, confidence high
- **Where:** closing.rs:95-98 and 156-159; drm.rs:9955-9984.
- **Scenario:** with `fadeOut` disabled or shorter than `windowsOut`, alpha is 0 but the snapshot lives, damages and drives the pump until the pose track ends. `closing_snapshot_eligible` also does not check that the window's workspace is visible or that the session is unlocked, so a synchronous GPU capture (`realize_closing_texture`, main thread) runs for windows nobody can see. Locked frames do not draw snapshots, so nothing leaks to the screen.
- **Fix:** finish when alpha has settled at 0; skip capture for non-visible windows.

### 14. Picking ignores workspace motion — minor, confidence medium
- **Where:** drm.rs:11139 against state.rs:3275-3288.
- **Scenario:** the translation is applied to scene items only. During a transition, or a held touchpad swipe that can last seconds, hits resolve against untranslated logical positions of the active workspace. scene/visibility.rs:4-6 documents that input follows the logical active workspace, so this may be intended.

## Interaction with known issues
- (a)/(b) hide finding 12.
- (c) worsens finding 11.
- (e) I did not find anything new in the snapshot tier placement (drm.rs:10431-10433).

## Checked and found sound
- **Progress maths:** `UnitValue` conversions clamp and reject NaN (track.rs:11-21, 76-89); zero duration settles immediately (track.rs:183, 445); time before start gives 0.
- **Bezier:** x controls are validated to 0..=1 and finite (animation_config.rs:351-360); the solver falls back to bisection; y is clamped, so overshoot curves cannot give negative sizes or out-of-range alpha.
- **Pose maths:** `round_i32` saturates; widths and heights are `.max(0)`; `lerp_u8` and `scale_i32` cannot overflow.
- **Retargeting:** tracks restart from the currently sampled value (track.rs:428-431; window.rs:73-91, 429-430; workspace.rs:331-335); position and size axes are independent.
- **Config reload:** a zero duration snaps every animation type to its goal, and reload kicks the pump (config.rs:1853).
- **Suspend, VT switch, DPMS:** sampling is absolute time, so animations finish on the first tick after resume. The pump pauses and resumes workspace transitions (state.rs:3537-3541), and the session-active path kicks it (dbus.rs:734).
- **Completion:** the final frame is damaged for windows, snapshots (`finished` pushes `before_visual`) and transitions (`Finished` damages group outputs); `completed_transition_outputs` is produced once because the transition is set to `None` in the same pass.
- **Idle pump:** no-damage ticks go `ScheduleAnimation` → frame → `FrameCompleted(NoPresent)` → `KickOutput`, and settled tracks clear their `active` flags.
- **Swipe tracking:** aborted on device or seat teardown (libinput.rs:483/560, seat.rs:2189/2225, seats.rs:629); `settle_workspace_swipe` drops the transition when the session is inactive; a concurrent `activate_workspace` takes ownership cleanly.
- **Close timing:** capture happens synchronously before teardown on all three paths (null-buffer commit wl_surface.rs:2956, `delete_self` 4443, disconnect 4678, toplevel destroy xdg_surface.rs:2467); duplicates are rejected by `source()`.
- **Scanout:** blocked only while a mapping, non-identity motion or transition exists (drm.rs:11291-11295); no framebuffer is created for items that later lose `direct_scanout`.

## Assumed, not verified
- **Gnomed pose:** it has height 0 (window.rs:338-341), and `blur_source_transform` divides by `bounds.height` (render/visual.rs:147-152). I did not trace whether a zero-height blur ring reaches it.
- **Disconnect order:** on client disconnect, subsurfaces or popups may already be gone when the root's `on_client_disconnect` captures, giving a partial snapshot. I did not check the order.
- **Snapshot orientation:** the snapshot is captured with the capture output's scale and `presentation_transform`. I did not check it on an output with a different scale or transform.

## Not read
- state.rs outside roughly 1890-2265, 2460-2890, 3120-3750, 4050-4075 and 4430-4635.
- tiling.rs outside 1405-1740; its non-test set_goal/start_opening sites are all in that range.
- src/window.rs: searched only, no animation references found.
- xdg_surface.rs: only 2440-2480 (fullscreen and configure paths not read).
- drm.rs: test modules, `collect_surface_snapshots`, `client_blur_for_snapshots`, `push_root_surface_effect_elements`, the render planner and damage tracking.
- Renderer `capture_transparent` implementations, scheduler/frame_clock.rs, capture.rs (toplevel export against the visual mapping), session-lock code.
- scene/visibility.rs beyond `output_workspace_ids`, input/pick.rs non-test code, config.rs beyond 1835-1856 and 2325-2348.
