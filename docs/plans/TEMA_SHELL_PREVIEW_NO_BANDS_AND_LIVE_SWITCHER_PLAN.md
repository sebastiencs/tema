# `tema-shell` No-Bands Hybrid Previews & Live Window Switcher Plan

Eliminate letterbox bands (and the workspace-preview double border) in both `WorkspacePreviewView` and `WindowSwitcherView` using **Option 3 (hybrid true-aspect sizing + cover-crop fallback for extreme aspect ratios)**, and make `WindowSwitcherSurface` thumbnails **live** (~20 fps via zero-copy DMABUF ping-pong, matching workspace previews).

## Prerequisites

- Repo at `wip` (`9fdc8de` or later) with `crates/tema-shell` building and passing `cargo test -p tema-shell -- --test-threads=8`.
- No new crate dependencies required.

## Read First

- `crates/tema-shell/src/render/scene.rs` (`GlesRenderer::draw_texture`, `prog.u_uv_rect`)
- `crates/tema-shell/src/render/mod.rs` (re-exports)
- `crates/tema-shell/src/ui/preview.rs` (`card_thumb_width_logical`, `build_card_node`, `build_and_render`, `fit_aspect_rect`)
- `crates/tema-shell/src/ui/window_switcher.rs` (`strip_card_thumb_width`, `switcher_strip_logical_size`, `WindowSwitcherView::paint`, `fit_aspect_rect`)
- `crates/tema-shell/src/bin/tema-shell.rs` (`next_preview_capture_deadline`, `start_window_switcher_captures`, `ShellEvent::CaptureFrameReady`, `preview.capture_jobs` due-capture loop)

## What It Is, and What It Is Not

**What works when done:**
- **Zero letterbox bands** in both `WorkspacePreviewView` and `WindowSwitcherView`:
  - In `WorkspacePreviewView` and `WindowSwitcherView` (`Strip` style): normal tiled windows (`0.45:1` to `3.0:1`) get true-aspect thumbnail cards bounded inside `MAX_WIDTH × MAX_HEIGHT` (wide half-height terminals shrink in height instead of padding top/bottom; tall portrait terminals shrink in width instead of padding left/right).
  - Extreme slivers (`< 0.45:1` or `> 3.0:1`), transient resize mismatches, and fixed-16:9 `Carousel` cards cover-fill cleanly via `draw_texture_uv` + `cover_uv_rect` (top-anchored on vertical crop so terminal prompts/titlebars remain visible; horizontally centered on horizontal crop).
  - Workspace previews no longer render a double border (no outer box around an inner letterboxed rect).
- **Live window switcher thumbnails:** DMABUF captures in `WindowSwitcherSurface` stay alive and refresh at `LIVE_PREVIEW_REFRESH_INTERVAL` (`50 ms`, ~20 fps) while Alt+Tab is open, cancelling jobs for off-screen cards when scrolling and cleaning up all jobs when the switcher closes.

**Out of scope:**
- Changing `Dock` switcher style (icons only, no window thumbnails).
- Adding live refresh to SHM-only software fallback captures (matches workspace previews, which keep SHM one-shot to avoid CPU readback churn).

## Decisions This Plan Relies On

| ID | Summary |
|---|---|
| D1 | **Hybrid sizing (Option 3):** True-aspect thumbnail cards for aspect ratios in `[0.45, 3.0]` bounded by `MAX_WIDTH × MAX_HEIGHT`, with `cover_uv_rect` cover-fill for ratios outside that range or transient size mismatches. Applied to both workspace previews and window switcher. |
| D2 | **Cover-crop anchor:** Vertical crop anchors to top (`v0 = 0.0`) so terminal prompts and window headers stay visible; horizontal crop centers (`u0 = (1.0 - vis_u) * 0.5`). |
| D3 | **Live switcher previews:** Reuse `CaptureJob` DMABUF ping-pong and `LIVE_PREVIEW_REFRESH_INTERVAL` (`50 ms`) in `WindowSwitcherSurface`, identical to `PreviewSurface`. |

## Versions

No new dependencies.

## Dependency Graph

```text
Phase 1 (render/scene.rs + render/mod.rs) ──▶ Phase 2 (ui/preview.rs + ui/window_switcher.rs)

Phase 3 (bin/tema-shell.rs)                   [independent; parallel with Phases 1 & 2]
```

| Phase | Files touched | Can run in parallel with |
|---|---|---|
| Phase 1 | `crates/tema-shell/src/render/scene.rs`, `crates/tema-shell/src/render/mod.rs` | Phase 3 |
| Phase 2 | `crates/tema-shell/src/ui/preview.rs`, `crates/tema-shell/src/ui/window_switcher.rs` | Phase 3 |
| Phase 3 | `crates/tema-shell/src/bin/tema-shell.rs` | Phase 1, Phase 2 |

---

## Phase 1 — `GlesRenderer::draw_texture_uv` and `cover_uv_rect`

**Goal:** Add `cover_uv_rect` and `GlesRenderer::draw_texture_uv` using the existing `u_uv_rect` shader uniform, re-exported from `render`.

**Edit:**
- `crates/tema-shell/src/render/scene.rs`
- `crates/tema-shell/src/render/mod.rs`

### Contracts

In `crates/tema-shell/src/render/scene.rs`:

```rust
/// Compute `[u0, v0, uw, vh]` (origin + extent, matching `TEXTURED_VERT_SHADER`'s
/// `v_uv = u_uv_rect.xy + a_pos * u_uv_rect.zw`) UV coordinates to cover-fill `target`
/// with a `tex_w × tex_h` texture without distortion or letterboxing.
///
/// - When the texture is taller than `target` (vertical crop), anchors to the top (`v0 = 0.0`)
///   so window headers and terminal prompts stay visible.
/// - When the texture is wider than `target` (horizontal crop), centers horizontally.
/// - Returns `[0.0, 0.0, 1.0, 1.0]` when dimensions are invalid or aspect ratios match.
pub fn cover_uv_rect(target: RectF, tex_w: u32, tex_h: u32) -> [f32; 4] {
    if target.width <= 0.0 || target.height <= 0.0 || tex_w == 0 || tex_h == 0 {
        return [0.0, 0.0, 1.0, 1.0];
    }
    let target_ar = target.width / target.height;
    let tex_ar = tex_w as f32 / tex_h as f32;
    if !target_ar.is_finite() || !tex_ar.is_finite() || (target_ar - tex_ar).abs() < 1e-3 {
        return [0.0, 0.0, 1.0, 1.0];
    }
    if tex_ar > target_ar {
        // Texture is wider than target: crop left & right symmetrically.
        let vis_u = (target_ar / tex_ar).clamp(0.0, 1.0);
        let u0 = (1.0 - vis_u) * 0.5;
        [u0, 0.0, vis_u, 1.0]
    } else {
        // Texture is taller than target: anchor top so titlebar/prompt stays visible.
        let vis_v = (tex_ar / target_ar).clamp(0.0, 1.0);
        [0.0, 0.0, 1.0, vis_v]
    }
}
```

On `GlesRenderer`:
```rust
pub fn draw_texture(&mut self, rect: RectF, radius: f32, tex: &GlesTexture, tint: Rgba) {
    self.draw_texture_uv(rect, radius, tex, [0.0, 0.0, 1.0, 1.0], tint);
}

/// Draw `tex` inside `rect` sampling UV origin+extent `uv_rect = [u0, v0, uw, vh]`.
pub fn draw_texture_uv(
    &mut self,
    rect: RectF,
    radius: f32,
    tex: &GlesTexture,
    uv_rect: [f32; 4],
    tint: Rgba,
)
```
`draw_texture_uv` is identical to the existing `draw_texture` body except line `gl::Uniform4f(prog.u_uv_rect, uv_rect[0], uv_rect[1], uv_rect[2], uv_rect[3]);`.

In `crates/tema-shell/src/render/mod.rs`:
- Re-export `cover_uv_rect` in `pub use { scene::{ cover_uv_rect, ... }, ... };`.

### Tests

In `crates/tema-shell/src/render/scene.rs`:
- `cover_uv_rect_preserves_matching_aspect_centers_wide_and_top_anchors_tall` (tests exact match → `[0.0, 0.0, 1.0, 1.0]`, 2:1 texture in 1:1 box → `[0.25, 0.0, 0.5, 1.0]`, 1:2 texture in 1:1 box → `[0.0, 0.0, 1.0, 0.5]`, and zero/invalid dims → `[0.0, 0.0, 1.0, 1.0]`).

**Done when:** `cargo fmt -- --check && cargo test -p tema-shell cover_uv_rect -- --test-threads=8` passes with 0 warnings.

**Commit:** `tema-shell: add GlesRenderer::draw_texture_uv and cover_uv_rect`

---

## Phase 2 — Option 3 Hybrid Sizing in Workspace Previews & Window Switcher

**Goal:** Eliminate letterbox bands (and preview double-borders) in `WorkspacePreviewView` and `WindowSwitcherView` using hybrid true-aspect sizing (`[0.45, 3.0]`) + `draw_texture_uv` + `cover_uv_rect`.

**Edit:**
- `crates/tema-shell/src/ui/preview.rs`
- `crates/tema-shell/src/ui/window_switcher.rs`

### Steps

1. **Workspace Previews (`crates/tema-shell/src/ui/preview.rs`):**
   - Import `cover_uv_rect` in `use crate::render::{cover_uv_rect, GlesRenderer, ...};`.
   - Update constants:
     ```rust
     const THUMB_HEIGHT_LOGICAL: u32 = 200;
     const MIN_THUMB_HEIGHT_LOGICAL: u32 = 90;
     const MIN_THUMB_WIDTH_LOGICAL: u32 = 90;
     const MAX_THUMB_WIDTH_LOGICAL: u32 = 400;
     const MIN_CARD_ASPECT: f32 = 0.45;
     const MAX_CARD_ASPECT: f32 = 3.0;
     ```
   - Add `pub fn card_thumb_size_logical(aspect_ratio: Option<f32>, fallback_card_width: u32) -> (u32, u32)`:
     ```rust
     pub fn card_thumb_size_logical(aspect_ratio: Option<f32>, fallback_card_width: u32) -> (u32, u32) {
         match aspect_ratio {
             Some(r) if r.is_finite() && r > 0.1 => {
                 let ar = r.clamp(MIN_CARD_ASPECT, MAX_CARD_ASPECT);
                 let natural_w = (THUMB_HEIGHT_LOGICAL as f32) * ar;
                 if natural_w > MAX_THUMB_WIDTH_LOGICAL as f32 {
                     let w = MAX_THUMB_WIDTH_LOGICAL;
                     let h = ((w as f32) / ar)
                         .round()
                         .clamp(MIN_THUMB_HEIGHT_LOGICAL as f32, THUMB_HEIGHT_LOGICAL as f32)
                         as u32;
                     (w, h)
                 } else {
                     let w = natural_w
                         .round()
                         .clamp(MIN_THUMB_WIDTH_LOGICAL as f32, MAX_THUMB_WIDTH_LOGICAL as f32)
                         as u32;
                     (w, THUMB_HEIGHT_LOGICAL)
                 }
             }
             _ => {
                 let w = fallback_card_width
                     .saturating_sub(CARD_PAD_LOGICAL * 2)
                     .clamp(MIN_THUMB_WIDTH_LOGICAL, MAX_THUMB_WIDTH_LOGICAL)
                     .min(DEFAULT_THUMB_WIDTH_LOGICAL);
                 (w, THUMB_HEIGHT_LOGICAL)
             }
         }
     }
     ```
   - Keep `pub fn card_thumb_width_logical(aspect_ratio: Option<f32>, fallback_card_width: u32) -> u32 { card_thumb_size_logical(aspect_ratio, fallback_card_width).0 }`.
   - In `WorkspacePreviewView::layout` and `build_card_node`:
     - Compute `(tw_logical, th_logical) = card_thumb_size_logical(card.aspect_ratio, card_width)` per card.
     - Pass `slot_h = THUMB_HEIGHT_LOGICAL as f32 * s` AND `thumb_h = th_logical as f32 * s` into `build_card_node`.
     - Inside `build_card_node`, place `thumb_box` (`width: Dimension::percent(1.0)`, `height: Dimension::length(thumb_h)`, rounded fill + border + `hit_id: Some(thumb_sentinel_id)`) vertically centered (`justify_content: JustifyContent::CENTER`, `align_items: AlignItems::CENTER`) inside a **borderless, transparent** `thumb_slot` (`width: Dimension::percent(1.0)`, `height: Dimension::length(slot_h)`), followed by `footer_row`. This preserves `flex_shrink: 1.0` on narrow popups, keeps all card footers aligned along the bottom row, and lets the thumbnail border hug the exact window aspect ratio with zero bands and zero double border!
   - In `WorkspacePreviewView::build_and_render`:
     - Replace `fit_aspect_rect` + `draw_texture` with:
       ```rust
       let uv = cover_uv_rect(*rect, tex.width(), tex.height());
       renderer.draw_texture_uv(*rect, thumb_radius, tex, uv, tint);
       renderer.draw_rounded_rect(
           *rect,
           rounded_style(
               Rgba::new(0, 0, 0, 0),
               thumb_radius,
               thumb_border_w,
               thumb_border_color,
           ),
       );
       ```
     - Remove the now-unused `fit_aspect_rect` helper from `preview.rs`.

2. **Window Switcher (`crates/tema-shell/src/ui/window_switcher.rs`):**
   - Import `cover_uv_rect` in `use crate::render::{cover_uv_rect, ...};`.
   - Add constants:
     ```rust
     const MIN_SWITCHER_ASPECT: f32 = 0.45;
     const MAX_SWITCHER_ASPECT: f32 = 3.0;
     const STRIP_MIN_CARD_HEIGHT_LOGICAL: u32 = 90;
     ```
   - Add `fn strip_card_thumb_size(card: &SwitcherCardData, max_thumb_h: u32, fallback_w: u32) -> (u32, u32)`:
     ```rust
     fn strip_card_thumb_size(
         card: &SwitcherCardData,
         max_thumb_h: u32,
         fallback_w: u32,
     ) -> (u32, u32) {
         let min_w = ((max_thumb_h as f32 * MIN_SWITCHER_ASPECT).round() as u32).max(96);
         let max_w = ((max_thumb_h as f32 * 1.78).round() as u32).max(min_w);
         match card.aspect_ratio {
             Some(r) if r.is_finite() && r > 0.1 => {
                 let ar = r.clamp(MIN_SWITCHER_ASPECT, MAX_SWITCHER_ASPECT);
                 let natural_w = (max_thumb_h as f32) * ar;
                 if natural_w > max_w as f32 {
                     let h = ((max_w as f32) / ar)
                         .round()
                         .clamp(STRIP_MIN_CARD_HEIGHT_LOGICAL as f32, max_thumb_h as f32)
                         as u32;
                     (max_w, h)
                 } else {
                     let w = natural_w.round().clamp(min_w as f32, max_w as f32) as u32;
                     (w, max_thumb_h)
                 }
             }
             _ => {
                 let w = ((fallback_w as f32 * 1.35).round() as u32).clamp(min_w, max_w);
                 (w, max_thumb_h)
             }
         }
     }
     ```
   - Update `strip_card_thumb_width` to delegate to `strip_card_thumb_size(card, thumb_h, fallback_w).0`, and update `switcher_strip_logical_size` to use the same `min_w` formula (`((thumb_h as f32 * MIN_SWITCHER_ASPECT).round() as u32).max(96)`).
   - In `WindowSwitcherView::layout` for `SwitcherStyle::Strip`:
     - Compute `natural_sizes: Vec<(u32, u32)>` via `strip_card_thumb_size(card, thumb_h_logical, fallback_w)`.
     - Use `card_w_phys = card_w_logical as f32 * s * fit_scale` and `card_h_phys = card_h_logical as f32 * s * fit_scale` on each card node (`height: Dimension::length(card_h_phys)`), and set `min_size: Size { width: LengthPercentageAuto::auto(), height: LengthPercentageAuto::length(thumb_h_phys) }` on the `strip_row` container (which already has `align_items: AlignItems::CENTER`) so shorter wide cards center vertically in the strip row!
   - In `WindowSwitcherView::paint` (both `Strip` around line 995 and `Carousel` around line 1135):
     - Replace `fit_aspect_rect` + `draw_texture` with:
       ```rust
       let uv = cover_uv_rect(inner, tex.width(), tex.height());
       renderer.draw_texture_uv(inner, (card_radius - border_width).max(0.0), tex, uv, tint);
       ```
       (and `(thumb_radius - thumb_border_w).max(0.0)` in `Carousel`).
     - Remove the now-unused `fit_aspect_rect` helper from `window_switcher.rs`.

### Tests

- In `crates/tema-shell/src/ui/preview.rs`:
  - Remove the `fit_aspect_rect` assertions in `preview_view_layouts_cards_extracts_thumb_rects_and_hit_tests_focus_window` (lines 939–951; `cover_uv_rect` is unit-tested in `scene.rs`).
  - Update `preview_view_sizes_portrait_and_landscape_cards_by_aspect_ratio_without_letterboxing`:
    - Line 1104: `card_thumb_width_logical(Some(9.0 / 16.0), 248)` is now `113` (not `MIN_THUMB_WIDTH_LOGICAL`); also assert `card_thumb_width_logical(Some(0.3), 248) == MIN_THUMB_WIDTH_LOGICAL` (`90`).
    - Lines 1159–1165: replace `fit_aspect_rect` checks with `assert_eq!(cover_uv_rect(rect, w, h), [0.0, 0.0, 1.0, 1.0])` proving zero crop for both portrait and landscape cards.
  - Add `preview_hybrid_sizing_shrinks_wide_and_tall_cards_and_clamps_extreme_slivers` (verifies `2.8:1` shrinks height to `~143`, `0.45:1` shrinks width to `90`, and `0.2:1`/`5.0:1` clamp to `[0.45, 3.0]` bounds).
- In `crates/tema-shell/src/ui/window_switcher.rs`:
  - Add `strip_hybrid_sizing_shrinks_wide_card_height_and_narrow_card_width`.

**Done when:** `cargo fmt -- --check && cargo test -p tema-shell preview -- --test-threads=8 && cargo test -p tema-shell switcher -- --test-threads=8` passes with 0 warnings.

**Commit:** `tema-shell: eliminate preview and switcher letterbox bands with hybrid aspect sizing`

---

## Phase 3 — Live DMABUF Previews in Window Switcher

**Goal:** Keep DMABUF `CaptureJob`s alive in `WindowSwitcherSurface` and refresh them at `LIVE_PREVIEW_REFRESH_INTERVAL` (`50 ms`, ~20 fps), cancelling jobs for off-screen cards on scroll.

**Edit:**
- `crates/tema-shell/src/bin/tema-shell.rs`

### Steps

1. **Extract shared `pump_due_capture_jobs` helper:**
   - Extract the due-capture loop currently inline for `preview_popup` (around lines 14282–14318) into:
     ```rust
     fn pump_due_capture_jobs(
         jobs: &mut Vec<CaptureJob>,
         now: Instant,
         gpu: Option<&GpuState>,
         client: &mut WaylandClient,
     )
     ```
   - Call `pump_due_capture_jobs(&mut preview.capture_jobs, grace_now, gpu.as_ref(), &mut client)` when `preview_popup` is open and `!preview.closing`.
   - Call `pump_due_capture_jobs(&mut switcher.capture_jobs, grace_now, gpu.as_ref(), &mut client)` when `switcher_popup` is open.
2. **Include switcher capture deadline in `poll()` timeout:**
   - Right after the `preview_popup` `next_preview_capture_deadline` check (around line 8003):
     ```rust
     if let Some(capture_at) = switcher_popup
         .as_ref()
         .and_then(|s| next_preview_capture_deadline(false, &s.capture_jobs))
     {
         timeout_ms = timeout_ms.min(ms_until_deadline(capture_at, now));
     }
     ```
3. **Keep DMABUF jobs alive in `ShellEvent::CaptureFrameReady` for `switcher_popup`:**
   - Mirror the `preview_popup` DMABUF path (lines 13826–13853):
     - Check `let has_dmabuf = switcher.capture_jobs[pos].dmabuf_slots[active_slot].is_some();`.
     - If `has_dmabuf`:
       - Call `client.destroy_capture_frame(frame_id);`.
       - Set `job.frame_id = None;`.
       - Import DMABUF texture via `gpu_state.renderer.import_dmabuf_texture(&buf.bo)` → `switcher.textures.insert(toplevel_id.clone(), tex); switcher.dirty = true;`.
       - Record `dims = Some((buf.width, buf.height))`, flip ping-pong slot if `job.dmabuf_slots[job.active_slot ^ 1].is_some()` (`job.active_slot ^= 1;`), and arm `job.next_capture_at = Some(Instant::now() + LIVE_PREVIEW_REFRESH_INTERVAL);`.
     - Else (SHM fallback):
       - Remove `job = switcher.capture_jobs.remove(pos)`, upload RGBA texture, set `switcher.dirty = true`, record `dims = job.shm_buf.as_ref().map(|b| (b.width, b.height))`, and call `cleanup_capture_job(job, &mut client);`.
     - If `let Some((bw, bh)) = dims` with `bw > 0 && bh > 0`: compute `ar = bw as f32 / bh as f32`, insert into `preview_aspect_ratios`, and update `card.aspect_ratio = Some(ar)` on any matching card in `switcher.cards` (`card.foreign_toplevel_id.as_deref() == Some(toplevel_id.as_str())`), setting `switcher.dirty = true` if it changed.
4. **Prune off-screen capture jobs in `start_window_switcher_captures`:**
   - Collect the set of wanted `toplevel_id`s from `wanted_indices`.
   - Drain/remove any `job` in `switcher.capture_jobs` whose `toplevel_id` is not in the wanted set, calling `cleanup_capture_job(job, client)` on each removed job.
   - When starting captures for `wanted_indices`, skip only if `switcher.capture_jobs.iter().any(|job| job.toplevel_id == toplevel_id)` (do **not** skip merely because `switcher.textures.contains_key(toplevel_id)` — otherwise a window scrolled back into view would stay frozen on its old frame!).
5. **Verified already handled (no changes needed):** `ToplevelClosed`, `CaptureFrameFailed` (including `FAILURE_BUFFER_CONSTRAINTS` DMABUF recovery), and `CaptureSessionStopped` already handle `switcher_popup` identically to `preview_popup`.

### Tests

- Run `cargo fmt -- --check && cargo test -p tema-shell -- --test-threads=8 && cargo build -p tema-shell --bins` with 0 warnings.

**Done when:** `cargo fmt -- --check && cargo test -p tema-shell -- --test-threads=8 && cargo build -p tema-shell --bins` passes with 0 warnings.

**Commit:** `tema-shell: enable live DMABUF capture refresh in window switcher`
