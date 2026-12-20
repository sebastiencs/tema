## Review: KMS resource discovery and output bring-up (tema)

Read-only review; nothing was built or run. Kernel/driver behaviour is quoted from memory throughout, and flagged where a finding depends on it.

### How discovery and bring-up are structured

`udev.rs` enumerates the `drm` and `input` subsystems, asks logind `TakeDevice` for every `cardN`, and calls `Drm::create_drm` on each fd, so every card gets its own GBM device and renderer. `create_drm` sets the client caps, then `list_resources` snapshots planes, CRTCs, encoders and connectors once into `DrmResources`. `find_valid_connectors` pairs each connected connector with the first already-active unclaimed CRTC. `init_drm_output` allocates two scanout buffers for the connector's preferred mode and TEST_ONLY-commits the primary plane only. The first rendered frame then commits plane state only (`pending_modeset.crtc == None`). A full modeset (MODE_ID, ACTIVE, connector CRTC_ID) happens only on VT resume, DPMS-on, re-enable and mode change, via `test_crtc_restore` / `arm_tested_crtc_restore`. After `create_drm`, `Drm.resources` is used only for `cursor_width` / `cursor_height`. udev `change` events only re-copy the cached `in_use.connector` into `State`.

### Findings

**1. No runtime hotplug: connectors are never re-probed, added or removed — major, confidence high**
- `src/udev.rs:385-426` (`handle_change_device` → `sync_output_nodes_for_backend`), `src/drm.rs:6366-6368`, `src/state.rs:450-516` and `5371-5408`.
- `refresh_from_backend` reads `drm.output_connector_in_use(self.drm_crtc_id)`, which is the `Connector` cloned at startup (`src/drm.rs:5529-5534`). Nothing calls `list_resources`, `make_connector` or `find_valid_connectors` after `create_drm` (`src/drm.rs:2901`, `2911`).
- Scenarios:
  - A monitor plugged in after start never becomes an output.
  - An unplugged monitor stays an enabled output; windows and pointer can remain on it, and flips keep being submitted.
  - A different monitor on the same port (KVM, dock) keeps the old EDID, mode list, physical size, HDR/VRR capabilities and old timings, with no modeset.
  - MST connectors that appear or disappear are never seen.
  - A card with nothing connected at startup fails with `"no usable connector"` (`src/drm.rs:2912-2914`) and is released to logind (`src/udev.rs:785`), so a later plug on that GPU cannot work at all. This is the usual hybrid-laptop dGPU case.
- Change events during an inactive session are dropped (`src/udev.rs:406-411`). Resume only re-probes outputs it already has (finding 3).
- Fix direction: on `change`, re-read resources and connectors, diff against `Drm.outputs`, then create or tear down outputs; do the same on resume.

**2. Startup adopts whatever KMS state it inherits; it never sets mode, routing or ACTIVE — major, confidence high on the code, medium on each trigger**
- `src/drm.rs:5508-5513`: `(crtc.active && !claimed_crtcs.contains(crtc_handle)).then_some(crtc)`.
- `src/drm.rs:5250`: `pending_modeset: Some(PendingModeset { geometry, crtc: None })`.
- `src/drm.rs:5288-5300`: the startup TEST_ONLY commit carries only plane FB/CRTC/geometry.
- `src/drm.rs:4249-4270`: CRTC and connector properties, and the detach of other planes, are added only when `pending.crtc.is_some()`.
- Consequences:
  - **(a) CRTCs that are off.** Only CRTCs with `ACTIVE=1` are candidates. With no fbdev emulation, or after tema's own exit path (`disable_outputs`, `src/udev.rs:464`) when another process keeps the card open so the kernel's lastclose restore does not run, a connected connector is skipped without a log line. If none is active, the session ends with `no usable output`. I assumed, without verifying, that a GPU hot-added while the VT is in graphics mode also arrives with CRTCs off.
  - **(b) Routing is guessed.** The connector's current encoder/CRTC is never read; there is no `current_encoder` use anywhere. Each connector takes the lowest-handle active unclaimed CRTC from its `possible_crtcs` union, greedily and without backtracking. If the previous master routed connector X to CRTC B and Y to CRTC A, tema believes X is on A. Its "X" output (name, EDID, scale, preferred-mode geometry) is then shown on Y's monitor, because the first commit never writes the connector `CRTC_ID`.
  - **(c) Mode is assumed.** `drm_mode` is the preferred mode (`src/drm.rs:5127-5130`), but the CRTC keeps the inherited mode (for example `video=` on the kernel command line, or a firmware mode kept by i915 fastboot). Either the plane-only TEST fails and the connector is skipped (`src/drm.rs:5114`), or it passes with the plane clipped. In the second case the desktop is cropped or offset and `configured_mode` (refresh, size) is wrong until the first VT switch does a real modeset. This relies on kernel plane clipping in `drm_atomic_helper_check_plane_state`.
  - **(d) Leftover overlays.** Overlay planes left enabled by the previous master are not detached by the first commit; they stay above tema's primary plane until the first full modeset. The cursor plane is handled, because `append_cursor_plane_changes` runs on every commit.
  - **(e) Unused CRTCs.** CRTCs and connectors tema does not use are never disabled.
- Fix direction: build one atomic commit at startup that sets, for every chosen output, connector `CRTC_ID`, `MODE_ID` and `ACTIVE`, disables unused CRTCs and planes, prefers the connector's current CRTC, and accepts inactive CRTCs.

**3. VT resume with a connector reporting "disconnected" drops the output permanently, and ends the session if it was the last — major, confidence high on the code path, medium on frequency**
- `src/drm.rs:3412-3422`: `retained_assignment_failure(connected, …)` returns `"connector is not connected"`.
- `src/drm.rs:8273-8276` pushes the CRTC to `failed`.
- `src/udev.rs:656-668` removes the output node, removes the backend if it has no outputs left, then `finish_drm_restore` → `fatal_if_no_output` → `SessionFault::NoUsableOutput` shutdown.
- Scenario: one DP monitor that drops HPD while asleep, off, or switched to another input. Switching back to tema's VT makes `get_connector(force)` report disconnected, and the compositor exits with all clients. I did not check whether this shutdown path is fatal or only isolates.
- With several monitors the output is removed from `State` but its `DrmOutput` stays in `Drm.outputs` (buffers and cursor slots retained) and is retried on every later resume. Even if that later restore succeeds, `src/drm.rs:8253-8255` just `continue`s, so the output never returns. This compounds finding 1.
- Any transient TEST_ONLY failure in `test_crtc_restore` takes the same path.
- Fix direction: keep a disconnected or failed output parked and retry it on hotplug or the next resume; do not treat "no output right now" as fatal after startup.

**4. Restore and modeset commits are per output and never include other CRTCs — minor, confidence medium (kernel semantics from memory)**
- `src/drm.rs:3093-3102` (one `restore_output` per CRTC) and `src/drm.rs:3521-3578` (`modeset_request` touches one CRTC, one connector, and the planes possible on that CRTC).
- If another master (or finding 2b) left connector X on a CRTC other than the one tema records, tema's commit moves X to its CRTC. The old CRTC then stays enabled with no connector, which `drm_atomic_helper_check_modeset` rejects with EINVAL (enable/connector mismatch). Each single-CRTC TEST fails, and the outputs are dropped through finding 3.
- Fix direction: one commit covering all outputs plus disables of unused CRTCs.

**5. 10-bit scanout buffers are allocated with the XRGB8888 modifier set — minor, confidence high on the code, medium on impact**
- `src/drm.rs:2330-2334`: `primary_plane()` returns `&plane.formats[&DrmFourcc::Xrgb8888].modifiers`.
- `src/drm.rs:5360-5380`: `make_render_buffer(…, fourcc, …)` intersects the renderer's modifiers for `fourcc` with that 8-bit set, including when `fourcc` is `Xrgb2101010` or `Xbgr2101010`.
- On planes whose modifier list differs per format, GBM may pick a modifier the plane rejects for 10-bit. From memory, i915 exposes CCS modifiers only for 8888 formats. `add_fb2` or the TEST then fails, and `scanout_attempts` silently falls back to XRGB8888, so 10-bit and HDR never engage (this feeds known item (d)). A valid 10-bit-only modifier is also excluded.
- `prepare_output_mode` (`src/drm.rs:3182-3208`) has the same problem.
- Fix direction: look up `plane.formats[&fourcc].modifiers`.

**6. `get_in_formats`: panics and a possible infinite loop on kernel data — minor, confidence high on the code**
- `src/drm.rs:5871`: `DrmFourcc::try_from(format).unwrap()`. Any plane advertising a fourcc the `drm-fourcc` 2.2.0 enum does not know aborts the compositor at startup (`panic = "abort"`). The path used when `IN_FORMATS` is absent filters with `.ok()` instead (`src/drm.rs:5650`). The crate is built with `build_bindings`; I did not verify which header its enum is generated from.
- `src/drm.rs:5902`: `bitfields = (bitfields >> index + 1) << index + 1`. When bit 63 is set, the shift amount is 64. In a debug build this is an overflow panic. In release the shift is masked to 0, `bitfields` never changes, and the loop never ends. It needs a plane with at least 64 formats and a modifier valid for the 64th format of a window, which is rare.
- `src/drm.rs:5903`: `formats[(index + offset) as usize]` has no bounds check.
- `src/drm.rs:5824`: `get_property_blob(prop).unwrap()`. `src/drm.rs:5848`: `assert_eq!(header.version, 1)`.
- Fix direction: skip unknown fourccs while keeping index positions, clear the lowest bit with `bitfields &= bitfields - 1`, bounds-check the index, and return `Err` instead of unwrapping or asserting.

**7. `get_props` unwraps ioctl results during enumeration — minor, confidence high on the code, low on likelihood**
- `src/drm.rs:2108-2113`: `drm.get_properties(plane).unwrap()`, `drm.get_property(prop).unwrap()`, `.expect("invalid name")`.
- Used by `make_crtc`, `make_plane` and `make_connector`, both at startup and when a parked device is opened on resume. ENODEV (GPU removed mid-enumeration) or any ioctl error aborts the process, although every caller already has a skip path.
- `readable_properties` (`src/drm.rs:3500`) is the fallible version; use it.

**8. `CursorPlaneHotspot` client cap is enabled but `HOTSPOT_X` / `HOTSPOT_Y` are never written — minor, confidence medium (kernel ≥ 6.6 behaviour from memory)**
- `src/drm.rs:2884`: `set_client_capability(drm::ClientCapability::CursorPlaneHotspot, true)`.
- No `HOTSPOT` property is looked up anywhere in `src/` (not in `make_plane` at `src/drm.rs:5598-5702`, nor in `append_cursor_plane_changes` at `3773+`).
- On virtualized drivers with `DRIVER_CURSOR_HOTSPOT` (vmwgfx, virtio-gpu, qxl, vboxvideo), the cap is what makes the cursor plane visible to atomic clients, and it obliges the client to supply the hotspot. Without it the host draws the cursor with hotspot (0,0), so the visible pointer is offset from the click position by the cursor's hotspot.
- Fix direction: read the two properties and set them with the cursor fb; otherwise do not enable the cap, which gives a software cursor on those drivers.

**9. Interlaced / doublescan modes alias progressive ones — minor, confidence medium**
- `src/state.rs:176-190`: `from_drm_mode` computes refresh from clock/htotal/vtotal and ignores `flags` and `vscan`.
- `src/drm.rs:3136-3144`: `drm_mode_for` returns the first connector mode whose `OutputMode` is equal.
- 1920x1080i60 and 1080p30 share clock and totals (CEA timings, from memory), so both map to `1920x1080@30000`. The kernel sorts the interlaced one first (its `vrefresh` is 60), so a client asking for 1080p30 through wlr-output-management gets the interlaced mode. The interlaced mode is also advertised at half its field rate.
- Fix direction: filter out or separately key `INTERLACE` / `DBLSCAN` modes, and account for the flags in the refresh.

**10. Resume validates the retained mode by size only and refreshes nothing else — minor, confidence high on the code**
- `src/drm.rs:3413-3417`: `candidate.size() == mode.size()`.
- `src/drm.rs:3446-3453`: only `connector.state` and five property handles are updated; `modes`, `preferred_mode`, `edid`, `cta`, `hdr`, `vrr_capable`, `max_bpc` and physical size are not.
- A monitor swapped while on another VT, with the same resolution but different timings, gets the old timings (for example 1440p165 sent to a 60 Hz panel). All published identity and capabilities, including the HDR decision and the VRR range, stay those of the old monitor. This interacts with known items (a) and (d).
- Fix direction: rebuild the `Connector` from the probe and compare full timings.

**11. Planes are owned per CRTC by `possible_crtcs` only; a shared plane is never claimed — minor, confidence medium on the code, low on x86 impact**
- `src/drm.rs:5515-5526`: `in_use.planes` is every plane whose mask includes the CRTC; the primary is the first `Primary` with XRGB8888, in `HashSet` order.
- `src/drm.rs:2336-2341`: `cursor_plane()` is the first `Cursor` plane with ARGB8888.
- On hardware where a primary or cursor plane is valid for several CRTCs (some ARM display controllers), two outputs select the same plane.
- Every modeset or disable (`src/drm.rs:3571-3576`, `2097-2100`, `4109-4116`) writes `FB_ID=0` / `CRTC_ID=0` to all planes possible on that CRTC. If such a plane is active on another CRTC, it is torn down and that CRTC is pulled into the commit; with a non-blocking commit and a flip pending there, that can return EBUSY. From memory, amdgpu overlay planes carry a multi-CRTC mask; this is harmless only because tema never enables overlays itself.
- Fix direction: claim planes globally, and detach only planes whose current `CRTC_ID` is this CRTC.

**12. Connector properties that are not handled — minor, confidence high that they are absent**
No occurrence in `src/` of:
- `link-status`: a `BAD` link after failed training is never answered with a modeset.
- `non-desktop`: a headset would be treated as a normal output if its CRTC happens to be active.
- `panel orientation`: rotated panels are shown unrotated; `transform` is fixed at 0 and output-management rejects non-zero (`src/output_management.rs:165`).
- `SIZE_HINTS`: the cursor fb is always the `DRM_CAP_CURSOR_WIDTH/HEIGHT` maximum.

Also, at exit `disable_outputs` (`src/drm.rs:2994`, `2076-2102`) clears ACTIVE, MODE_ID, CRTC_ID and planes, but leaves `GAMMA_LUT`, `CTM`, `Colorspace`, `HDR_OUTPUT_METADATA`, `VRR_ENABLED` and `max bpc` programmed for the next master. `VRR_ENABLED` is in turn inherited at startup from the previous master (`src/drm.rs:5572-5575`).

### Checked and found sound
- `possible_crtcs` is treated as an index mask for both planes (`src/drm.rs:5548`) and encoders (`5589`); the index comes from `resources.crtcs().enumerate()` (`5029-5034`).
- Two connectors cannot claim the same CRTC (`claimed_crtcs`). More connectors than CRTCs skips the extras without a panic.
- The primary plane is selected by the `type` enum resolved by name (`src/drm.rs:5599-5619`). The `formats[&Xrgb8888]` index in `primary_plane()` is guaranteed by the selection predicate.
- The cursor plane is optional.
- Optional properties (`IN_FENCE_FD`, `FB_DAMAGE_CLIPS`, `VRR_ENABLED`, `vrr_capable`, `max bpc`, `Colorspace`, `HDR_OUTPUT_METADATA`, `GAMMA_LUT`, `GAMMA_LUT_SIZE`, `CTM`, `content type`, `ACTIVE`, `MODE_ID`, connector `CRTC_ID`) are all `Option` with a missing path. `Colorspace` values are resolved by name. `max bpc` is checked against the property range before being written.
- `IN_FORMATS` absent falls back to the plain format list with `Modifier::INVALID`. Header and section slices are bounds-checked with `blob.get(..)`, and there are no unsafe pointer reads.
- `add_framebuffer`: plane count is limited to 1..=4, distinct GEM handles are each closed once on every path, and the fb id is checked for zero. Handles live only for import → `ADDFB2` → close on the single-threaded KMS fd, whose handle namespace is separate from GBM's fd, so the double-import hazard does not arise here.
- `MODIFIERS` flag: it is omitted for `LINEAR` as well as `INVALID`. I believe drivers then infer LINEAR from the buffer, but did not verify this per driver.
- Mode blobs are destroyed on every path I traced in `prepare_output_mode`, `discard_prepared_mode`, `stage_output_mode`, `install_staged_mode`, `test_crtc_restore`, `arm_tested_crtc_restore`, `deactivate_output_crtc`, `reactivate_output` and `discard_reactivation`.
- `try_create_lease`: ioctl number 0xC6, `O_CLOEXEC`, and the fd is wrapped only after the ioctl succeeds. An empty lease is accepted by the kernel as far as I remember; a failure falls through to the next allocator origin.
- `Drop for Drm` / `RenderBuffer`: context made current, then target → framebuffer → BO, with the renderer dropped before GBM.
- Multi-GPU: each card renders its own outputs. A card where GBM, the renderer or outputs fail is logged and released without a panic. Cross-GPU client buffer import was not reviewed.
- Pause/resume gating in `udev.rs` (`awaiting_drm_resume`, parked fds, `resumed_fds`) and GPU removal (`Gone`, udev `remove`) reach `remove_drm_backend` without unwraps on the DRM path.

### Not read
- `src/drm.rs`: `DrmOutput` impl (1811-1972), 3850-4090, 4420-4679 (tail of the commit path and cursor helpers), and all tests.
- `src/drm/edid_cta.rs` was not opened; I only checked that it is fed the raw EDID blob at `src/drm.rs:5723-5726`.
- `src/drm/node.rs` tests (348+).
- `src/udev.rs` tests after 1216.
- `src/output_management.rs` outside 138-226 and 380-580; `src/output_power.rs` after line 120.
- `src/gbm/gbm.rs` 400-592 (`GbmSurface`, `BufferObject` impls).
- The forked `drm` crate and `edid-rs` were not inspected. `get_connector(handle, true)` meaning "force probe", non-UTF-8 handling of EDID strings, and `edid_rs::parse` panic-safety are assumptions.
