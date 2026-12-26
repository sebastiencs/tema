# M5: Logical Output Mirroring / Cloning Plan

Add logical output mirroring (`mirror "<source-output>"` in KDL and `temactl mirror-output` / `unmirror-output` via `tema-ipc`), rejecting self-mirrors, cycles, and chains, excluding mirror outputs from workspaces and pointer layout transitions, inhibiting direct scanout/overlays on mirrored sources, and blitting/letterboxing the source output's rendered framebuffer + mapped cursor onto the mirror output (same-GPU, cross-GPU, and virtual mirrors) with session-lock safety and automatic source disconnect/reconnect handling.

## Prerequisites

- Design doc: `docs/designs/COMPOSITOR_PARITY_DESIGN.md` (M5, D5).
- M4b merged on `parity-m1-m8` (`ae247bc`).
- No new Cargo dependencies.

## Read first

- `src/config.rs` (lines 165–225, 918–935, 1065–1085, 1500–1535, 1670–1690, 1810–1875, 2165–2230, 2240–2305, 3330–3350)
- `src/kdl_config.rs` (lines 1550–1650)
- `crates/tema-ipc/src/lib.rs` (lines 25–100, 365–390)
- `src/ipc/connection.rs` (lines 280–325, 374–475), `src/ipc/snapshot.rs` (lines 295–330)
- `src/bin/temactl.rs` (lines 55–85, 150–195, 385–425, 580–615, 1310–1335)
- `src/state.rs` (lines 345–410, 475–545, 935–965, 5885–6015, 6410–6430)
- `src/output_management.rs` (lines 415–440)
- `src/drm.rs` (lines 1795–1805, 5475–5515, 7475–7490, 8515–8535, 9035–9145, 10045–10140, 11100–11200, 11665–11715)
- `src/drm/output_pipeline.rs` (lines 25–65, 265–300, 530–595)
- `src/virtual_output.rs` (lines 110–240)
- `src/capture_dmabuf.rs` (lines 540–590 — `TextureElement` & cursor blit template)

## What it is, and what it is not

**What works when done:**
- `output "<name>" { mirror "<source>"; }` and `virtual-output "<name>" { mirror "<source>"; }` in KDL configure logical mirrors, validating no empty source, no self-mirror (`A -> A`), no cycle (`A -> B -> A`), and no chain (`A -> B -> C`).
- `temactl mirror-output <output> <source>` and `temactl unmirror-output <output>` (plus `temactl mirror-output <output> --off`) configure/clear mirrors at runtime via `Request::SetOutputMirror { output, source }`; `proto::Output` exposes `mirror_of: Option<String>` and `temactl outputs` displays it.
- Mirror outputs (`output.mirror_of.is_some()`) are excluded from `OutputLayout::from_outputs` (so they own no workspaces, host no windows, and are excluded from pointer clamping, focus, picking, layer surfaces, tiling, and EIS), while still being manageable via `zwlr-output-manager-v1` (mode/scale/enable/disable) and capturable via `ext-image-copy-capture-v1` / `wlr-screencopy-v1`.
- Enabling mirroring at runtime evacuates any workspaces on the target output cleanly; disabling mirroring restores a workspace group on the output.
- Sources with active mirrors inhibit direct scanout (and overlay plane offload once M6b merges).
- On every completed flip of `<source>`, active mirrors redraw by blitting `<source>`'s `displayed_buffer` (same-GPU via `render_buffer_capture_source` or cross-GPU via `renderer.import_dmabuf`) with aspect-preserving letterboxing/pillarboxing onto black, plus the source's cursor mapped through the same scale + letterbox offset via software cursor pass.
- Session lock: mirrors only blit frames where `last_presented_protected` matches `state.session_lock.blank().is_some()` (otherwise clearing to black) and omit the desktop cursor overlay while locked, guaranteeing zero stale pre-lock frames.
- Source disconnect/reconnect: mirrors store `mirror_of: Option<String>` by name, immediately clear to black when the source disconnects/disables, and automatically resume blitting when the source returns.

**Out of scope:**
- Hardware KMS CRTC cloning.
- Chained mirrors (`A -> B -> C`) or arbitrary mirror graphs.
- Mirroring a virtual output *as source* when 0 GPUs exist (virtual outputs as mirror *targets* work fully; if a virtual output is specified as source on a GPU-backed system, we clear to black unless a persistent offscreen source texture is available, or render the virtual source's scene into an offscreen target — Phase 3 documents the exact behavior).

## Decisions this plan relies on

| ID | Summary |
|---|---|
| D5 | Logical output mirroring via framebuffer blit/scale (direct non-chained mirrors only, aspect-preserving letterbox/pillarbox, software cursor pass). |
| Name-Based Mirror Link | `Output.mirror_of: Option<String>` stores the source's output name so disconnect/reconnect works automatically without dangling `OutputId`s. |

## Versions

No new dependencies.

## Phase dependency graph

```
Phase 1 (KDL mirror config + validation + tema-ipc + temactl + Output.mirror_of field)
   └──► Phase 2 (Layout/workspace/pointer exclusion + set_output_mirror + IPC wiring + disconnect/reconnect)
           └──► Phase 3 (Mirror blit/letterbox/cursor rendering + direct-scanout inhibition + flip trigger + session-lock safety)
```

| Phase | Files touched |
|---|---|
| Phase 1 | `src/config.rs`, `src/kdl_config.rs`, `crates/tema-ipc/src/lib.rs`, `src/ipc/snapshot.rs`, `src/ipc/connection.rs`, `src/bin/temactl.rs`, `src/state.rs`, `src/test_support.rs`, `src/udev.rs`, `crates/tema-shell/src/bin/tema-settings.rs`, `crates/tema-shell/src/bin/tema-shell.rs`, `crates/tema-shell/src/ipc.rs`, `crates/tema-shell/src/ui/settings/mod.rs` |
| Phase 2 | `src/state.rs`, `src/output_management.rs`, `src/output_power.rs`, `src/ipc/connection.rs`, `src/config.rs` |
| Phase 3 | `src/indexmap.rs`, `src/drm.rs`, `src/drm/output_pipeline.rs`, `src/virtual_output.rs` |

---

## Phase 1: KDL `mirror` config + graph validation, `tema-ipc`, `temactl` & `Output.mirror_of`

**Goal:** Add `mirror "<source>"` KDL parsing and graph invariant validation, `Request::SetOutputMirror` & `proto::Output.mirror_of` in `tema-ipc`, `temactl mirror-output` / `unmirror-output` CLI commands, and the `mirror_of: Option<String>` field on `Output`.

**Edit:**
- `src/config.rs`
- `src/kdl_config.rs`
- `crates/tema-ipc/src/lib.rs`
- `src/ipc/snapshot.rs`
- `src/ipc/connection.rs`
- `src/bin/temactl.rs`
- `src/state.rs`
- `src/test_support.rs`
- `src/udev.rs`
- `crates/tema-shell/src/bin/tema-settings.rs`
- `crates/tema-shell/src/bin/tema-shell.rs`
- `crates/tema-shell/src/ipc.rs`
- `crates/tema-shell/src/ui/settings/mod.rs`

### Contracts

In `src/config.rs`:
- `OutputConfigFile`: add `pub(crate) mirrors: BTreeMap<String, String>`.
- `VirtualOutputConfigFile` & `VirtualOutputConfig`: add `pub mirror: Option<String>` (update `VirtualOutputConfig::eq` to include `self.mirror == other.mirror`).
- `RuntimeConfig`: add `output_mirrors: BTreeMap<String, String>` and `pub fn output_mirror(&self, output_name: &str) -> Option<&str>`.
- Validation helper `validate_output_mirrors(mirrors: &BTreeMap<String, String>) -> Result<(), String>`:
  - Reject empty target or source name.
  - Reject self-mirror (`target == source`).
  - Reject chains & cycles: if `mirrors.contains_key(source)` (meaning `source` is itself a mirror), return an error (which rejects both `A -> B -> A` cycles and `A -> B -> C` chains in one check!).

In `crates/tema-ipc/src/lib.rs`:
```rust
// In Request:
SetOutputMirror {
    output: String,
    #[serde(default)]
    source: Option<String>,
},

// In Output:
#[serde(default, skip_serializing_if = "Option::is_none")]
pub mirror_of: Option<String>,
```

In `src/state.rs`:
- Add `pub mirror_of: Option<String>` to `Output` (initialized to `None` in `Output::new`, `Output::new_virtual`, all test `Output` literals in `src/state.rs` `L8145–8418`, and `src/test_support.rs:178`).

In `src/bin/temactl.rs`:
- `temactl mirror-output <output> <source>` -> `Request::SetOutputMirror { output, source: Some(source) }`
- `temactl mirror-output <output> --off` and `temactl unmirror-output <output>` -> `Request::SetOutputMirror { output, source: None }`
- Display `mirror_of` in `temactl outputs` human formatting when `Some`.

### Steps

1. In `src/config.rs`, `src/kdl_config.rs`, and `src/udev.rs`:
   - Parse `"mirror"` in `parse_output` (`L1551–1608`) and `parse_virtual_output` (`L1610–1647`), initializing `mirror: None` in `VirtualOutputConfigFile` literals (`src/kdl_config.rs:434, 740`) and `VirtualOutputConfig` test literals (`src/kdl_config.rs:4264, 4272, 4280`, `src/udev.rs:2511–2518`).
   - Merge `virtual_output.mirror` into `output_mirrors` during `RuntimeConfig::compile` and `RuntimeConfig::compile_permissive` (erroring if both `output "<name>"` and `virtual-output "<name>"` define conflicting mirrors), validate via `validate_output_mirrors`, and initialize `output_mirrors: BTreeMap::new()` in `Default`.
2. In `crates/tema-ipc/src/lib.rs`, `src/ipc/snapshot.rs`, `src/ipc/connection.rs`, `src/bin/temactl.rs`, and `crates/tema-shell`:
   - Add `Request::SetOutputMirror` and `proto::Output.mirror_of` (populated from `output.mirror_of.clone()` in `src/ipc/snapshot.rs:302`; initialize `mirror_of: None` in test/struct literals at `crates/tema-ipc/src/lib.rs:620`, `src/bin/temactl.rs:1319`, `crates/tema-shell/src/bin/tema-settings.rs:2775, 2791`, `crates/tema-shell/src/bin/tema-shell.rs:17065`, `crates/tema-shell/src/ipc.rs:451`, `crates/tema-shell/src/ui/settings/mod.rs:1823, 1852, 3981`).
   - In `src/ipc/connection.rs`: add `"set_output_mirror"` to `request_error`, add `handle_line` arm (`"set_output_mirror needs a connection"`), and stub `answer` (`Reply::Error("output mirroring not wired yet".to_string())` until Phase 2).
   - Add `temactl` subcommands, usage text, and `outputs` formatting.
3. In `src/state.rs` & `src/test_support.rs`:
   - Add `pub mirror_of: Option<String>` to `Output`.

### Tests

1. `src/kdl_config.rs`: `parses_output_mirror_and_rejects_self_cycle_and_chain` (tests valid `output` and `virtual-output` mirrors, rejects `A -> A`, `A -> B -> A`, `A -> B -> C`).
2. `crates/tema-ipc/src/lib.rs`: JSON round-trip for `SetOutputMirror` (both `Some` and `None`) and `Output.mirror_of`.
3. `src/bin/temactl.rs`: CLI parse tests for `mirror-output <out> <src>`, `mirror-output <out> --off`, and `unmirror-output <out>`.

### Done when

```bash
cargo fmt -- --check && cargo test -p tema-ipc -- --test-threads=8 && cargo test --bin temactl -- --test-threads=8 && cargo test --bin tema kdl_config::tests::parses_output_mirror -- --test-threads=8 && cargo check --workspace --tests
```

**Commit:** `config,ipc: add output mirror KDL config, graph validation, IPC request, and temactl CLI`

---

## Phase 2: Layout/workspace/pointer exclusion, runtime `set_output_mirror` & IPC wiring

**Goal:** Exclude mirror outputs from `OutputLayout`, workspaces, and pointer transitions; implement runtime `State::set_output_mirror` with graph validation and workspace evacuation/restoration; handle source disconnect/reconnect; and wire `Request::SetOutputMirror` in `src/ipc/connection.rs`.

**Edit:**
- `src/state.rs`
- `src/output_management.rs`
- `src/output_power.rs`
- `src/ipc/connection.rs`
- `src/config.rs`

### Contracts

On `State` (`src/state.rs`):
```rust
pub fn output_mirror_source(&self, mirror_id: OutputId) -> Option<OutputId>
pub fn output_mirrors_of(&self, source_id: OutputId) -> Vec<OutputId>
pub fn output_has_active_mirrors(&self, source_id: OutputId) -> bool
pub fn set_output_mirror(
    &mut self,
    output_name: &str,
    source_name: Option<&str>,
    dispatcher: &mut Dispatcher,
) -> Result<(), String>
```

### Steps

1. In `src/state.rs`:
   - In `OutputLayout::from_outputs` (`L935–962`): skip outputs where `!output.enabled || output.mirror_of.is_some()`.
   - In `State::insert_output` (`L5889–5900`): if `output.mirror_of.is_none()`, populate it from `self.config.output_mirror(&output.name).map(str::to_string)`; only set `self.active_output.get_or_insert(output_id)` and call `self.create_workspace_group_for_output(output_id)` when `output.mirror_of.is_none()`.
   - In `State::detach_output` (`L5981–5987`), `State::fallback_output_id` (`L6413–6426`), and `State::layout_output_id_for_surface` (`L6433–6437`): filter `other.enabled && other.mirror_of.is_none()`.
   - In `State::remove_output` (`L5991–6008`): capture the removed output's name and collect all outputs whose `mirror_of.as_deref() == Some(removed_name)`; after removing, call `crate::drm::request_output(self, mirror_id, dispatcher)` for each so they immediately clear to black.
   - Implement `output_mirror_source` (resolves `mirror_of` by name to an `OutputId` that is `enabled && powered && mirror_of.is_none()`), `output_mirrors_of`, and `output_has_active_mirrors`.
   - Implement `set_output_mirror(output_name, source_name, dispatcher)`:
     - Look up target `output_id` by `output_name` (error if not found).
     - If `source_name == Some(src)`:
       - Reject empty `src` or `src == output_name` (self-mirror).
       - Reject if any existing output has `mirror_of.as_deref() == Some(output_name)` (would create a chain `X -> output -> src` or cycle).
       - Reject if `src` matches an existing output whose `mirror_of.is_some()` (would create a chain `output -> src -> Y`).
       - If target was not previously a mirror, call `self.detach_output_from_layout(output_id, dispatcher)` to evacuate its workspaces & lock surface, set `output.mirror_of = Some(src.to_string())`, call `crate::output_management::publish_layout_after_disable(self, dispatcher)`, force redraw on the resolved source output (`self.force_output_redraw(source_id)` + `crate::drm::request_output`), and request a frame on `output_id`.
       - If target was already a mirror, update `output.mirror_of = Some(src.to_string())`, force redraw on new source (if present), and request a frame on `output_id`.
     - If `source_name == None`:
       - If `output.mirror_of` was `Some(old_src)`: clear `output.mirror_of = None`; if `output.enabled`, call `self.create_workspace_group_for_output(output_id)`, `self.active_output.get_or_insert(output_id)`, mark workspaces dirty & publish layout, and request frames on `output_id` and `old_src` (if present).
2. In `src/output_management.rs`:
   - In `enable_in_layout` (`L416–435`): only call `state.create_workspace_group_for_output(output_id)` and `state.active_output.get_or_insert(output_id)` when `!state.outputs.try_get(output_id).is_some_and(|o| o.mirror_of.is_some())`.
   - In `disable_in_layout` (`L393–413`): after disabling `output_id`, notify all outputs in `state.output_mirrors_of(output_id)` via `crate::drm::request_output(state, mirror_id, dispatcher)` so they immediately clear to black.
3. In `src/output_power.rs` (`set_output_power`, `L16–42`):
   - When powering off an output (`!on`), notify all outputs in `state.output_mirrors_of(output_id)` via `crate::drm::request_output(state, mirror_id, dispatcher)` so they immediately clear to black.
4. In `src/ipc/connection.rs`:
   - Wire `Request::SetOutputMirror { output, source }` in `IpcConnection::answer` to call `state.set_output_mirror(&output, source.as_deref(), dispatcher)`, dispatch `IpcServerAction::Refresh` on `Ok(())`, and reply `Reply::Ok(Response::Done)` or `Reply::Error(msg)`.
5. In `src/config.rs` (`apply_output_settings(state: &mut State, dispatcher: &mut Dispatcher)`, `L3333–3345`):
   - Reconcile live outputs' `mirror_of` against `state.config.output_mirror(&name)`: first unmirror outputs whose configured mirror was removed (so chains/swaps don't transiently conflict), then apply newly configured/changed mirrors via `state.set_output_mirror(&name, desired.as_deref(), dispatcher)` (logging `log::warn!` on any error).

### Tests

1. `src/state.rs`: `mirror_output_excluded_from_layout_workspaces_and_pointer_clamping`
2. `src/state.rs`: `set_output_mirror_evacuates_and_restores_workspaces_and_rejects_cycles_and_chains`
3. `src/ipc/connection.rs`: `set_output_mirror_ipc_request_enables_disables_and_reports_errors`

### Done when

```bash
cargo fmt -- --check && cargo test --bin tema state::tests:: -- --test-threads=8 && cargo test --bin tema ipc::connection -- --test-threads=8 && cargo test --bin tema output_management -- --test-threads=8
```

**Commit:** `state,ipc: implement mirror layout exclusion, set_output_mirror, and IPC wiring`

---

## Phase 3: Mirror blit/letterbox/cursor rendering, direct-scanout inhibition & session-lock safety

**Goal:** Inhibit direct scanout on mirrored sources, trigger mirror redraws on source flip completion, and implement aspect-preserving framebuffer blitting + mapped software cursor rendering (same-GPU, cross-GPU, and virtual mirror targets) with session-lock safety.

**Edit:**
- `src/indexmap.rs`
- `src/drm.rs`
- `src/drm/output_pipeline.rs`
- `src/virtual_output.rs`

### Contracts

In `src/indexmap.rs`:
- Widen `IndexMap::get_disjoint_mut` (`L178`) to `pub(crate)` so cross-GPU mirror rendering can borrow `src_drm` and `mirror_drm` from `state.drm` simultaneously with zero FD duplication.

In `src/drm/output_pipeline.rs`:
- Add `pub(super) fn displayed_buffer(&self) -> &RenderBuffer` and `pub(super) fn displayed_buffer_mut(&mut self) -> &mut RenderBuffer` on `OutputPipeline`.
- Track `last_presented_protected: Option<bool>` on `OutputPipelineCore` (updated from `submission.protected` in `finish_page_flip` for `SubmittedFrame::Composited`, cleared to `None` in `DirectScanout`, `clear_external_scanout_fbs`, `quiesce`, and `restore_buffers_state` at `L311`) and expose `pub(super) fn last_presented_protected(&self) -> Option<bool>` on `OutputPipeline`.

In `src/drm.rs`:
```rust
/// Aspect-preserving letterbox/pillarbox destination rectangle `(x, y, w, h)`
/// and uniform scale factor for fitting `(src_w, src_h)` into `(dst_w, dst_h)`.
pub(crate) fn compute_mirror_letterbox(
    src_w: i32,
    src_h: i32,
    dst_w: i32,
    dst_h: i32,
) -> (RectI, f64)
```

### Steps

1. In `src/indexmap.rs`: make `IndexMap::get_disjoint_mut` `pub(crate)`.
2. In `src/drm/output_pipeline.rs`:
   - Add `displayed_buffer`, `displayed_buffer_mut`, and `last_presented_protected` on `OutputPipeline` / `OutputPipelineCore` (set `self.last_presented_protected = Some(submission.protected)` in `finish_page_flip` for `SubmittedFrame::Composited`, and clear to `None` in `DirectScanout`, `clear_external_scanout_fbs`, `quiesce`, and `restore_buffers_state`).
3. In `src/drm.rs`:
   - **Direct scanout inhibition (`L9111–9114`):** In `DrmOutputModel::render_frame`, clear `direct_scanout = None; scanout_candidate = None;` when `crate::capture::output_capture_pending(state, self.output_id) || state.output_has_active_mirrors(self.output_id)`.
   - **Flip-complete mirror trigger (`L10048–10135`):** In `DrmOutputModel::handle_flip_complete`, after `finish_page_flip`, for each `mirror_id` in `state.output_mirrors_of(self.output_id)`, call `request_output(state, mirror_id, dispatcher)`.
   - **Pure `compute_mirror_letterbox(src_w, src_h, dst_w, dst_h) -> (RectI, f64)`:** computes `scale = (dst_w as f64 / src_w as f64).min(dst_h as f64 / src_h as f64)`, `fit_w = (src_w as f64 * scale).round().clamp(1.0, dst_w as f64) as i32`, `fit_h = (src_h as f64 * scale).round().clamp(1.0, dst_h as f64) as i32`, `x = (dst_w - fit_w) / 2`, `y = (dst_h - fit_h) / 2`.
   - **Mirror render path in `DrmOutputModel::render_frame` (`L9036`):**
     - If `state.outputs.try_get(self.output_id).is_some_and(|o| o.mirror_of.is_some())`, delegate to `self.render_mirror_frame(state, dispatcher, decision)` (which preserves the exact scheduler/pipeline lifecycle since `begin_render()` and `RenderAttemptOutcome::Started` have already been dispatched):
       1. Determine `protected = state.session_lock.blank().is_some()`, `source_id = state.output_mirror_source(self.output_id)`, and (if `!protected` and `source_id.is_some()`) pre-collect `cursor_overlay = capture_cursor_overlay(state, src_id)` before mutably borrowing `state.drm`.
       2. Bind context on `mirror_drm` (`drm.bind_context()`, cf. `L8738`).
       3. If `source_id` is `Some(src_id)` on `OutputBackend::Drm { drm_id: src_drm_id, crtc_id: src_crtc_id }`, check `src_pipeline.last_presented_protected() == Some(protected)` (session-lock safety: if source hasn't yet presented a matching lock/unlock frame, treat as blank!).
       4. Obtain source texture + `(src_w, src_h)`:
          - Same GPU (`src_drm_id == self.drm_id`): call `render_buffer_capture_source` on source's `displayed_buffer_mut()`.
          - Cross GPU (`src_drm_id != self.drm_id`): borrow `[Some(src_drm), Some(mirror_drm)] = state.drm.get_disjoint_mut([src_drm_id, self.drm_id])`, read `&DmaBuf` from `src_drm.output(src_crtc_id).pipeline.displayed_buffer().bo.dmabuf()`, and call `mirror_drm.renderer.import_dmabuf(dmabuf)`.
       5. Build `OutputFrameRecipe`:
          - If source texture is available: push `FrameElement::Texture` at `letterbox_rect` (`blend: false`, `alpha: u8::MAX`, `alpha_multiplier: u32::MAX`, `mask: TextureMask::None`). If `cursor_overlay` is `Some(cursor)`, orient via `crate::capture::oriented_cursor_pixels(&cursor)`, upload via `mirror_drm.renderer.import_shm(...)`, and push the cursor `TextureElement` at `(letterbox_rect.x + (place.x as f64 * scale).round() as i32, letterbox_rect.y + (place.y as f64 * scale).round() as i32, (place.width as f64 * scale).round().max(1.0) as i32, (place.height as f64 * scale).round().max(1.0) as i32)` (`blend: true`).
          - If source is absent, virtual-without-buffer, or lock-mismatched: empty `OutputFrameRecipe::default()` (clears to solid black).
       6. Render via `mirror_drm.render_output(drm_crtc_id, &recipe, &full_damage, false, Some([0.0, 0.0, 0.0, 1.0]), linear_blend)`:
          - On `Err(error)`: call `mark_render_failed()`, check `render_output_failure_decision(&error)` (`DeviceLostRemoveBackend` -> `self.handle_device_lost`), and call `discard_frame_for_timeline` -> `OutputSchedulerAction::FrameCompleted(NoPresent)` (matching the main render path).
       7. Service any pending output capture on `self.output_id` (`read_output_capture_copies` / `copy_output_capture_dmabufs` + `start_capture_fence_waiters`, `publish_screencopy`, `publish_ext_frames`, cf. `L10038–10040`).
       8. Submit via `kms_submit::submit_render_buffer` with `cursor_plane: None`:
          - On `Ok(registration)`: call `state.presentation.register_submission(...)` and dispatch `OutputSchedulerAction::PipelineBlocked { watchdog_deadline }` (matching `L9973–10012`).
          - On `Err(error)`: call `mark_render_failed()`, wait on `render_completion.in_fence_fd`, call `rollback_failed_modeset`, and call `discard_frame_for_timeline` -> `FrameCompleted(NoPresent)`.
   - **Virtual mirror capture support (`render_virtual_output_capture`, `L11132`):**
     - If `output_id` is a mirror (`output.mirror_of.is_some()`), prefer `src_drm_id` over `state.drm.iter().next()` when the mirror's source is a DRM output (reusing `render_buffer_capture_source` directly without cross-GPU import), build the same mirror blit `OutputFrameRecipe` (source `displayed_buffer` + letterbox + software cursor, or black if source absent/lock-mismatched), and render into `create_offscreen_target` + readback + `capture::apply_rendered_output`.
4. In `src/virtual_output.rs`:
   - On `VblankFired` (when valid), also notify any active mirrors via `for mirror_id in state.output_mirrors_of(self.output_id) { crate::drm::request_output(state, mirror_id, dispatcher); }`.

### Tests

1. `src/drm.rs`: `compute_mirror_letterbox_preserves_aspect_ratio_for_same_wider_and_taller_targets` (16:9->16:9, 16:9->4:3 letterbox, 4:3->16:9 pillarbox, 4K->1080p downscale).
2. `src/drm/output_pipeline.rs`: `output_pipeline_tracks_last_presented_protected_across_flips_and_quiesce`.

### Done when

```bash
cargo fmt -- --check && cargo test --bin tema drm:: -- --test-threads=8 && cargo test --bin tema virtual_output -- --test-threads=8 && cargo build --bin tema
```

**Commit:** `drm: implement logical output mirror blitting, letterboxing, cursor mapping, and lock safety`
