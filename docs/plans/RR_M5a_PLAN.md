# Plan: M5a — KMS Per-Format Modifiers, Shared Planes, Cursor Hotspots & Mode Fidelity

## Summary

Fixes KMS discovery, plane allocation, cursor plane programming, mode/connector filtering, and VRR/`max bpc` property lifecycle gaps (`8-#5`, `8-#8`, `8-#9`, `8-#11`, `8-#12` non-link-status/non-color parts): per-format primary-plane modifier lookup (unblocking 10-bit/HDR scanout per **D5**), global primary/cursor plane claiming across CRTCs (including hotplug exclusion of live outputs' planes) with CRTC-scoped plane detach, `HOTSPOT_X`/`HOTSPOT_Y` cursor programming (per **D6**) and `SIZE_HINTS` cursor plane sizing, interlaced/doublescan mode filtering, `non-desktop` connector skipping, `panel orientation` reading/logging (per **D11**), and clean startup/exit/pause VRR + `max bpc` resets (best-effort on pause ignoring `EACCES`).

## Prerequisites
- M1 (`8-#6`, `8-#7`) and M3a (modeset rollback / `TaggedAtomicModeReq`) committed and green on `render-review`.
- Runs in Wave 2 in its own git worktree (e.g. `.claude/worktrees/rr-m5a`) in parallel with M4b.

## Read First
- `RENDER_REVIEW_DESIGN.md` — Architecture §6, Decisions **D5**, **D6**, **D11**, Milestone **M5a**.
- `/home/sebastien/travaux/tema/RENDER_REVIEW/8-kms-discovery.md` — Findings `8-#5`, `8-#8`, `8-#9`, `8-#11`, `8-#12`.
- `src/drm.rs` (`Plane`, `Crtc`, `Connector`, `ConnectorInUse`, `ConnectorMaxBpc`, `CursorPlaneCandidate`, `CommittedCursor`, `output_disable_request`, `modeset_request`, `append_cursor_plane_changes`, `submit_render_buffer`, `fixed_cursor_plane_size`, `init_drm_outputs`, `init_drm_output`, `program_scanout_buffers`, `make_render_buffer`, `find_valid_connectors`, `make_crtc`, `make_plane`, `make_connector`, `quiesce_backend`, `crtc_assignment_tests`, `presentation_timing_tests`).
- `src/state.rs` (`OutputMode::from_drm_mode`).
- `src/udev.rs` (`Udev::process` `PauseDevice`, `quiesce_device`, `remove_drm_backend`).

## What It Is, and What It Is Not
- **What works when done:**
  - 10-bit (`Xrgb2101010`/`Xbgr2101010`) and 8-bit (`Xrgb8888`) scanout allocations intersect renderer modifiers against the primary plane's modifiers for **that exact fourcc** (not always `Xrgb8888`) and respect `Modifier::INVALID` wildcard parity (`8-#5`, D5).
  - Primary and cursor planes are claimed globally and deterministically across CRTCs (including existing live outputs on hotplug), and modeset/disable/commit detach paths only detach planes owned by that output or currently attached to that CRTC (`8-#11`).
  - Cursor planes program `HOTSPOT_X`/`HOTSPOT_Y` (per **D6**), track hotspot in `CommittedCursor` for async-flip gating, and honor plane `SIZE_HINTS` when sizing cursor buffers (`8-#8`, `8-#12`).
  - Interlaced/doublescan (`INTERLACE`, `DBLSCAN`, `vscan > 1`) modes are filtered out, `non-desktop` connectors (VR headsets) are skipped, and non-`Normal` `panel orientation` metadata is read and logged (`8-#9`, `8-#12`, D11).
  - `VRR_ENABLED` and `max bpc` are normalized on startup (never blindly inheriting a prior master's `VRR_ENABLED = true` or stale `max bpc`), reset cleanly on exit, and best-effort reset on session pause without failing on `EACCES` (`8-#12`).
- **What is out of scope:**
  - 0-connector startup GPUs, multi-CRTC atomic VT restore, full-timing mode matching, `link-status == BAD` retrain -> **M5b**.
  - KMS color/HDR properties (`GAMMA_LUT`, `CTM`, `Colorspace`, `HDR_OUTPUT_METADATA`) and 10-bit HDR gating -> **M6b**.
  - 90°/180°/270° rotated output rendering -> **D11** (explicitly out of scope).

## Decisions This Plan Relies On
| ID | Summary |
|---|---|
| **D5** | Fix per-format primary-plane modifier lookup (`8-#5`) before M6b gates HDR on 10-bit scanout. |
| **D6** | Keep `CursorPlaneHotspot` enabled and write `HOTSPOT_X`/`HOTSPOT_Y` on cursor commits. |
| **D11** | Read and log `panel orientation` metadata without implementing rotated output rendering. |

## Versions
No new dependencies.

## Phase Dependency Graph
All 4 phases touch `src/drm.rs` and run **sequentially**:
- `M5a-P1` (`drm.rs`) -> Per-format primary-plane modifier lookup (`8-#5`).
- `M5a-P2` (`drm.rs`) -> Global plane claiming + CRTC-scoped plane detach (`8-#11`).
- `M5a-P3` (`drm.rs`) -> Cursor `HOTSPOT_X`/`HOTSPOT_Y` + `SIZE_HINTS` (`8-#8`, `8-#12`).
- `M5a-P4` (`state.rs`, `drm.rs`) -> Interlaced/doublescan filtering, `non-desktop`, `panel orientation`, and startup/exit/pause VRR & `max bpc` resets (`8-#9`, `8-#12`).

---

## Phase M5a-P1: Per-Format Primary-Plane Modifier Lookup (`8-#5`, D5)

**Goal:** Look up primary-plane scanout modifiers by the target `DrmFourcc` (instead of always `Xrgb8888`) and handle `Modifier::INVALID` consistently across `make_render_buffer`, `init_drm_output`, and `prepare_output_mode`.

**Edit:**
- `src/drm.rs`

**Contracts:**
1. Add `ConnectorInUse::primary_plane_modifiers(&self, fourcc: DrmFourcc) -> Option<&BTreeSet<Modifier>>`:
   ```rust
   pub fn primary_plane_modifiers(&self, fourcc: DrmFourcc) -> Option<&BTreeSet<Modifier>> {
       self.planes[self.primary_plane_index]
           .formats
           .get(&fourcc)
           .map(|format| &format.modifiers)
   }
   ```
2. Add pure helpers `renderer_render_modifiers(renderer: &dyn Renderer, fourcc: DrmFourcc) -> Option<&[u64]>` (replacing the single-caller `renderer_can_render` at `src/drm.rs:5764`) and `intersect_scanout_modifiers(renderer_modifiers: &[u64], plane_modifiers: &BTreeSet<Modifier>) -> Vec<Modifier>`:
   ```rust
   fn intersect_scanout_modifiers(
       renderer_modifiers: &[u64],
       plane_modifiers: &BTreeSet<Modifier>,
   ) -> Vec<Modifier> {
       if renderer_modifiers.is_empty() {
           return Vec::new();
       }
       if plane_modifiers.contains(&Modifier::INVALID) {
           // Match `src/gbm/gbm.rs:288`: `[Modifier::INVALID]` triggers plain `gbm_bo_create`
           // without `FbCmd2Flags::MODIFIERS` on drivers lacking `IN_FORMATS`.
           if renderer_modifiers.contains(&Modifier::INVALID.0) {
               return vec![Modifier::INVALID];
           }
           if renderer_modifiers.contains(&Modifier::LINEAR.0) {
               return vec![Modifier::LINEAR];
           }
           return renderer_modifiers
               .iter()
               .copied()
               .map(Modifier)
               .filter(|modifier| *modifier != Modifier::INVALID)
               .collect();
       }
       renderer_modifiers
           .iter()
           .copied()
           .map(Modifier)
           .filter(|modifier| plane_modifiers.contains(modifier))
           .collect()
   }
   ```
3. In `Drm::make_render_buffer` (`src/drm.rs:6122`):
   - Replace `let (_, plane_modifiers) = in_use.primary_plane();` with:
     ```rust
     let Some(plane_modifiers) = in_use.primary_plane_modifiers(fourcc) else {
         return Err(std::io::Error::other(format!(
             "primary plane has no {fourcc:?} format"
         )));
     };
     ```
   - Compute `modifiers = intersect_scanout_modifiers(&format.modifiers, plane_modifiers)` (and pass `&modifiers` to `gbm.try_create_scanout_bo` at line `6152`).
4. In `Drm::init_drm_output` (`src/drm.rs:5853, 5873-5881, 5903-5905`):
   - Drop the unused `plane_modifiers` binding at line `5853` (`let (primary_plane, _) = in_use.primary_plane();`).
   - In `preferred_scanout_fourcc` predicate (`5903-5905`), check `renderer_render_modifiers(renderer, fourcc).zip(in_use.primary_plane_modifiers(fourcc)).is_some_and(|(rm, pm)| !intersect_scanout_modifiers(rm, pm).is_empty())` so a 10-bit format with disjoint renderer/plane modifiers falls back cleanly to 8-bit immediately.
   - Move the startup `"Selected output: ... modifiers={:?}"` log (`5873-5881`) right after `fourcc` selection (`5905`) and log `in_use.primary_plane_modifiers(fourcc)` for the chosen `fourcc` (not always `Xrgb8888`).

**Steps:**
1. Add `ConnectorInUse::primary_plane_modifiers`, replace `renderer_can_render` with `renderer_render_modifiers`, and add `intersect_scanout_modifiers` in `src/drm.rs`.
2. Update `Drm::make_render_buffer` and `Drm::init_drm_output` to use `primary_plane_modifiers(fourcc)` and `intersect_scanout_modifiers`.

**Tests:**
- `src/drm.rs`:
  - `primary_plane_modifiers_selects_per_format_modifiers_not_xrgb8888`: constructs a primary plane where `Xrgb8888` has `{Linear}` and `Xrgb2101010` has `{Modifier(0x1234)}` (disjoint from `Xrgb8888`), verifies `primary_plane_modifiers(Xrgb2101010)` returns `{Modifier(0x1234)}`, `primary_plane_modifiers(Xbgr2101010)` returns `None`, and `intersect_scanout_modifiers` matches `{Modifier(0x1234)}` (and returns empty when renderer lacks it).
  - `intersect_scanout_modifiers_handles_invalid_wildcard_without_mixing_invalid_and_explicit`: tests `plane_modifiers = {Modifier::INVALID}` with (a) GLES-style `[INVALID, LINEAR, 0x1234]` -> returns `[Modifier::INVALID]` (so `gbm.rs:288` takes plain create), (b) Vulkan/AMDGPU-style `[LINEAR, 0x1234]` -> returns `[Modifier::LINEAR]`, (c) `[0x1234]` -> returns `[Modifier(0x1234)]`, and (d) empty renderer modifiers -> returns empty.

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bins`
- `cargo test --bin tema -- drm::`

**Commit:** `Select primary-plane scanout modifiers per fourcc instead of reusing XRGB8888`

---

## Phase M5a-P2: Global Plane Claiming & CRTC-Scoped Plane Detach (`8-#11`)

**Goal:** Claim primary and cursor planes globally and deterministically across all CRTCs (excluding planes owned by already-live outputs on hotplug), and restrict plane detachment during modeset, commit, and disable to planes owned by that output or currently attached to its CRTC.

**Edit:**
- `src/drm.rs`

**Contracts:**
1. **`ConnectorInUse` explicit owned plane handles (`src/drm.rs:2658-2682`):**
   - Add `cursor_plane_index: Option<usize>` to `ConnectorInUse` (claimed exclusively for this CRTC, or `None` if no unclaimed `PlaneType::Cursor` supporting `Argb8888` is available for this CRTC).
   - `ConnectorInUse::planes: Vec<Plane>` contains ONLY:
     1. This output's exclusively claimed primary plane,
     2. This output's exclusively claimed cursor plane (if `Some`), and
     3. Any remaining **unclaimed** planes in `crtc.possible_planes` whose `plane.crtc_handle == Some(crtc.handle)` (stale planes currently attached to THIS CRTC at enumeration time that must be detached on initial modeset).
   - Sort `planes` deterministically by `u32::from(plane.handle)` AFTER assembly, and compute `primary_plane_index = planes.iter().position(|p| p.handle == claimed_primary).unwrap()` and `cursor_plane_index = claimed_cursor.and_then(|h| planes.iter().position(|p| p.handle == h))` AFTER sorting!
   - **CRITICAL INVARIANT:** No plane claimed as primary or cursor by CRTC A ever appears in CRTC B's `in_use.planes`, and no plane currently attached to CRTC A (`crtc_handle == Some(crtc_a)`) ever appears in CRTC B's `in_use.planes`.
   - Update `ConnectorInUse::cursor_plane(&self) -> Option<&Plane>` to return `self.cursor_plane_index.map(|i| &self.planes[i])`.
2. **Global bipartite plane claiming in `Drm::find_valid_connectors` & `Drm::init_drm_outputs` (`src/drm.rs:5789-5833, 6257-6316`):**
   - Add `claimed_planes: &HashSet<plane::Handle>` parameter to `find_valid_connectors` (update its 5 existing test call sites at `src/drm.rs:17572, 17591, 17601, 17618, 17665` to pass `&HashSet::new()`).
   - In `Drm::init_drm_outputs` (`src/drm.rs:5799-5820`): seed `claimed_planes` with the primary plane handle AND (if `Some`) cursor plane handle of **all** entries in `existing.values()` (including `output.unplugged == true`, matching CRTC exclusion at lines `5813-5816`), and pass `&claimed_planes` into `find_valid_connectors`.
   - Inside `Drm::find_valid_connectors`:
     - When building `choices: Vec<CrtcChoice<crtc::Handle>>` (`src/drm.rs:6281-6296`), filter each candidate CRTC to require at least one **unclaimed** (`!claimed_planes.contains(&handle)`) `PlaneType::Primary` supporting `Xrgb8888` in `crtc.possible_planes`, so hotplug never routes a new connector to a CRTC whose only primary plane is already claimed by an existing output.
     - Collect matched `(connector, crtc)` pairs from `assign_crtcs(&choices)`.
     - **Pass 1 — Bipartite primary-plane matching (reusing `assign_crtcs<plane::Handle>` at `src/drm.rs:2701`!):**
       - For each matched `crtc`, collect all unclaimed (`!claimed_planes.contains(&h)`) `PlaneType::Primary` handles supporting `Xrgb8888` in `crtc.possible_planes`, sorted deterministically by `(plane.crtc_handle != Some(crtc.handle), plane.crtc_handle.is_some(), u32::from(h))`. Set `CrtcChoice { current: candidates.iter().copied().find(|h| planes.get(h).is_some_and(|p| p.crtc_handle == Some(crtc.handle))), candidates }`.
       - Call `assign_crtcs(&primary_choices)` so constrained CRTCs are NEVER starved by unconstrained CRTCs! Filter to pairs that received `Some(primary_handle)` and insert all assigned primary handles into `let mut claimed = claimed_planes.clone();`.
     - **Pass 2 — Bipartite cursor-plane matching (reusing `assign_crtcs<plane::Handle>`):**
       - For each surviving matched `crtc`, collect all `!claimed.contains(&h)` `PlaneType::Cursor` handles supporting `Argb8888` in `crtc.possible_planes`, sorted deterministically by `(plane.crtc_handle != Some(crtc.handle), plane.crtc_handle.is_some(), u32::from(h))`. Set `CrtcChoice { current: candidates.iter().copied().find(|h| planes.get(h).is_some_and(|p| p.crtc_handle == Some(crtc.handle))), candidates }`, call `assign_crtcs(&cursor_choices)`, and insert all assigned cursor handles into `claimed`.
     - **Pass 3 — Per-CRTC `planes` assembly:**
       - For each `(connector, crtc, primary_handle, cursor_handle)`: collect `[primary_handle]`, optional `[cursor_handle]`, plus any `!claimed.contains(&h)` plane in `crtc.possible_planes` with `plane.crtc_handle == Some(crtc.handle)`; sort by `u32::from(plane.handle)`; compute `primary_plane_index` and `cursor_plane_index` by `.iter().position(...)`.
3. **CRTC-scoped detach verification across all 4 detach sites (`src/drm.rs`):**
   - `output_disable_request` (`2451`): detaches `in_use.planes` (strictly owned primary, owned cursor, and stale planes attached to THIS CRTC — never another CRTC's plane).
   - `Drm::modeset_request` (`4160`), `Drm::submit_render_buffer` (`4726`), `Drm::program_scanout_buffers` (`6056`): detach `extra` in `in_use.planes` where `extra.handle != primary_plane.handle` (strictly this CRTC's cursor/stale planes, never another CRTC's active plane).

**Steps:**
1. Update `ConnectorInUse` with `cursor_plane_index: Option<usize>` (including `M5a-P1`'s new `ConnectorInUse` test literal in `src/drm.rs`) and update `cursor_plane()`.
2. Update `Drm::init_drm_outputs` to collect already-claimed primary/cursor plane handles from all `existing.values()` and pass them into `Drm::find_valid_connectors`.
3. Filter `choices` by `!claimed_planes` and implement bipartite primary + cursor plane claiming (reusing `assign_crtcs`) and sorted CRTC-scoped `in_use.planes` construction in `Drm::find_valid_connectors` (updating the 5 test call sites at `17572, 17591, 17601, 17618, 17665`).

**Tests:**
- `src/drm.rs` (`crtc_assignment_tests`):
  - `shared_primary_and_cursor_planes_are_claimed_disjointly_across_crtcs`: two CRTCs sharing `possible_planes` (including constrained case: CRTC 0 accepts `{P0, P1}` while CRTC 1 accepts only `{P0}`, plus 1 shared cursor plane and 1 overlay attached to CRTC 0) -> verifies bipartite claiming assigns `(CRTC 0 -> P1, CRTC 1 -> P0)` with zero starvation, only one claims the single cursor plane, and CRTC 1's `in_use.planes` does NOT include CRTC 0's primary, cursor, or CRTC-0-attached overlay plane.
  - `hotplug_excludes_planes_already_claimed_by_existing_outputs`: passes CRTC 0's primary + cursor in `claimed_planes` and verifies a newly connected connector picks another CRTC with a free primary plane instead of a CRTC whose only primary plane is in `claimed_planes`.

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bins`
- `cargo test --bin tema -- drm::`

**Commit:** `Claim primary and cursor planes globally across CRTCs and scope plane detachment to owning CRTC`

---

## Phase M5a-P3: Cursor Plane `HOTSPOT_X`/`HOTSPOT_Y` & `SIZE_HINTS` (`8-#8`, `8-#12`, D6)

**Goal:** Program `HOTSPOT_X`/`HOTSPOT_Y` properties on cursor atomic commits (fixing virtualized KMS drivers per **D6**), gate async flips on hotspot changes, and honor cursor plane `SIZE_HINTS` when sizing cursor buffers.

**Edit:**
- `src/drm.rs`

**Contracts:**
1. **Plane properties (`src/drm.rs:2501-2514, 6520-6546`):**
   - Add to `Plane`:
     ```rust
     pub hotspot_x: Option<control::property::Handle>,
     pub hotspot_y: Option<control::property::Handle>,
     pub size_hints: Vec<(u32, u32)>,
     ```
   - Add pure parser `parse_plane_size_hints(blob: &[u8]) -> Vec<(u32, u32)>`:
     - Parses 4-byte native-endian chunks (`u16::from_ne_bytes([c[0], c[1]])`, `u16::from_ne_bytes([c[2], c[3]])`), filtering to `w > 0 && h > 0`, returning `Vec<(u32, u32)>`.
   - In `Drm::make_plane`:
     - Read `hotspot_x: props.get("HOTSPOT_X").map(|(_, info)| info.handle())` and `hotspot_y: props.get("HOTSPOT_Y").map(|(_, info)| info.handle())`.
     - If `props.get("SIZE_HINTS")` has `blob_id != 0`, call `drm.get_property_blob(blob_id)` (non-fatal on `Err`, logging debug/warn) and parse with `parse_plane_size_hints`.
2. **Per-output cursor plane size selection (`SIZE_HINTS`):**
   - Extract `Drm::min_cursor_plane_size(&self) -> u32` (`if self.driver.name == "virtio_gpu" { 32 } else { 1 }`) and have `Drm::fixed_cursor_plane_size(&self)` call it.
   - Pure helper `select_cursor_plane_size(size_hints: &[(u32, u32)], driver_fallback: (u32, u32), min_size: u32) -> (u32, u32)`:
     ```rust
     /// Pick a cursor plane size from `SIZE_HINTS`, respecting `min_size` and preserving HiDPI
     /// cursor headroom up to `driver_fallback` (e.g. 256×256 on AMD/Intel) when hinted.
     ///
     /// Rules:
     /// 1. Filter hints to `w >= min_size && h >= min_size`.
     /// 2. If none qualify, fall back to `(driver_fallback.0.max(min_size), driver_fallback.1.max(min_size))`.
     /// 3. Among qualifying hints, prefer the largest hint that fits within `driver_fallback`
     ///    (key `(u64::from(w) * u64::from(h), w, h)`), else the smallest qualifying hint by
     ///    `(u64::from(w) * u64::from(h), w, h)`.
     fn select_cursor_plane_size(
         size_hints: &[(u32, u32)],
         driver_fallback: (u32, u32),
         min_size: u32,
     ) -> (u32, u32)
     ```
     Notice this both honors `SIZE_HINTS` (e.g. picking a driver's exact hinted size instead of assuming `driver_fallback` works) AND preserves HiDPI cursor support (`256×256` when `driver_fallback == (256, 256)` and `size_hints == [(64, 64), (128, 128), (256, 256)]`, never regressing 96px/128px HiDPI cursors to software!) AND never violates `min_size` (e.g. `virtio_gpu`'s 32px floor)!
   - Add `Drm::cursor_plane_size_for_crtc(&self, drm_crtc_id: u32) -> (u32, u32)` reading `output.in_use.cursor_plane().map(|p| p.size_hints.as_slice()).unwrap_or(&[])` and calling `select_cursor_plane_size(hints, self.fixed_cursor_plane_size(), self.min_cursor_plane_size())`.
   - Use `cursor_plane_size_for_crtc(drm_crtc_id)` in:
     - `collect_cursor_plane_candidate`: BOTH `drm.rs:4302-4303` (`request.pixel_width > fb_w || request.pixel_height > fb_h`) AND `drm.rs:4336` (log),
     - `append_cursor_plane_changes` (`drm.rs:4395`),
     - `initialize_cursor_plane_slots` (`drm.rs:5397`),
     - `upload_cursor_plane_slot` (`drm.rs:5464`), and
     - `allocate_cursor_plane_buffer(&mut self, plane_format: &PlaneFormat, fb_size: (u32, u32))` (`drm.rs:5574`, keeping `plane_format`!).
3. **Hotspot plumbing (`CursorPlaneCandidate`, `CommittedCursor`, `append_cursor_plane_changes`):**
   - In `build_surface_cursor_plane_request` (`src/drm.rs:11056-11075`): compute `extra_x` and `extra_y` first, then set `let pixel_hotspot_x = scale.scale_length(cursor.hotspot_x).saturating_sub(scale.scale_edge(extra_x));` and `let pixel_hotspot_y = scale.scale_length(cursor.hotspot_y).saturating_sub(scale.scale_edge(extra_y));`, and **remove** `+ scale.scale_edge(extra_x)` / `+ scale.scale_edge(extra_y)` from `plane_x` / `plane_y` (so `plane_x = scale.scale_coord(pointer_x - f64::from(output_origin.0)) - pixel_hotspot_x` and `plane_x + pixel_hotspot_x == pointer_px` holds with zero double-counting!).
   - Add `hotspot_x: i32, hotspot_y: i32` to `CursorPlaneCandidate` (`drm.rs:1080`) and populate from `request.pixel_hotspot_x`, `request.pixel_hotspot_y` in `collect_cursor_plane_candidate` (`drm.rs:4379`).
   - Add `hotspot_x: i32, hotspot_y: i32` to `CommittedCursor` (`drm.rs:1470`) and update `recorded_cursor` + existing tests (`16030`, `16171`).
   - Extract testable pure helper `append_cursor_hotspot_properties(changes: &mut TaggedAtomicModeReq, plane: &Plane, hotspot: Option<(i32, i32)>)`:
     - Let `(hx, hy) = hotspot.unwrap_or((0, 0));`.
     - If `let Some(prop) = plane.hotspot_x`, `changes.add_property(plane.handle, prop, control::property::Value::SignedRange(i64::from(hx)))`.
     - If `let Some(prop) = plane.hotspot_y`, `changes.add_property(plane.handle, prop, control::property::Value::SignedRange(i64::from(hy)))`.
   - Call `append_cursor_hotspot_properties(changes, plane, cursor.map(|c| (c.hotspot_x, c.hotspot_y)))` inside `Drm::append_cursor_plane_changes` (`drm.rs:4382-4482`).

**Steps:**
1. Add `hotspot_x`, `hotspot_y`, `size_hints` to `Plane` and parse them in `make_plane` (updating `test_primary_plane` literal).
2. Extract `min_cursor_plane_size`, add `parse_plane_size_hints`, `select_cursor_plane_size`, and `Drm::cursor_plane_size_for_crtc`, and plumb per-output cursor size through `collect_cursor_plane_candidate` (`4302-4303` and `4336`), `append_cursor_plane_changes`, `initialize_cursor_plane_slots`, `upload_cursor_plane_slot`, and `allocate_cursor_plane_buffer(&mut self, plane_format: &PlaneFormat, fb_size: (u32, u32))`.
3. Add `hotspot_x`/`hotspot_y` to `CursorPlaneCandidate` and `CommittedCursor`, adjust surface hotspot for `extra_x`/`extra_y`, and add + call `append_cursor_hotspot_properties` in `append_cursor_plane_changes`.

**Tests:**
- `src/drm.rs`:
  - `parse_plane_size_hints_decodes_pairs_and_skips_zeros`: tests valid multi-entry blob, zero-sized entries skipped, trailing odd bytes ignored.
  - `select_cursor_plane_size_respects_hints_min_size_and_hidpi_headroom`: tests empty hints -> fallback, `[(64, 64), (128, 128), (256, 256)]` with fallback `(256, 256)` -> `(256, 256)`, `[(32, 32), (64, 64)]` with fallback `(256, 256)` -> `(64, 64)`, `[(16, 16)]` with `min_size = 32` -> fallback `(64, 64)` (never violates `min_size`), and `[(128, 128), (256, 256)]` with fallback `(64, 64)` -> `(128, 128)` (smallest qualifying hint).
  - `append_cursor_hotspot_properties_writes_signed_hotspot_and_zero_when_hidden`: inspects `TaggedAtomicModeReq` for both `Some((12, 18))` and `None` (verifying `0, 0`).
  - `committed_cursor_hotspot_change_blocks_async_flip`: verifies changing `hotspot_x` or `hotspot_y` causes `async_flip_block_reason` to block async flip so the hotspot update commits synchronously.

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bins`
- `cargo test --bin tema -- drm::`

**Commit:** `Program cursor HOTSPOT_X/HOTSPOT_Y properties and honor cursor plane SIZE_HINTS`

---

## Phase M5a-P4: Mode Filtering, `non-desktop`, `panel orientation`, & VRR/`max bpc` Lifecycle (`8-#9`, `8-#12`, D11)

**Goal:** Filter interlaced/doublescan modes, skip `non-desktop` connectors, read/log `panel orientation` (per **D11**), normalize `VRR_ENABLED` and `max bpc` on startup, and reset them cleanly on exit and best-effort on pause.

**Edit:**
- `src/state.rs`
- `src/drm.rs`

**Contracts:**
1. **Interlaced / doublescan mode filtering (`8-#9`, `src/state.rs:176-190`, `src/drm.rs:6588-6629`):**
   - Add pure helper `pub(crate) fn drm_mode_is_supported(mode: &drm::control::Mode) -> bool` directly above `OutputMode::from_drm_mode` in `src/state.rs` (and import `crate::state::drm_mode_is_supported` in `src/drm.rs`):
     - Rejects `mode.flags().contains(drm::control::ModeFlags::INTERLACE)`, `mode.flags().contains(drm::control::ModeFlags::DBLSCAN)`, or `mode.vscan() > 1`.
   - In `OutputMode::from_drm_mode(mode)` (`src/state.rs:176`): return `None` if `!drm_mode_is_supported(mode)`.
   - Extract pure helper `filter_supported_connector_modes(modes: &[drm::control::Mode]) -> (Vec<drm::control::Mode>, Option<drm::control::Mode>)` in `src/drm.rs`: filters `modes` through `drm_mode_is_supported`, picks preferred mode (`ModeTypeFlags::PREFERRED` among supported modes, else first supported mode), and call it from `Drm::make_connector` (`src/drm.rs:6588-6629`).
2. **`non-desktop` & `panel orientation` (`8-#12`, D11, `src/drm.rs:2603-2628, 6275, 6549-6659`):**
   - Add `pub non_desktop: bool` and `pub panel_orientation: Option<String>` to `Connector` (update `test_connector`).
   - Extract pure helper `decode_enum_property_name(value: u64, info: &control::property::Info) -> Option<String>` (decoding the matching `ValueType::Enum` entry name string cleanly).
   - In `Drm::make_connector`:
     - Read `non_desktop = props.get("non-desktop").is_some_and(|(v, _)| *v != 0)`.
     - Read `panel_orientation = props.get("panel orientation").and_then(|(v, info)| decode_enum_property_name(*v, info))`; if `panel_orientation.as_deref().is_some_and(|o| o != "Normal")`, log `log::warn!("Connector {} reports panel orientation '{}' (rotated output rendering not yet supported)", interface_name, orientation)`.
   - In `Drm::find_valid_connectors`: skip connectors where `connector.non_desktop` is `true` (logging `log::info!("Skipping non-desktop connector {}", connector.interface_name)` for each skipped connector).
3. **Startup, exit, and pause `VRR_ENABLED` & `max bpc` lifecycle (`8-#12`, `src/drm.rs`):**
   - **Startup normalization:**
     - In `Drm::make_crtc` (`src/drm.rs:6409-6413`): initialize `vrr_enabled: false` (never inheriting a previous master's `VRR_ENABLED = true`; `committed_vrr_enabled` starts `None`, so the first live commit in `submit_render_buffer` explicitly programs `VRR_ENABLED = false` unless enabled by config).
     - In `scanout_max_bpc(in_use: &ConnectorInUse, fourcc: DrmFourcc) -> Option<ScanoutMaxBpc>` (`src/drm.rs:5772-5786`):
       ```rust
       fn scanout_max_bpc(in_use: &ConnectorInUse, fourcc: DrmFourcc) -> Option<ScanoutMaxBpc> {
           let bits = match fourcc {
               DrmFourcc::Xrgb2101010 | DrmFourcc::Xbgr2101010 => 10,
               DrmFourcc::Xrgb8888 => 8,
               _ => return None,
           };
           let range = in_use.connector.max_bpc?;
           range.includes(bits).then_some(ScanoutMaxBpc {
               connector: in_use.connector.handler,
               property: range.handle,
               bits,
           })
       }
       ```
     - In `Drm::program_scanout_buffers` (`src/drm.rs:6011-6111`, which runs `ALLOW_MODESET | TEST_ONLY`): also include `VRR_ENABLED = control::property::Value::Boolean(false)` when `in_use.crtc.vrr_enabled_prop` is `Some` so the `TEST_ONLY` probe validates the normalized VRR state alongside `max bpc` (live programming of both happens on the first rendered frame in `submit_render_buffer` at `4876-4885, 4955`).
   - **Exit & output-disable reset (`output_disable_request`, `deactivate_output_crtc`, `src/drm.rs:2430-2456, 3584-3619`):**
     - In `output_disable_request(in_use: &ConnectorInUse) -> TaggedAtomicModeReq` (committed with `ALLOW_MODESET`):
       - If `let Some(prop) = in_use.crtc.vrr_enabled_prop`, write `control::property::Value::Boolean(false)`.
       - If `let Some(max_bpc) = in_use.connector.max_bpc` and `max_bpc.min <= max_bpc.max`, write `control::property::Value::UnsignedRange(8u64.clamp(max_bpc.min, max_bpc.max))`.
     - In `Drm::deactivate_output_crtc` (`src/drm.rs:3596-3608`): also clear `output.committed_vrr_enabled = None;` so cached VRR state cannot go stale across disable/re-enable.
   - **Pause best-effort reset (`src/drm.rs:9513` `quiesce_backend`):**
     - Extract testable pure helper `output_pause_vrr_reset_request(in_use: &ConnectorInUse) -> Option<TaggedAtomicModeReq>`: returns `None` if `in_use.crtc.vrr_enabled_prop.is_none()`, else returns a `TaggedAtomicModeReq` setting `VRR_ENABLED = control::property::Value::Boolean(false)` on `in_use.crtc.handle` (VRR-only non-modeset on pause; `max bpc` requires `ALLOW_MODESET` and is reset on exit in `output_disable_request`).
     - Add `Drm::best_effort_reset_outputs_for_pause(&mut self)`:
       - For each `output` in `self.outputs.values_mut()`:
         - Always clear `output.committed_vrr_enabled = None;`.
         - If `output.unplugged || output.layout_disabled || !output.crtc_powered`, continue (skip inactive outputs).
         - If `let Some(req) = output_pause_vrr_reset_request(&output.in_use)`:
           - Call `self.fd.atomic_commit_tagged(control::AtomicCommitFlags::NONBLOCK, req, 0)` (disjoint `&self.fd` borrow, non-blocking so an in-flight flip never stalls `DevicePauseQuiesced`!).
           - On `Err(err)`: log at `log::debug!` (specifically ignoring `libc::EACCES`, `libc::EBUSY`, or any other error without failing or blocking `DevicePauseQuiesced`).
     - In `quiesce_backend` (`src/drm.rs:9513`): call `if let Some(drm) = state.drm.try_get_mut(drm_id) { drm.best_effort_reset_outputs_for_pause(); }` (using `try_get_mut` so unit tests without a real `Drm` backend never panic).

**Steps:**
1. Add `drm_mode_is_supported` and reject `INTERLACE` / `DBLSCAN` / `vscan > 1` in `OutputMode::from_drm_mode` (`src/state.rs`), and add `filter_supported_connector_modes` in `src/drm.rs` (called from `make_connector`).
2. Add `non_desktop` and `panel_orientation` to `Connector` (plus `decode_enum_property_name`), skip `non_desktop` in `find_valid_connectors`, and warn on non-`Normal` `panel_orientation` in `make_connector`.
3. Normalize `Crtc::vrr_enabled = false`, extend `scanout_max_bpc` to 8-bit, add `VRR_ENABLED = false` to `program_scanout_buffers`, reset `VRR_ENABLED` + `max bpc` in `output_disable_request`, clear `committed_vrr_enabled` in `deactivate_output_crtc`, and add `output_pause_vrr_reset_request` + `best_effort_reset_outputs_for_pause` in `quiesce_backend`.

**Tests:**
- `src/state.rs`:
  - `from_drm_mode_rejects_interlaced_doublescan_and_vscan`: constructs synthetic `drm::control::Mode` values using the repo's `unsafe { std::mem::transmute::<_, drm::control::Mode>(raw) }` pattern (`src/drm.rs:17669-17675`, with valid non-zero `clock`, `hdisplay`, `vdisplay`, `htotal`, `vtotal`) for `INTERLACE`, `DBLSCAN`, `vscan = 2`, and a normal progressive mode, asserting only the progressive mode returns `Some`.
- `src/drm.rs`:
  - `filter_supported_connector_modes_skips_interlaced_preferred_and_picks_progressive`: builds an interlaced `PREFERRED` mode followed by a progressive mode and asserts only the progressive mode is kept and selected as `preferred_mode`.
  - `non_desktop_connector_is_skipped_by_find_valid_connectors`: marks a connected connector `non_desktop = true` and asserts `find_valid_connectors` skips it.
  - `scanout_max_bpc_normalizes_eight_bit_and_ten_bit`: verifies `Xrgb8888` selects `bits == 8` and `Xrgb2101010` selects `bits == 10` when in range (and `None` when out of range).
  - `output_disable_request_resets_vrr_and_max_bpc`: inspects the `TaggedAtomicModeReq` built by `output_disable_request` and verifies `VRR_ENABLED = false` and `max bpc = 8.clamp(min, max)` are present.
  - `output_pause_vrr_reset_request_emits_vrr_false_only_when_prop_present`: verifies `Some` request containing `VRR_ENABLED = false` when `vrr_enabled_prop` is `Some`, and `None` when absent.
- `src/udev.rs`: existing `pause_confirms_once_per_request_and_resume_keeps_the_latest_fd` and `session_pause_disarms_every_output` stay green.
- Full suite after M5a-P4: `cargo test`.

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bins`
- `cargo test --bin tema -- drm:: state::tests udev::tests`
- Full suite: `cargo test`

**Commit:** `Filter unsupported modes and non-desktop connectors, log panel orientation, and normalize VRR/max bpc lifecycle`
