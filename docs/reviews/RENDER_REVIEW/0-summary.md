# Rendering pipeline review — summary

Date: 2026-11-22. Branch `wip` at `4f2f61f`. Read-only review: nothing was built or run, so every finding comes from reading code and none has been reproduced.

Eight reviewers each read one slice; their reports are files 1–8 in this folder, unedited (7 and 8 were added in a second round). This file is the cross-check: what several slices agree on, and which findings I re-read in the code myself.

- **Checked** = I opened the cited lines and the code does what the report says.
- **Reported** = from the reviewer only; I did not re-read it.

References like `1-#4` mean report 1, finding 4.

## 1. Damage tracking is effectively off

Three independent causes each force a full-output repaint, so partial damage almost never happens:

| Cause | Where | Ref | Status |
|---|---|---|---|
| Damage history stores the already age-accumulated region, so it never shrinks after the first full frame | `drm/render_planner.rs:140,213`, `drm/output_pipeline.rs:402` | 1-#1 | Checked |
| With the hardware cursor visible, `last_scene` has one more entry than `items`, so the scene diff reports a restack every frame | `drm/render_planner.rs:124-136,375-385`, `drm.rs:8973` | 2-#1 | Checked (the diff and the chained list; not that the software-cursor list is non-empty while the plane is active) |
| Any effect element (border, rounding, shadow, blur) forces a full redraw with `preserve_contents = false` | `drm/render_planner.rs:163-168,217-220` | 2-#5 | Checked; looks intentional |

Bugs that are hidden today because every frame is full, and will show once the above is fixed:

- Both renderers clear the whole target unscissored when the damage *bounding box* equals the output, then draw only inside the damage rects. `render/gles/pipeline.rs:91-98`, same test in `render/vulkan/draw.rs:993`. 4-#2. Checked (GLES side).
- `force_full_redraw` set while a flip is in flight is cleared by that flip. `drm/output_pipeline.rs:410`. 1-#6. Checked.
- Window opacity below 255 leaves the item flagged opaque, so occlusion removes damage from what is beneath. `drm.rs:9366-9385`. 2-#4. Checked that `alpha` is not consulted there.
- Items whose visible damage is empty are drawn over their whole bounds (`unwrap_or(item_bounds)`). `render/gles/pipeline.rs:464`. 4-#11. Checked.

## 2. Failure paths

- **A failed render is still flipped.** `Drm::render_output` logs the error and returns a normal completion; the stale buffer is committed and recorded as valid. `drm.rs:3697-3703`. 1-#4. Checked.
- **One failed commit disables the hardware cursor for the session.** `clear_cursor_plane_slots` drops both slot buffers; they are only allocated in `create_drm`. `drm.rs:4736-4741`, `2947`. 1-#2, 5-#6. Checked.
- **A failed commit is retried immediately, with no backoff.** `scheduler/output_scheduler.rs:414-418`. 5-#2. Checked.
- **The flip watchdog drops in-flight state the kernel may already have accepted**, including a direct-scanout framebuffer, and flip events are matched by CRTC only. `drm.rs:8081-8116`, `8761-8772`, `drm/output_pipeline.rs:432-441`. 1-#3, 1-#9, 5-#3, 5-#15. Checked the discard code and the deadline (4 refreshes, minimum 50 ms, taken before scene build); the consequences depend on kernel behaviour and are reported.
- **A zero-duration one-shot disarms the timerfd** when the deadline has just passed. `scheduler/output_scheduler.rs:270-273,285-288`. 5-#8. Checked.
- Blobs leaked on error returns in the commit builders. 1-#7. Reported.
- `DrmReader` never recovers from an invalid event header or a read error. 1-#10, 5-#16. Reported.

## 3. Scheduling

- **No-damage frames fire frame callbacks at once and do not advance the clock**, so a client that commits only a frame callback can spin client and compositor. `drm.rs:7539-7565`, `scheduler/output_scheduler.rs:419`. 5-#1. Checked the path; the loop itself follows from the frame clock and is reported.
- **Submit budget ratchets up.** The budget is the max of recent `present − submitted_at` samples, which measures the slack before vblank, so the render deadline collapses to "right after the flip". `scheduler/completion.rs:124-130`, `scheduler/frame_clock.rs:446-451,498-504,533-537`. 5-#5. Checked the formulae.
- **Millisecond clock saturates instead of wrapping** after 49.7 days of uptime. `drm.rs:8750-8759` (also `cursor.rs:574`, `wl_surface.rs:66`). 5-#4. Checked in `drm.rs`.
- **Surface damage and presentation feedback are consumed by the first output that plans the surface.** `wl_surface.rs:4051-4062`. 2-#3. Checked the take; multi-output staleness is reported.
- Buffer release depends on a later plan visiting the surface. 5-#7. Reported.
- `RenderAttempted{started:false}` can leave the scheduler blocked. 5-#9. Reported.

## 4. OpenGL ES

- **Identity-shader textures drawn after a variant-shader texture in the same batch are not drawn**: the variant path disables the vertex attribute arrays and the identity path never re-enables them. `render/gles/pipeline.rs:432-433,502-506,696-700`. 4-#1. Checked; it assumes both programs get the same attribute locations (same vertex shader, no `glBindAttribLocation`). Worth one test with an NV12 or colour-managed surface below an ARGB one.
- **`assert_eq!(gl::GetError(), NO_ERROR)` in dma-buf import**, without draining stale errors first. `render/gles/import.rs:250-251`. 4-#3. Checked.
- **Fence fd leaks when `eglCreateSyncKHR` fails.** `render/gles/context.rs:306-312`. 4-#5. Checked.
- External-only dma-bufs imported as `TEXTURE_EXTERNAL_OES` but bound as `TEXTURE_2D`. 4-#4. Checked the import and the bind; which drivers hit it is unknown.
- `wait_fence` uses the server-side `eglWaitSyncKHR`, so it does not block. 4-#6. Checked the call.
- `wait_acquire` skips the wait when the export fails; blur bounds not clamped to the target; GBM `[LINEAR]`-only list. 4-#7, 4-#8, 4-#14. Reported.

## 5. Vulkan

- **Linear-blend pass resources are destroyed while the explicit-sync frame is in flight**: only `(ops, kept_textures)` are parked. `render/vulkan/draw.rs:477-486,663-671`. 3-#1. Checked.
- **The FP16 blend image is replaced with no wait**, and its `Drop` destroys at once. `render/vulkan/pipeline.rs:192-208`, `resources.rs:375-385`. 3-#2. Checked.
- **Blur images are always `B8G8R8A8_UNORM`**, whatever the source format. `render/vulkan/effects.rs:67`. 3-#3. Checked the constant; the 10-bit and FP16 consequences are reported.
- **dma-buf fd leaks when the memory import fails**; sync-file fd leaks when the semaphore import fails (the comment there is wrong). `render/vulkan/memory.rs:35-52`, `sync.rs:123-133`. 3-#6, 3-#7. Checked.
- Unbounded blocking waits; fixed 1024-set descriptor pool; no device-lost handling. 3-#5, 3-#12, 3-#14. Reported.

## 6. Both renderers

- **Every SHM buffer is re-uploaded into a new texture on every plan**: `import_client_texture` has no SHM cache and neither backend has one. `drm.rs:9200-9216`. 2-#2, 3-#4, 4-#10. Checked at the `drm.rs` level.
- Per-frame allocation churn (uniform buffers, blur targets, descriptor pools). 3-#13, 4-#9. Reported.

## 7. Colour and HDR

- **A changed HDR infoframe reuses the old blob**: the reuse test compares `desired_hdr` with a value derived from `desired_hdr`, so it is always true. `drm.rs:2752-2763`. 6-#2. Checked.
- **VT restore re-arms only the content type**, not HDR, gamma or CTM. `drm.rs:3371-3372`. 6-#3, 1-#5. Checked.
- **EDID luminance byte 0 is decoded as 50 cd/m²** instead of "not provided". `drm/edid_cta.rs:122-127`. 6-#5. Checked the code; the spec reading is the reviewer's.
- **Tone-map gate compares source nits with destination nits.** `color/tonemap.rs:59-63`. 6-#7. Checked.
- Cursor, closing snapshots, lock blank and background drawn unconverted on a non-sRGB output. 6-#1, 2-#8. Reported.
- Tone mapping never targets the display's real peak on a PQ output; runtime HDR enable has no fallback; HDR on 8-bit scanout; PQ decode NaN above ~1.99. 6-#6, 6-#8, 6-#9, 6-#10. Reported.

## 8. Other

- `derive_logical_size` overflows on a client-chosen `buffer_scale` (abort in dev builds, which have overflow checks and `panic = "abort"`). `transform.rs:231-235`. 2-#9. Checked the arithmetic; not the `set_buffer_scale` validation.
- Direct scanout: a framebuffer is created per frame for every candidate, there is no backoff after a rejection, and any layer-shell surface prevents it. 1-#8, 2-#6. Reported.
- No cursor at all while the session is locked. 2-#11, 5-#11. Reported; may be deliberate.

## 9. Animations

No blocker. The track maths, retargeting, completion and suspend handling were found sound.

- **Interactive move/resize is drawn one frame late.** `set_goal` only stores the goal as pending; it is applied in `advance_with_introduction`, which runs at the next pump tick, while `visual_rect()` reads the current pose. `visual_animation/window.rs:534-551,568-596`. 7-#1. Checked the mechanism; not that the pointer-motion path never kicks the pump.
- **Closing snapshots are not tied to their DRM device.** `append_closing_snapshots` filters on workspace only, and nothing purges snapshots when a backend is removed. `drm.rs:10447-10455`. 7-#2. Checked the filter; the backend-removal part is reported.
- **Workspace style `fade` still slides**: `translation_x` is applied whatever the style. `visual_animation/workspace.rs:179-203`. 7-#8. Checked.
- **`speed` has no upper bound.** `animation_config.rs:455-459`. 7-#9. Checked.
- **A global `Kick` decides wakeups from global damage**, not per output. `drm.rs:6654-6661`. 7-#4. Checked; no real freeze was constructed.
- Animations that intersect no output advance only on a global kick; a closing snapshot ignores the window's in-flight pose; a floating window resized by its client mid-animation can settle stretched; a second workspace switch discards the running transition; `KickOutput` does per-window work on every frame completion. 7-#3, 7-#5, 7-#6, 7-#7, 7-#10. Reported.

## 10. KMS discovery and output bring-up

- **No runtime hotplug.** `list_resources` and `find_valid_connectors` are called once, from `create_drm`; a udev `change` only re-copies the cached connector into `State`, and is dropped while the session is inactive. `drm.rs:2901,5107`, `udev.rs:385-426`. 8-#1. Checked. A card with nothing connected at startup is released, so a later plug on it cannot work.
- **Startup adopts the inherited KMS state.** Only CRTCs that are already active are candidates, and the first commit carries plane state only (`pending_modeset.crtc == None`): mode, connector routing and `ACTIVE` are never written until the first VT switch or mode change. `drm.rs:5508-5513,5250`. 8-#2. Checked the active filter; the consequences (guessed routing, assumed mode, leftover overlay planes) are reported.
- **A connector that reports "disconnected" on VT resume drops its output for good**, and ends the session if it was the last. `drm.rs:3408-3422`, `udev.rs:656-668`. 8-#3. Checked the resume test; the removal and shutdown path is reported.
- **Resume validates the retained mode by size only** and refreshes neither the mode list nor the EDID. `drm.rs:3413-3417`. 8-#10. Checked.
- **10-bit scanout buffers use the XRGB8888 modifier set**: `primary_plane()` always returns `formats[&Xrgb8888].modifiers`. `drm.rs:2330-2334`. 8-#5. Checked the function; its use for 10-bit allocation is reported.
- **`get_in_formats` can panic or loop on kernel data**: `DrmFourcc::try_from(format).unwrap()` on an unknown fourcc, and `(bitfields >> index + 1) << index + 1` shifts by 64 when bit 63 is set. `drm.rs:5871,5902`. 8-#6. Checked.
- **`get_props` unwraps ioctl results.** `drm.rs:2104-2116`. 8-#7. Checked.
- **The `CursorPlaneHotspot` client cap is enabled but no `HOTSPOT_X`/`HOTSPOT_Y` is ever written** (matters on virtualised drivers). `drm.rs:2884`. 8-#8. Checked: no `HOTSPOT` in `drm.rs`, `udev.rs` or `state.rs`.
- Per-output modeset commits; interlaced modes aliasing progressive ones; planes shared between CRTCs; `link-status`, `non-desktop`, `panel orientation` and `SIZE_HINTS` not handled; colour properties left programmed at exit. 8-#4, 8-#9, 8-#11, 8-#12. Reported.

## Not covered

- `capture.rs`, `capture_dmabuf.rs` (only the copy step right after render was read).
- Colour-management protocol objects, `wp_fifo`, `wp_commit_timing`.
- Test modules, `render/vulkan/compare.rs`, `render/gles/smoke.rs`.
- Border, shadow and blur fragment shaders were only partly read.
