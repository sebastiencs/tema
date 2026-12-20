# M8a Plan — Hot-Path Caching, Damage Bounds & Partial SHM Uploads

## Summary

This plan implements **Milestone M8a** of `RENDER_REVIEW_DESIGN.md`: bounding `DamageRegion` rect counts across all damage paths while keeping opaque/confinement regions safe (D19), caching clipped opaque regions on `WlSurface` commit (`2-#10`), caching seat0 named cursors and lock-blank textures with transition-only lock-blank damage (`2-#2`), adding a shared bounded-LRU strong dma-buf cache and destroy invalidation pipeline (`D17`, `3-#13`), skipping implicit `DMA_BUF_SYNC_READ` waits/fences on explicit-sync surfaces (`3-#13`), and implementing cached damage-aware partial SHM uploads across GLES (`4-#10`), Vulkan (deferred staging flushed in `render`/`capture_transparent`, D18, `3-#4`), and AMDGPU (in-place linear BO sub-rect updates when idle with fresh-BO fallback when in-flight, `2-#2`, `3-#4`).

## Prerequisites

- Base commit: `render-review` @ `b9b30af` (includes `M1`–`M7`, `3,158 + 30` tests green).
- Main M8a integration worktree/branch: `/home/sebastien/travaux/tema/.claude/worktrees/rr-m8a` on branch `rr-m8a` cut from `render-review` (`b9b30af`).
- After `M8a-P2` commits on `rr-m8a`, cut three parallel worktrees from `rr-m8a` for `M8a-P3a` (`rr-m8a-gles`), `M8a-P3b` (`rr-m8a-vulkan`), and `M8a-P3c` (`rr-m8a-amdgpu`), then merge them one at a time back into `rr-m8a` before final code review and merge into `render-review`.

## Read First

- `/home/sebastien/travaux/tema/.claude/worktrees/render-review/RENDER_REVIEW_DESIGN.md` (Section 6 Milestone M8a, Decisions D8, D17, D18, D19).
- `/home/sebastien/travaux/tema/RENDER_REVIEW/2-scene-planning.md` (`#2`, `#10`).
- `/home/sebastien/travaux/tema/RENDER_REVIEW/3-vulkan.md` (`#4`, `#13`) and `/home/sebastien/travaux/tema/RENDER_REVIEW/4-gles-gbm.md` (`#10`).
- `/home/sebastien/travaux/tema/.claude/worktrees/render-review/src/region.rs` (`85–245`, `350–470`).
- `/home/sebastien/travaux/tema/.claude/worktrees/render-review/src/render/mod.rs` (`1–140`), `src/render/backend.rs` (`150–290`), `src/render/recipe.rs` (`24–45`).
- `/home/sebastien/travaux/tema/.claude/worktrees/render-review/src/buffer_content.rs` (`50–120`).
- `/home/sebastien/travaux/tema/.claude/worktrees/render-review/src/wayland_objects/wl_surface.rs` (`685–765`, `2525–2560`, `2900–2950`, `3155–3290`, `4240–4290`, `4480–4615`).
- `/home/sebastien/travaux/tema/.claude/worktrees/render-review/src/drm.rs` (`11910–12015`, `12405–12530`, `12739–12880`, `14612–14660`, `18825–18850`, `23310–23340`).
- `/home/sebastien/travaux/tema/.claude/worktrees/render-review/src/drm/output_pipeline.rs` (`375–450`) and `src/drm/render_planner.rs` (`160–230`).
- `/home/sebastien/travaux/tema/.claude/worktrees/render-review/src/runner.rs` (`795–810`).
- `/home/sebastien/travaux/tema/.claude/worktrees/render-review/src/render/gles/{renderer.rs, import.rs, smoke.rs}`.
- `/home/sebastien/travaux/tema/.claude/worktrees/render-review/src/render/vulkan/{mod.rs, texture.rs, draw.rs}`.
- `/home/sebastien/travaux/tema/.claude/worktrees/render-review/src/render/amdgpu/{renderer.rs, resources.rs, compare_tests.rs}`.

## What It Is, and What It Is Not

**What works when M8a is done:**
- All damage accumulation paths cap rect counts at `MAX_DAMAGE_RECTS = 16` via bounding-box coalescing (eliminating O(N²) pathological damage DoS and bounding per-draw scissor rect counts across all 3 renderers), while opaque/occlusion regions use an under-approximating cap and pointer confinement remains exact (D19).
- `WlSurface` caches its clipped local opaque region on commit instead of replaying `RegionSpec` ops every frame (`2-#10`).
- Seat0 named cursors are cached in `Drm::seat_cursor_textures`, and lock-blank scenes reuse `Drm::single_pixel_textures` with empty per-frame damage so steady locked frames do not force full-output redraws (`2-#2`).
- All 3 renderers (`GLES`, `Vulkan`, `AMDGPU`) replace weak dma-buf caches with strong bounded-LRU caches (`MAX_DMABUF_CACHE_ENTRIES = 256`) backed by prompt destroy invalidation from `BufferContent::drop` (D17), while `test_import_dmabuf` bypasses the cache.
- Vulkan and AMDGPU skip implicit `DMA_BUF_SYNC_READ` waits and read-fence attachments on `TextureElement.explicit_sync == true` surfaces (`3-#13`).
- All 3 renderers implement surface-keyed bounded-LRU SHM texture caching (`MAX_SHM_CACHE_ENTRIES = 128`) with buffer-space damage-aware partial updates (`glTexSubImage2D` in GLES, deferred staging `vkCmdCopyBufferToImage` flushed in `draw::paint` in Vulkan per D18, and in-place linear BO sub-rect copy when idle in AMDGPU), plus prompt invalidation on surface unmap/drop (`2-#2`, `3-#4`, `4-#10`, D8).

**What is out of scope:**
- GPU per-frame resource pooling (UBOs, blur scratch targets, Vulkan descriptor pools/sync objects, AMDGPU `blend_target`/IB ring, GLES per-batch cloning) — deferred to **M8b**.

## Decisions This Plan Relies On

| ID | Summary |
|---|---|
| **D8** | Surface-keyed SHM texture caching with damage-aware partial updates across GLES, Vulkan, and AMDGPU. |
| **D17** | Strong bounded-LRU dma-buf texture cache (`256` entries) with prompt invalidation when `BufferContent` drops, plus non-caching `test_import_dmabuf`. |
| **D18** | Vulkan SHM uploads are deferred into staging buffers and flushed in `draw::paint` (`render` / `capture_transparent`) inside the frame's command buffer instead of calling blocking `device.submit()`. |
| **D19** | Cap damage rect counts (`MAX_DAMAGE_RECTS = 16`) by coalescing to bounding extents on damage paths; never over-approximate opaque/occlusion or pointer confinement regions. |

## Versions

No new dependencies.

## Phase Dependency Graph

```text
M8a-P1 (region.rs, render/mod.rs, wl_surface.rs, drm/output_pipeline.rs, drm/render_planner.rs, drm.rs:
        DamageRegion cap, commit-cached opaque region, seat0 cursor & lock-blank cache + transition damage)
   │
   ▼
M8a-P2 (render/mod.rs, render/backend.rs, render/recipe.rs, render/blend.rs, render/mock.rs,
        buffer_content.rs, state.rs, runner.rs, wl_surface.rs, drm.rs, capture_dmabuf.rs,
        + mechanical explicit_sync fields:
        LruCache, Renderer SHM/dmabuf cache & invalidation API, BufferContent/WlSurface invalidation queue,
        WlSurface SHM buffer-damage history, explicit_sync plumbing)
   │
   ├──────────────────────────┬──────────────────────────┐
   ▼                          ▼                          ▼
M8a-P3a (GLES)             M8a-P3b (Vulkan)           M8a-P3c (AMDGPU)
render/gles/{renderer.rs,  render/vulkan/{mod.rs,     render/amdgpu/{renderer.rs,
 import.rs, smoke.rs}       texture.rs, draw.rs}       resources.rs, compare_tests.rs}
   [PARALLEL — disjoint Edit lists]
```

---

## Phase M8a-P1 — Damage Rect Bounds, Commit-Cached Opaque Regions, Seat0 Cursor & Lock-Blank Caching

**Goal:** Bound `DamageRegion` rect counts safely on all damage paths, cache clipped opaque regions on `WlSurface` commit, cache seat0 named cursors, and reuse `single_pixel_textures` with transition-only damage for lock blanks.

**Edit:**
- `src/region.rs`
- `src/render/mod.rs`
- `src/wayland_objects/wl_surface.rs`
- `src/drm/output_pipeline.rs`
- `src/drm/render_planner.rs`
- `src/drm.rs`

**Contracts:**

```rust
// src/region.rs:
pub const MAX_DAMAGE_RECTS: usize = 16;

impl DamageRegion {
    /// Collapse to a single bounding-box rect if `self.rects.len() > max_rects`.
    /// Only valid for over-approximable regions (damage), NEVER for opaque/confinement regions.
    pub fn coalesce_extents(&mut self, max_rects: usize) {
        if self.rects.len() > max_rects {
            if let Some(extents) = self.extents() {
                self.rects.clear();
                self.rects.push(extents);
            }
        }
    }

    /// Add `rect` while bounding rect count to `max_rects`.
    /// When already at or above `max_rects`, folds directly into `extents ∪ rect` in O(N)
    /// without running the pairwise subtraction loop.
    pub fn add_rect_capped(&mut self, rect: RectI, max_rects: usize) {
        if rect.is_empty() {
            return;
        }
        if max_rects == 0 {
            return;
        }
        if self.rects.len() >= max_rects {
            let merged = self
                .extents()
                .and_then(|ext| {
                    RectI::from_extents(
                        ext.x.min(rect.x),
                        ext.y.min(rect.y),
                        ext.x2().max(rect.x2()),
                        ext.y2().max(rect.y2()),
                    )
                })
                .unwrap_or(rect);
            self.rects.clear();
            self.rects.push(merged);
            return;
        }
        self.add_rect(rect);
        self.coalesce_extents(max_rects);
    }

    pub fn add_region_capped(&mut self, other: &Self, max_rects: usize) {
        for rect in &other.rects {
            self.add_rect_capped(*rect, max_rects);
        }
    }
}

impl RegionValue {
    /// Under-approximating opaque region clipped to `clip`.
    /// If replaying ops exceeds `max_rects`, safely returns an empty region rather than
    /// over-approximating translucent pixels as opaque.
    pub fn to_opaque_region_clipped(&self, clip: RectI, max_rects: usize) -> DamageRegion {
        if clip.is_empty() {
            return DamageRegion::new();
        }
        match self {
            Self::Empty => DamageRegion::new(),
            Self::Infinite => DamageRegion::from_rect(clip),
            Self::Spec(spec) => {
                let mut region = DamageRegion::new();
                for op in &spec.ops {
                    match op {
                        RegionOp::Add(rect) => {
                            if let Some(clipped) = rect.intersection(clip) {
                                region.add_rect(clipped);
                            }
                        }
                        RegionOp::Subtract(rect) => {
                            if let Some(clipped) = rect.intersection(clip) {
                                region.subtract_rect(clipped);
                            }
                        }
                    }
                    if region.rects().len() > max_rects {
                        return DamageRegion::new();
                    }
                }
                region
            }
        }
    }
}
```

**Steps:**
1. **`src/region.rs` (`D19`):**
   - Add `MAX_DAMAGE_RECTS`, `DamageRegion::coalesce_extents`, `DamageRegion::add_rect_capped`, `DamageRegion::add_region_capped`, and `RegionValue::to_opaque_region_clipped`.
   - Keep `DamageRegion::add_rect` and `RegionSpec::to_region` exact so pointer confinement and existing `region.rs` tests remain exact.
2. **`src/render/mod.rs` (`D19`):**
   - In `effective_frame_damage` (`src/render/mod.rs:46–57`): after clipping/building the preserved damage region, call `damage.coalesce_extents(crate::region::MAX_DAMAGE_RECTS)`.
   - In `clipped_element_damage` (`src/render/mod.rs:73–89`): NEVER call `coalesce_extents` on the intersected result (which could expand outside `frame_damage` into preserved foreground or complementary HDR blend regions!). Instead:
     ```rust
     let mut base = frame_damage.clone();
     if let Some(bounds) = target_bounds {
         base.intersect_rect(bounds);
     }
     base.intersect_rect(item_bounds);
     if base.is_empty() {
         return crate::region::DamageRegion::new();
     }
     let mut clipped = base.clone();
     clipped.intersect_region(item_damage);
     if clipped.is_empty() {
         return crate::region::DamageRegion::new();
     }
     if clipped.rects().len() > crate::region::MAX_DAMAGE_RECTS {
         return base;
     }
     clipped
     ```
     (Because `frame_damage` from `effective_frame_damage` has `<= MAX_DAMAGE_RECTS` rects and `intersect_rect` never increases rect count, returning `base` stays strictly inside `frame_damage ∩ target_bounds ∩ item_bounds` AND bounded by `MAX_DAMAGE_RECTS`!)
3. **`src/wayland_objects/wl_surface.rs` (`D19` & `2-#10`):**
   - Cap damage accumulation in `explicit_damage_region` (and `damage_since_at_origin`) using `add_rect_capped(..., crate::region::MAX_DAMAGE_RECTS)` / `add_region_capped(..., crate::region::MAX_DAMAGE_RECTS)`.
   - Add `opaque_region_clipped: DamageRegion` to `OnScreen` (`:686–745`, initialized empty in `Default`).
   - Add helper `fn refresh_cached_opaque_region(&mut self)` on `WlSurface`:
     - If `let Some(size) = self.on_screen.logical_size`, and `let Some(local_bounds) = RectI::new(0, 0, size.width, size.height)`, set `self.on_screen.opaque_region_clipped = self.on_screen.opaque_region.to_opaque_region_clipped(local_bounds, crate::region::MAX_DAMAGE_RECTS);` else `self.on_screen.opaque_region_clipped.clear();`.
   - Keep `opaque_region_clipped` synchronized at EVERY site that updates `on_screen.opaque_region` or `on_screen.logical_size` or constructs `OnScreen`:
     - `recompute_for_wire_scale` (`:2508–2557`): call `self.refresh_cached_opaque_region()` after updating `logical_size` and `opaque_region`.
     - `unmap_due_to_parent_loss` (`:2384`): `opaque_region_clipped: DamageRegion::new()`.
     - `apply_surface_payload` unmap (`:3159–3184`): `opaque_region_clipped: DamageRegion::new()`.
     - `activate_mapped_state` (`:4574–4599`): initialize `opaque_region_clipped` from `next.opaque_region.to_opaque_region_clipped(local_bounds, MAX_DAMAGE_RECTS)`.
     - `apply_surface_payload` after `:3265` (`self.on_screen.opaque_region = payload.opaque_region.clone();`): call `self.refresh_cached_opaque_region()`.
     - `retire_current` (`:4602–4611`): `self.on_screen.opaque_region_clipped.clear();`.
     - `#[cfg(test)]`: `test_map` (`:4486`) initializes `opaque_region_clipped: DamageRegion::new()`, `test_clear_committed_buffer` (`:4522`) clears `opaque_region_clipped`, and `make_surface()` (`:5105`) initializes `opaque_region_clipped: DamageRegion::new()`.
   - In `WlSurface::render_state_at` (`:4247, :4258–4262`): change `let local_bounds = RectI::new(0, 0, logical_size.width, logical_size.height)?;` to `let _ = RectI::new(0, 0, logical_size.width, logical_size.height)?;` (avoiding unused-variable warnings while keeping the positive-size guard) and replace `self.on_screen.opaque_region.to_region_clipped(local_bounds).translated(x, y)` with `self.on_screen.opaque_region_clipped.translated(x, y)`.
4. **`src/drm/output_pipeline.rs` & `src/drm/render_planner.rs` (`D19`):**
   - In `OutputPipelineCore::queue_pending_damage` (`output_pipeline.rs:381`): use `open.region.add_rect_capped(rect, MAX_DAMAGE_RECTS)`.
   - In `OutputPipelineCore::snapshot_pending_damage` (`output_pipeline.rs:396`): use `region.add_region_capped(&entry.region, MAX_DAMAGE_RECTS)`.
   - In `OutputPipelineCore::accumulate_damage_from_age` (`output_pipeline.rs:419+`): use `add_region_capped(..., MAX_DAMAGE_RECTS)` and `coalesce_extents(MAX_DAMAGE_RECTS)`.
   - In `render_planner.rs`:
     - Use `add_region_capped` / `coalesce_extents(MAX_DAMAGE_RECTS)` on `history_damage` (`:171–175`) and `render_damage` (`:184–201`), and `coalesce_extents(MAX_DAMAGE_RECTS)` inside `expand_damage_for_padding_and_blurs` and `scene_change_damage`.
     - In the per-item `visible_damage` loop (`render_planner.rs:208–212`): avoid cloning `render_damage` when `!render_damage.intersects_rect(item.state.bounds)` (just assign `item.damage = DamageRegion::new()`), and call `visible_damage.coalesce_extents(MAX_DAMAGE_RECTS)` when non-empty. (Do NOT cap `occluded` with `coalesce_extents` — `occluded` must never over-approximate!)
5. **`src/drm.rs` (seat0 cursor cache & lock-blank texture + damage, `2-#2`):**
   - Update `seat_cursor_cache_key` (`src/drm.rs:12514–12516`) to return `Some((seat.as_u32(), scale.as_v120()))` for ALL seats including `SeatId::SEAT0` (or return `(u32, u32)` directly and simplify `collect_named_cursor_render_item` at `:12410–12428`). Update unit test `seat_cursor_cache_bypasses_seat0_and_keys_by_seat_and_scale` (`src/drm.rs:23313`) -> rename/update to `seat_cursor_cache_keys_every_seat_including_seat0_by_seat_and_scale` asserting `seat_cursor_cache_key(SeatId::SEAT0, scale) == (0, scale.as_v120())` (or `Some(...)`).
   - Update `lock_blank_item` (`src/drm.rs:11974–12014`) to take `single_pixel_textures: &mut crate::render::single_pixel::SinglePixelTextures` alongside `renderer: &mut dyn Renderer`:
     - Use BGRA byte order `let bgra: [u8; 4] = if red { [0, 0, 255, 255] } else { [0, 0, 0, 255] };` and `let texture = single_pixel_textures.get_or_upload(renderer, bgra).ok()?;`.
     - Set `damage: DamageRegion::new()` (transition-only damage: `scene_change_damage` already emits full bounds on lock/unlock order change, black↔red `content_key` change, bounds change, or color-description change, while steady locked frames incur zero blank-induced damage!).
   - Update call sites of `lock_blank_item`:
     - `collect_protected_scene` (`src/drm.rs:11921`): pass `&mut drm.single_pixel_textures, drm.renderer.as_mut()`.
     - Existing test `lock_blank_and_output_clear_color_convert_from_srgb_on_hdr_output` (`src/drm.rs:18832`): create `let mut single_pixel = crate::render::single_pixel::SinglePixelTextures::default();` and pass `&mut single_pixel, &mut renderer`.

**Tests:**
- `src/region.rs`:
  - `add_rect_capped_coalesces_past_limit_without_quadratic_blowup`: adds 1,000 disjoint 1×1 rects with `MAX_DAMAGE_RECTS`, verifies `rects().len() <= MAX_DAMAGE_RECTS` and extents cover all 1,000 rects.
  - `to_opaque_region_clipped_under_approximates_to_empty_past_limit`: builds a checkerboard `RegionSpec` exceeding `MAX_DAMAGE_RECTS`, verifies `to_opaque_region_clipped` returns empty (never marks gaps opaque), while simple rects within limit are exact.
- `src/wayland_objects/wl_surface.rs`:
  - `commit_caches_clipped_opaque_region_and_updates_on_remap_and_unmap`: verifies `render_state_at` returns exact clipped opaque region translated by `(x, y)`, updates when `set_opaque_region` or `viewport` changes on commit, and clears on unmap.
- `src/drm.rs` (`render_recipe_tests` / `overlay_tests`):
  - Updated `seat_cursor_cache_keys_every_seat_including_seat0_by_seat_and_scale` (`src/drm.rs:23313` in `mod overlay_tests`).
  - `lock_blank_item_reuses_single_pixel_texture_and_emits_transition_only_damage`: verifies two `lock_blank_item(..., false, ...)` calls return `Rc::ptr_eq` textures with only 1 renderer upload, switching to `red = true` uploads a second distinct texture, `item.damage.is_empty()`, and `scene_change_damage` emits full bounds on enter/black→red/size change and empty damage on steady locked frames.

**Done when:**
- `cargo fmt -- --check`
- `cargo test --bin tema -- region::tests render::tests wayland_objects::wl_surface::tests drm::render_recipe_tests drm::overlay_tests drm::output_pipeline drm::render_planner`

**Commit:** `Bound damage rect counts, cache opaque regions on commit, and cache seat0 cursor and lock-blank textures`

---

## Phase M8a-P2 — Shared LRU Cache, Renderer SHM/Dma-Buf Invalidation API, Surface SHM Damage & Explicit-Sync Plumbing

**Goal:** Add a shared bounded-LRU cache helper, extend `Renderer` with default-delegating SHM caching and cache invalidation hooks, wire prompt `BufferContent`/`WlSurface` destroy invalidations, track buffer-space SHM damage history on `WlSurface`, and plumb `TextureElement.explicit_sync`.

**Edit:**
- `src/render/mod.rs`
- `src/render/backend.rs`
- `src/render/recipe.rs`
- `src/render/blend.rs`
- `src/render/mock.rs`
- `src/buffer_content.rs`
- `src/state.rs`
- `src/runner.rs`
- `src/wayland_objects/wl_surface.rs`
- `src/drm.rs`
- `src/capture_dmabuf.rs`
- `src/render/gles/pipeline.rs` *(mechanical `explicit_sync: false` on 4 `RenderItem` literals at `:338, :1174, :1296, :1331` only)*
- `src/render/gles/smoke.rs` *(mechanical `explicit_sync: false` on 4 `TextureElement` literals only)*
- `src/render/vulkan/draw.rs` *(mechanical `explicit_sync: false` on 1 `TextureElement` literal at `:1209` only)*
- `src/render/vulkan/mod.rs` *(mechanical `explicit_sync: false` on 7 `TextureElement` literals only)*
- `src/render/vulkan/compare.rs` *(mechanical `explicit_sync: false` on 3 `TextureElement` literals only)*
- `src/render/amdgpu/renderer.rs` *(mechanical `explicit_sync: false` on 1 `TextureElement` literal at `:1613` only)*
- `src/render/amdgpu/compare_tests.rs` *(mechanical `explicit_sync: false` on 4 `TextureElement` literals only)*

**Contracts:**

```rust
// src/render/backend.rs:
pub const MAX_DMABUF_CACHE_ENTRIES: usize = 256;
pub const MAX_SHM_CACHE_ENTRIES: usize = 128;

/// Monotonic per-surface key for cached SHM textures across renderers.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ShmTextureKey(pub u64);

impl ShmTextureKey {
    pub fn next() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Self(NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
    }
}

/// Buffer-pixel damage for a cached SHM texture upload.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShmUploadDamage<'a> {
    /// Cached texture is already at the requested revision; no GPU upload needed.
    None,
    /// Only these buffer-pixel rects changed since the renderer's last uploaded revision.
    Partial(&'a [RectI]),
    /// Full buffer upload required (first upload, size/format change, or history evicted).
    Full,
}

/// Small bounded-LRU cache (`HashMap` + monotonic access tick).
/// O(1) hit/remove, O(capacity) eviction only when full (capacity <= 256).
#[derive(Debug)]
pub struct BoundedLruCache<K, V> {
    capacity: usize,
    clock: u64,
    entries: std::collections::HashMap<K, (V, u64)>,
}

impl<K: Eq + std::hash::Hash + Copy, V> BoundedLruCache<K, V> {
    pub fn new(capacity: usize) -> Self { ... }
    pub fn len(&self) -> usize { self.entries.len() }
    pub fn is_empty(&self) -> bool { self.entries.is_empty() }
    pub fn clear(&mut self) { self.entries.clear(); }
    pub fn peek(&self, key: &K) -> Option<&V> { self.entries.get(key).map(|(v, _)| v) }
    pub fn get(&mut self, key: &K) -> Option<&V> { /* touches tick */ }
    pub fn get_mut(&mut self, key: &K) -> Option<&mut V> { /* touches tick */ }
    pub fn remove(&mut self, key: &K) -> Option<V> { self.entries.remove(key).map(|(v, _)| v) }
    pub fn insert(&mut self, key: K, value: V) -> Option<V> {
        /* if capacity == 0 return None; if !contains_key && len >= capacity evict min-tick key; insert with next tick */
    }
}

// Default-delegating methods added to `trait Renderer` (src/render/backend.rs):
fn cached_shm_revision(&self, _key: ShmTextureKey) -> Option<u64> {
    None
}

fn import_shm_cached(
    &mut self,
    _key: ShmTextureKey,
    _revision: u64,
    image: ShmImage<'_>,
    _damage: ShmUploadDamage<'_>,
) -> Result<Rc<dyn Texture>, RendererError> {
    self.import_shm(image)
}

fn invalidate_shm(&mut self, _key: ShmTextureKey) {}

fn invalidate_dmabuf(&mut self, _id: DmaBufId) {}
```

```rust
// src/buffer_content.rs — thread-local invalidation queue (single-threaded main loop + isolated per test thread):
pub(crate) fn queue_dmabuf_invalidation(id: DmaBufId);
pub(crate) fn queue_shm_invalidation(key: crate::render::ShmTextureKey);
pub(crate) fn take_pending_texture_invalidations() -> (Vec<DmaBufId>, Vec<crate::render::ShmTextureKey>);

// impl Drop for BufferContent:
impl Drop for BufferContent {
    fn drop(&mut self) {
        if let BufferBacking::Dmabuf { dmabuf, .. } = &self.backing {
            queue_dmabuf_invalidation(dmabuf.id);
        }
    }
}
```

```rust
// src/render/recipe.rs — on TextureElement:
pub explicit_sync: bool,
```

**Steps:**
1. **`src/render/backend.rs` & `src/render/mod.rs`:**
   - Add `MAX_DMABUF_CACHE_ENTRIES`, `MAX_SHM_CACHE_ENTRIES`, `ShmTextureKey`, `ShmUploadDamage<'a>`, and `BoundedLruCache<K, V>`, and re-export them from `src/render/mod.rs`.
   - Add `cached_shm_revision`, `import_shm_cached`, `invalidate_shm`, and `invalidate_dmabuf` with default implementations to `trait Renderer`.
2. **`src/render/recipe.rs` + all `TextureElement`/`RenderItem` literal sites (`3-#13`):**
   - Add `pub explicit_sync: bool` to `TextureElement` (`src/render/recipe.rs:24`).
   - Set `explicit_sync: !item.sync.acquire.is_none()` in `scene_item_to_texture_element` (`src/drm.rs:14613`).
   - Set `explicit_sync: !surface.sync.acquire.is_none()` in `closing_capture_elements` (`src/drm.rs:14171`).
   - Set `explicit_sync: false` on every other `TextureElement` / `RenderItem` literal (`src/drm.rs:2277`, `src/capture_dmabuf.rs:509`, `src/render/blend.rs:174`, `src/render/mock.rs:341`, `src/render/gles/pipeline.rs:338,1174,1296,1331`, `src/render/gles/smoke.rs` ×4, `src/render/vulkan/draw.rs:1209`, `src/render/vulkan/mod.rs` ×7, `src/render/vulkan/compare.rs` ×3, `src/render/amdgpu/renderer.rs:1613`, `src/render/amdgpu/compare_tests.rs` ×4).
3. **`src/buffer_content.rs`, `src/state.rs`, `src/runner.rs`, `src/drm.rs` (`D17` invalidation pipeline):**
   - Add `pub(crate) fn shm_buffer_sample(&self) -> Option<ShmSample<'_>>` on `BufferContent` returning `Some(...)` ONLY for `BufferBacking::Shm` (`None` for BOTH `SinglePixel` and `Dmabuf`, keeping `shm_sample()` unchanged for existing capture/test callers).
   - Add `PENDING_TEXTURE_INVALIDATIONS` (`thread_local!`) with `queue_dmabuf_invalidation`, `queue_shm_invalidation`, and `take_pending_texture_invalidations` in `src/buffer_content.rs`, and `impl Drop for BufferContent` calling `queue_dmabuf_invalidation(dmabuf.id)` for `BufferBacking::Dmabuf`.
   - Add `State::drain_pending_texture_invalidations(&mut self)` in `src/state.rs`:
     - Calls `let (dmabufs, shms) = crate::buffer_content::take_pending_texture_invalidations();`.
     - If both are empty, returns immediately (zero overhead on steady frames).
     - Otherwise collects `let drm_ids: Vec<_> = self.drm.iter().map(|(id, _)| id).collect();` and for each `drm_id` calls `if let Some(drm) = self.drm.try_get_mut(drm_id) { drm.invalidate_cached_textures(&dmabufs, &shms); }` (which calls `self.renderer.make_current()` once if non-empty, then `invalidate_dmabuf` for each id and `invalidate_shm` for each key).
   - Call `self.state.drain_pending_texture_invalidations()` in `Runner::post_process` (`src/runner.rs:804`, right next to `drain_pending_buffer_releases`) AND at the start of `render_frame` (`src/drm.rs`) so invalidated GPU textures drop promptly even before the next event-loop tick!
4. **`src/wayland_objects/wl_surface.rs` (surface SHM cache key & buffer-space damage history, `D8`):**
   - Add `shm_texture_key: crate::render::ShmTextureKey` (initialized via `ShmTextureKey::next()` in `WlSurface::new`, which `make_surface()` already delegates to) and `shm_state: SurfaceShmUploadState` on `WlSurface`:
     ```rust
     #[derive(Clone, Debug, Default)]
     struct SurfaceShmUploadState {
         format_key: Option<(i32, i32, drm::buffer::DrmFourcc)>,
         revision: u64,
         damage_history: VecDeque<(u64, DamageRegion)>,
         evicted_revision: u64,
     }
     ```
   - Add helper `fn clear_shm_upload_state(&mut self)` that keeps `self.shm_state.revision` **strictly monotonic** (so an unmap+remap before invalidations drain never collides with a stale renderer revision!):
     ```rust
     self.shm_state.format_key = None;
     self.shm_state.damage_history.clear();
     self.shm_state.evicted_revision = self.shm_state.revision;
     crate::buffer_content::queue_shm_invalidation(self.shm_texture_key);
     ```
   - On `Drop for WlSurface` (if `WlSurface` already has `Drop`, append; otherwise implement `Drop`): call `crate::buffer_content::queue_shm_invalidation(self.shm_texture_key)`.
   - Call `self.clear_shm_upload_state()` at all 4 non-swap unmap/destroy sites (`unmap_due_to_parent_loss` at `:2382`, `apply_surface_payload` `Some(None)` at `:3155`, `force_unmap_for_role_dismissal` at `:4389`, `delete_self` at `:4754`) plus `test_clear_committed_buffer` (`:4522`) — do **NOT** call it inside `retire_current()` so double-buffered SHM→SHM commits in `activate_mapped_state` (`:4564`) preserve `shm_state`!
   - Helper `WlSurface::record_shm_commit(&mut self, payload: &SurfaceCommitPayload, buffer_attached: bool)`:
     - Inspect `self.on_screen.buffer.as_ref().and_then(|b| b.content.shm_buffer_sample())` (excludes `SinglePixel` and `Dmabuf`!):
       - If `None`: if `self.shm_state.format_key.is_some()`, call `self.clear_shm_upload_state()`; return.
       - Let `next_key = (sample.width, sample.height, sample.fourcc)` and `let Some(full_rect) = RectI::new(0, 0, sample.width, sample.height) else { return; };`.
       - If `self.shm_state.format_key != Some(next_key)`:
         - Bump `revision = self.shm_state.revision.saturating_add(1).max(1)`.
         - Set `self.shm_state.format_key = Some(next_key); self.shm_state.revision = revision; self.shm_state.evicted_revision = revision; self.shm_state.damage_history.clear();` (setting `evicted_revision = revision` ensures `last == Some(revision)` returns `None`, every `last < revision` — including `Some(revision - 1)` across a resize — returns **`Full`**, and subsequent same-format partial commits at `revision + 1` return **`Partial`**!).
       - Else (same SHM `(width, height, fourcc)` — covers both single-buffered and double-buffered Wayland SHM clients!):
         - Compute buffer-space damage `buf_damage`:
           - Start with `DamageRegion::new()`.
           - For each `r` in `&payload.damage_buffer`: if `let Some(rect) = RectI::new(r.x, r.y, r.width, r.height).and_then(|rect| rect.intersection(full_rect))`, call `buf_damage.add_rect_capped(rect, MAX_DAMAGE_RECTS)`.
           - If `let Some(logical_bounds) = self.on_screen.logical_size.and_then(|s| RectI::new(0, 0, s.width, s.height)).filter(|b| !b.is_empty())`, let `logical_size = SizeI { width: logical_bounds.width, height: logical_bounds.height }` and `buffer_size = SizeI { width: sample.width, height: sample.height }`: for each `r` in `&payload.damage_surface`, intersect with `logical_bounds` FIRST (`let Some(sr) = RectI::new(r.x, r.y, r.width, r.height).and_then(|rect| rect.intersection(logical_bounds)) else { continue; };` — clamping oversized `wl_surface.damage(0, 0, i32::MAX, i32::MAX)` or negative-origin damage cleanly before `surface_rect_to_buffer_rect` so rotated/flipped transforms never overflow `RectI::from_f32_bounds`!), build `RectF { x: sr.x as f32, y: sr.y as f32, width: sr.width as f32, height: sr.height as f32 }`, map via `crate::transform::surface_rect_to_buffer_rect(rf, logical_size, buffer_size, self.on_screen.buffer_transform, self.on_screen.buffer_scale, self.on_screen.viewport)`, convert via `RectI::from_f32_bounds(mapped).and_then(|rect| rect.intersection(full_rect))`, and call `buf_damage.add_rect_capped(rect, MAX_DAMAGE_RECTS)`.
         - If `buf_damage.is_empty()` and `buffer_attached`: fall back to `buf_damage.add_rect(full_rect)` (handles simple clients that attach a new buffer without damage requests).
         - If `!buf_damage.is_empty()`:
           - Bump `revision = self.shm_state.revision.saturating_add(1).max(1)`.
           - Push `(revision, buf_damage)` onto `damage_history`, capping history length to `SURFACE_DAMAGE_HISTORY_CAP` (`src/wayland_objects/wl_surface.rs:70`, updating `evicted_revision` when popping front, matching `on_screen.damage_history`).
   - Call `self.record_shm_commit(payload, matches!(payload.buffer, Some(Some(_))))` at the end of `apply_surface_payload` (after `:3266`), and in `#[cfg(test)] test_show_buffer` (`:4516`) set `self.shm_state.format_key = None;` (keeping `revision` monotonic) and record a full SHM revision (`evicted_revision = revision`, `damage_history.clear()`) if `shm_buffer_sample().is_some()` (or call `self.clear_shm_upload_state()` if `None`).
   - Expose public read methods on `WlSurface`:
     - `pub(crate) fn shm_texture_key(&self) -> crate::render::ShmTextureKey`
     - `pub(crate) fn shm_upload_plan(&self, last_uploaded_revision: Option<u64>) -> (u64, ShmUploadPlan)`:
       - Where `pub(crate) enum ShmUploadPlan { None, Partial(DamageRegion), Full }`.
       - Returns `(self.shm_state.revision, plan)`:
         - If `self.shm_state.revision == 0`: `(0, Full)`.
         - If `last_uploaded_revision == Some(self.shm_state.revision)`: `(rev, None)`.
         - If `let Some(last) = last_uploaded_revision` and `last >= self.shm_state.evicted_revision` and `last < self.shm_state.revision`: accumulate every `(r, region)` in `damage_history` with `r > last` via `add_region_capped(..., MAX_DAMAGE_RECTS)`; if empty return `None`, else `Partial(accumulated)`.
         - Otherwise: `(rev, Full)`.
5. **`src/drm.rs` & `src/render/mock.rs` (wire `import_shm_cached` and mock assertions):**
   - Update `import_client_texture_parts` (`src/drm.rs:12739`) to accept `surface: Option<&WlSurface>`:
     - `import_client_texture` (`src/drm.rs:12785`, used by closing captures) passes `None` (uncached `import_shm`).
     - When `buffer.shm_buffer_sample()` is `Some(sample)` and `surface` is `Some(wl)`:
       - Query `let key = wl.shm_texture_key();`
       - `let last_rev = renderer.cached_shm_revision(key);`
       - `let (rev, plan) = wl.shm_upload_plan(last_rev);`
       - Build `damage = match &plan { ShmUploadPlan::None => ShmUploadDamage::None, ShmUploadPlan::Partial(r) => ShmUploadDamage::Partial(r.rects()), ShmUploadPlan::Full => ShmUploadDamage::Full };`
       - Call `renderer.import_shm_cached(key, rev, shm_image, damage)`.
     - Otherwise (no `WlSurface` passed): keep `renderer.import_shm(shm_image)`.
   - Update `push_scene_items_from_snapshots_with` (`src/drm.rs:12882`):
     - Change `import_texture` parameter from `impl FnMut(&BufferContent) -> Option<Rc<dyn Texture>>` to `impl FnMut(&BufferContent, Option<&WlSurface>) -> Option<Rc<dyn Texture>>`.
     - Look up `let wl = surface_state.surface.and_then(|s| objects.try_ref_object::<WlSurface>(s.object_id()));` right before calling `import_texture(buffer, wl)` (reusing the `&WlSurface` immutable borrow cleanly before any mutable `objects` borrow at `:12927`).
     - Update `push_scene_items_from_snapshots` (`:12853, :12873`, which already destructures `let Drm { outputs, single_pixel_textures, renderer, .. } = drm;`) to pass `|buffer, wl| import_client_texture_parts(single_pixel_textures, renderer.as_mut(), buffer, wl)`.
     - Update all 6 test call sites of `push_scene_items_from_snapshots_with` in `src/drm.rs` (`:16654, :20852, :20881, :20912, :20944, :21017`) to accept `|_, _| ...`.
   - In `src/render/mock.rs`: track `shm_cache: BoundedLruCache<ShmTextureKey, (u64, Rc<dyn Texture>)>`, `dmabuf_invalidations: Vec<DmaBufId>`, `shm_invalidations: Vec<ShmTextureKey>`, and `shm_upload_log: Vec<(ShmTextureKey, u64, usize)>` (recording `0` for `None`, `rects.len()` for `Partial`, `usize::MAX` for `Full`) with getter methods tested below so there are zero `dead_code` warnings!

**Tests:**
- `src/render/backend.rs`:
  - `bounded_lru_cache_evicts_least_recently_used_and_honors_remove`: verifies LRU touch order, capacity cap eviction, `peek` without touching, and `remove`/`clear`.
- `src/wayland_objects/wl_surface.rs`:
  - `shm_upload_plan_tracks_partial_damage_across_double_buffered_commits_and_resets_on_resize`: drains stale invalidations at test start (`let _ = take_pending_texture_invalidations();`), commits SHM buffer A (full), commits SHM buffer B of same size/format with partial `damage_buffer` (returns `Partial([rect])`), commits metadata-only with no damage (returns `None`), resizes to new SHM dimensions (returns `Full`), and unmaps (queues `ShmTextureKey` invalidation).
- `src/buffer_content.rs`:
  - `dropping_dmabuf_buffer_content_queues_dmabuf_invalidation`: drains stale invalidations at test start, drops a `BufferContent` backed by `DmaBuf`, asserts `take_pending_texture_invalidations()` contains its `DmaBufId` once.
- `src/drm.rs` (`render_recipe_tests`):
  - `import_client_texture_parts_uses_shm_cache_and_partial_damage_via_mock_renderer`: exercises `import_client_texture_parts` with a `WlSurface` + `MockRenderer` across initial full upload, partial SHM commit, no-damage re-render (`None`), and `invalidate_shm` / `invalidate_dmabuf`, asserting exact `shm_upload_log` / `shm_invalidations` / `dmabuf_invalidations`.

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bins`
- `cargo test --bin tema -- render::backend render::mock buffer_content::tests wayland_objects::wl_surface::tests drm::presentation_timing_tests drm::render_recipe_tests drm::window_animation_tests`

**Commit:** `Add shared LRU cache, Renderer SHM/dmabuf invalidation API, surface SHM damage tracking, and explicit_sync plumbing`

---

## Phase M8a-P3a [PARALLEL] — GLES Bounded-LRU Dma-Buf Cache & Damage-Aware Partial SHM Upload

**Goal:** Switch GLES to a strong bounded-LRU dma-buf cache with prompt invalidation, and add bounded-LRU cached SHM textures with `glTexSubImage2D` partial sub-rect uploads and safe drop ordering before `EglContext`.

**Edit (disjoint from P3b and P3c):**
- `src/render/gles/renderer.rs`
- `src/render/gles/import.rs`
- `src/render/gles/smoke.rs`

**Contracts:**

```rust
// src/render/gles/renderer.rs:
#[derive(Debug)]
struct CachedGlShm {
    texture: Rc<GlTexture>,
    revision: u64,
    width: i32,
    height: i32,
    fourcc: DrmFourcc,
}

#[derive(Debug)]
pub struct GlesRenderer {
    // Declared BEFORE `context` so strong cached GlTextures drop while `context.is_alive()`!
    dmabuf_textures: BoundedLruCache<DmaBufId, Rc<dyn Texture>>,
    shm_textures: BoundedLruCache<ShmTextureKey, CachedGlShm>,
    context: EglContext,
    capabilities: RendererCapabilities,
}
```

**Steps:**
1. **`src/render/gles/import.rs` (`4-#10`):**
   - Extract a pure, testable helper `pub(super) fn clamp_shm_damage_rects(rects: &[RectI], width: i32, height: i32) -> Vec<RectI>` clamping each rect to `(0, 0, width, height)` and skipping empty intersections.
   - Add `GlTexture::update_shm_subrects(&self, image: ShmImage<'_>, rects: &[RectI], allow_es3: bool, supports_unpack_row_length: bool) -> Result<(), ()>`:
     - Validate `image.width > 0`, `image.height > 0`, `format`, `upload`, `bpp`, `row_bytes`, `stride >= row_bytes`, `bytes.len() >= stride * height`, and precompute `let unpack_row_pixels = (supports_unpack_row_length && image.stride % bpp == 0).then(|| i32::try_from(image.stride / bpp).ok()).flatten();` BEFORE binding/mutating GL state (so no early error leaves GL unpack state altered!).
     - Clamp `rects` via `clamp_shm_damage_rects`; if empty return `Ok(())`.
     - Bind `self.texture` to `gl::TEXTURE_2D`, drain GL errors, set `gl::PixelStorei(UNPACK_ALIGNMENT, 1)`.
     - For each clamped `rect`:
       - If `let Some(row_pixels) = unpack_row_pixels`:
         - Set `gl::PixelStorei(UNPACK_ROW_LENGTH_EXT, row_pixels)`.
         - Compute byte offset `off = (rect.y as usize) * image.stride + (rect.x as usize) * bpp`.
         - Call `gl::TexSubImage2D(TEXTURE_2D, 0, rect.x, rect.y, rect.width, rect.height, upload.format, upload.ty, image.bytes[off..].as_ptr().cast())`.
       - Else (no `UNPACK_ROW_LENGTH` or unaligned stride):
         - Pack `rect.height` rows of `(rect.width as usize) * bpp` bytes from `image.bytes` into a temporary `Vec<u8>`.
         - Set `gl::PixelStorei(UNPACK_ROW_LENGTH_EXT, 0)` (only if `supports_unpack_row_length`).
         - Call `gl::TexSubImage2D(TEXTURE_2D, 0, rect.x, rect.y, rect.width, rect.height, upload.format, upload.ty, packed.as_ptr().cast())`.
     - Always restore `UNPACK_ROW_LENGTH_EXT = 0` (if `supports_unpack_row_length`), `UNPACK_ALIGNMENT = 4`, unbind `gl::BindTexture(TEXTURE_2D, 0)`, and check `gl::GetError() == gl::NO_ERROR` (draining on error).
2. **`src/render/gles/renderer.rs` (`D17`, `4-#10`):**
   - Move `dmabuf_textures` (`BoundedLruCache::new(MAX_DMABUF_CACHE_ENTRIES)`) and `shm_textures` (`BoundedLruCache::new(MAX_SHM_CACHE_ENTRIES)`) BEFORE `context: EglContext` on `GlesRenderer`.
   - Extract `fn clear_caches(&mut self) { self.dmabuf_textures.clear(); self.shm_textures.clear(); }` and call it at **all 7 device-lost sites** (`check_and_bind` at `:74, :79`, `clear_cache_on_device_lost` at `:93`, `wait_fence` at `:467`, and `wait_acquire` at `:478, :499, :512`).
   - Update `import_dmabuf`: hit `self.dmabuf_textures.get(&source.id)` -> `Rc::clone`; on miss, import and `self.dmabuf_textures.insert(source.id, Rc::clone(&texture))`. (Keep `test_import_dmabuf` bypassing the cache!)
   - Implement `cached_shm_revision`, `import_shm_cached`, `invalidate_shm`, `invalidate_dmabuf`:
     - `cached_shm_revision`: `self.shm_textures.peek(&key).map(|e| e.revision)`.
     - `invalidate_shm`: `self.shm_textures.remove(&key);`
     - `invalidate_dmabuf`: `self.dmabuf_textures.remove(&id);`
     - `import_shm_cached`:
       - Call `self.check_and_bind(RendererError::UploadFailed)?`.
       - If existing entry in `self.shm_textures.get_mut(&key)` matches `(image.width, image.height, image.fourcc)`:
         - `ShmUploadDamage::None`: update `entry.revision = revision`; return `Ok(Rc::clone(&entry.texture) as Rc<dyn Texture>)`.
         - `ShmUploadDamage::Partial(rects)`: call `entry.texture.update_shm_subrects(image, rects, self.context.client_version >= 3, self.context.supports_unpack_row_length())`; on `Ok(())`, update `entry.revision = revision`, return `Ok(Rc::clone(&entry.texture) as Rc<dyn Texture>)`; on `Err(())`, check `if self.context.handle().is_lost() { self.clear_caches(); return Err(RendererError::DeviceLost); }` directly before returning `Err(RendererError::UploadFailed)`.
         - `ShmUploadDamage::Full`: fall through to allocate a fresh `GlTexture` and replace the cache entry.
       - Miss or `Full` or dimension/format change: call `GlTexture::import_shm_bytes(...)`, wrap in `Rc::new`, insert `CachedGlShm { texture: Rc::clone(&tex), revision, width: image.width, height: image.height, fourcc: image.fourcc }`, return `Ok(tex as Rc<dyn Texture>)`.
3. **`src/render/gles/smoke.rs`:**
   - Add a GPU smoke test (gracefully skipping if no headless EGL/GBM node) verifying `import_shm_cached` returns `Rc::ptr_eq` across `Partial` updates and renders updated pixels in the damaged sub-rect while preserving undamaged pixels, and that `invalidate_dmabuf` / `invalidate_shm` evict cached entries.

**Tests:**
- `src/render/gles/import.rs`: `clamp_shm_damage_rects_clips_to_bounds_and_drops_empty`.
- `src/render/gles/smoke.rs`: `gles_shm_cached_partial_upload_updates_subrect_and_invalidates`.

**Done when:**
- `cargo fmt -- --check`
- `cargo test --bin tema -- render::gles`

**Commit:** `Cache GLES dma-buf and SHM textures with LRU bounds and partial glTexSubImage2D uploads`

---

## Phase M8a-P3b [PARALLEL] — Vulkan Strong Dma-Buf LRU, Deferred Partial SHM Uploads & Explicit-Sync Skip

**Goal:** Switch Vulkan to a strong bounded-LRU dma-buf cache with non-caching `test_import_dmabuf`, defer SHM full and partial staging uploads into `draw::paint` (`render`/`capture_transparent`), and skip implicit `DMA_BUF_SYNC_READ` waits/fences on explicit-sync surfaces.

**Edit (disjoint from P3a and P3c):**
- `src/render/vulkan/mod.rs`
- `src/render/vulkan/texture.rs`
- `src/render/vulkan/draw.rs`

**Contracts:**

```rust
// src/render/vulkan/texture.rs:
pub(super) struct PendingShmUpload {
    pub(super) texture: Weak<VulkanTexture>,
    pub(super) image: vk::Image,
    pub(super) staging: super::allocator::AllocatedBuffer,
    pub(super) regions: Vec<vk::BufferImageCopy>,
    pub(super) full_upload: bool,
}

// Add `layout: Cell<vk::ImageLayout>` to `VulkanTexture`:
impl VulkanTexture {
    pub(super) fn layout(&self) -> &Cell<vk::ImageLayout> { &self.layout }

    /// Create a `VulkanTexture` (`layout = UNDEFINED`) + staging `PendingShmUpload` without calling `device.submit`.
    pub(super) fn create_deferred_shm(
        device: &Rc<VulkanDevice>,
        image: ShmImage<'_>,
    ) -> Result<(Rc<Self>, PendingShmUpload), RendererError>

    /// Pack damaged sub-rects into a tightly-packed staging buffer and return a `PendingShmUpload`
    /// targeting `self` (no `device.submit`). Returns `Ok(None)` if clamped damage is empty.
    pub(super) fn stage_shm_subrects(
        self: &Rc<Self>,
        device: &Rc<VulkanDevice>,
        image: ShmImage<'_>,
        rects: &[RectI],
    ) -> Result<Option<PendingShmUpload>, RendererError>
}
```

```rust
// src/render/vulkan/mod.rs:
struct CachedVulkanShm {
    texture: Rc<VulkanTexture>,
    revision: u64,
    width: i32,
    height: i32,
    fourcc: DrmFourcc,
}

pub struct VulkanRenderer {
    device: Rc<VulkanDevice>,
    draw: DrawState,
    dmabuf_textures: BoundedLruCache<DmaBufId, Rc<dyn Texture>>,
    shm_textures: BoundedLruCache<ShmTextureKey, CachedVulkanShm>,
    pending_shm_uploads: Vec<PendingShmUpload>,
    pending_acquires: Vec<StashedSemaphore>,
    pending_frames: Vec<PendingFrame>,
}
```

**Steps:**
1. **`src/render/vulkan/texture.rs` (`D18`, `3-#4`):**
   - Add `layout: Cell<vk::ImageLayout>` to `VulkanTexture`:
     - `import_dmabuf`, `upload_rgba`, `copy_from` initialize `layout: Cell::new(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)`.
     - `create_deferred_shm` initializes `layout: Cell::new(vk::ImageLayout::UNDEFINED)`.
   - Extract a pure, unit-testable staging packer `pub(super) fn pack_shm_subrects(image: ShmImage<'_>, rects: &[RectI], bpp: usize) -> Result<(Vec<u8>, Vec<vk::BufferImageCopy>), RendererError>`:
     - Validates `image.width > 0 && image.height > 0`, `bpp > 0`, `row_bytes = width * bpp`, `image.stride >= row_bytes`, and `image.bytes.len() >= image.stride * height` (returning `Err(RendererError::UploadFailed)` on any violation so direct callers/tests can never panic on slice bounds).
     - Clamps each rect to `(0, 0, image.width, image.height)`, skipping empty intersections.
     - Packs each clamped rect tightly (`buffer_row_length = 0`, `buffer_image_height = 0`, aligning `buffer_offset = packed.len().next_multiple_of(16)` and padding `packed.resize(buffer_offset, 0)` before appending the rect's rows so `buffer_offset` matches the exact byte index in `packed`!) into one contiguous `Vec<u8>` and records its `vk::BufferImageCopy { buffer_offset: buffer_offset as u64, image_offset: (rect.x, rect.y, 0), image_extent: (rect.width, rect.height, 1), image_subresource: color_layers(), .. }`.
   - Implement `VulkanTexture::create_deferred_shm`: validates `image`, creates `vk::Image` + `GpuAllocation` + `vk::ImageView`, packs full rect into staging `AllocatedBuffer` (reusing `pack_shm_subrects` or direct copy when stride is aligned), wraps texture in `Rc::new`, and returns `(tex, PendingShmUpload { texture: Rc::downgrade(&tex), image: tex.image(), staging, regions, full_upload: true })` with ZERO `device.submit()` call!
   - Implement `VulkanTexture::stage_shm_subrects`: validates `client_format(image.fourcc)` and `bpp` before calling `pack_shm_subrects`, if empty returns `Ok(None)`, allocates staging `AllocatedBuffer`, writes packed bytes, and returns `Ok(Some(PendingShmUpload { texture: Rc::downgrade(self), image: self.image(), staging, regions, full_upload: false }))`.
   - Remove the now-unused blocking `VulkanTexture::import_shm` (both `VulkanRenderer::import_shm` and `import_shm_cached` now use `create_deferred_shm` / `stage_shm_subrects`!).
2. **`src/render/vulkan/draw.rs` (`D18`, `3-#13`):**
   - In `append_elements` (`draw.rs:341-345`):
     - Always push `texture.image()` into `foreign_images` (if not already present — required for Vulkan foreign-queue ownership transfer barriers even with explicit sync).
     - Push `Rc::clone(&element.texture)` into `foreign_textures` ONLY when `!element.explicit_sync` AND `foreign_textures` does not already contain a texture with the same `vk::Image` (checked via `texture::sampled_texture(t.as_ref(), device.device_id()).is_some_and(|t| t.image() == texture.image())`, avoiding signature changes on `prepare_linear_pass` while ensuring implicit sync still runs if a texture is sampled both with and without explicit sync!).
   - Update `draw::paint` (`draw.rs:452`) to take `pending_shm_uploads: &mut Vec<PendingShmUpload>`:
     - Right BEFORE `device.submit_rendered(...)` (AFTER `prepare_linear_pass`, `append_elements`, and `implicit_read_waits` succeed so uploads are never lost on an earlier error!):
       - Drain `pending_shm_uploads` (`std::mem::take`), upgrading `upload.texture.upgrade()` into `let mut flushed: Vec<(Rc<VulkanTexture>, PendingShmUpload)> = Vec::new()` (dead weak entries are dropped cleanly).
     - Inside `device.submit_rendered` closure, BEFORE `blend_pass` and output render passes:
       - Track `let mut image_layouts: HashMap<vk::Image, vk::ImageLayout> = HashMap::new();`
       - For each `(tex, upload)` in `&flushed`:
         - `let old_layout = *image_layouts.get(&tex.image()).unwrap_or(&tex.layout().get());`
         - Choose `(src_stage, src_access)` from `old_layout`:
           - `UNDEFINED` -> `(TOP_OF_PIPE, empty())`
           - `SHADER_READ_ONLY_OPTIMAL` -> `(FRAGMENT_SHADER, SHADER_READ)`
           - `TRANSFER_DST_OPTIMAL` -> `(TRANSFER, TRANSFER_WRITE)`
         - Record `command::image_barrier(..., old_layout, TRANSFER_DST_OPTIMAL, src_stage, TRANSFER, src_access, TRANSFER_WRITE)`.
         - Call `vulkan.cmd_copy_buffer_to_image(command, upload.staging.buffer(), tex.image(), TRANSFER_DST_OPTIMAL, &upload.regions)`.
         - `image_layouts.insert(tex.image(), vk::ImageLayout::TRANSFER_DST_OPTIMAL);`
       - After the upload loop, for each `image` in `image_layouts.keys()` (all in `TRANSFER_DST_OPTIMAL`):
         - Record `command::image_barrier(..., TRANSFER_DST_OPTIMAL, SHADER_READ_ONLY_OPTIMAL, TRANSFER, FRAGMENT_SHADER, TRANSFER_WRITE, SHADER_READ)`.
     - Handle `submit_rendered` result:
       - On `Err(err)`: if `!device.is_lost()`, prepend the drained `upload`s from `flushed` back onto `pending_shm_uploads` so no queued upload is lost on non-fatal submit failure; return `Err(err)`.
       - On `Ok(submitted)`: for each `(tex, _)` in `&flushed`, call `tex.layout().set(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)`.
       - In `RenderedSubmit::Explicit(detached)`: park `flushed` inside `detached.into_frame(..., Box::new((ops, blend_pass, kept_textures, target_keep_alive, flushed)))` so staging buffers & textures stay alive until the GPU fence completes.
       - In `RenderedSubmit::Blocked`: `flushed` drops immediately after GPU wait completes.
3. **`src/render/vulkan/mod.rs` (`D17`, `D18`, `3-#4`):**
   - Replace `dmabuf_textures: HashMap<DmaBufId, Weak<dyn Texture>>` with `BoundedLruCache::new(MAX_DMABUF_CACHE_ENTRIES)`, add `shm_textures: BoundedLruCache::new(MAX_SHM_CACHE_ENTRIES)`, and add `pending_shm_uploads: Vec<PendingShmUpload>`.
   - Helper `queue_shm_upload(&mut self, upload: PendingShmUpload)`: if `upload.full_upload`, retain away earlier `pending_shm_uploads` with the same `image`; push `upload`. Also prune dead weak entries when pushing (`u.texture.strong_count() > 0`).
   - Clear `pending_shm_uploads`, `shm_textures`, and `dmabuf_textures` in `Drop` (after waiting on `pending_frames` and clearing `pending_frames`) AND in `reap()` whenever `self.device.is_lost()`.
   - Override `test_import_dmabuf(&mut self, source: &DmaBuf)`: call `self.reap(); self.device.check_not_lost()?; let res = VulkanTexture::import_dmabuf(&self.device, source).map(drop); self.finish_result(res)` (never inserts into `dmabuf_textures`!).
   - Update `import_dmabuf` to use `self.dmabuf_textures` strong LRU cache.
   - Update `import_shm` to call `VulkanTexture::create_deferred_shm(&self.device, image)`, queue the `PendingShmUpload`, and return `Rc<dyn Texture>`.
   - Implement `cached_shm_revision`, `import_shm_cached`, `invalidate_shm`, `invalidate_dmabuf`:
     - `import_shm_cached`: call `self.reap(); self.device.check_not_lost()?;` first (matching `import_dmabuf`/`import_shm`). On cache hit with matching `(width, height, fourcc)`:
       - `None` -> update `revision`, return `Rc::clone(&entry.texture) as Rc<dyn Texture>`.
       - `Partial(rects)` -> clone `let tex = Rc::clone(&entry.texture);` (ending the mutable borrow on `self.shm_textures`!), call `let staged = self.finish_result(tex.stage_shm_subrects(&self.device, image, rects))?;`, if `Some(upload)` call `self.queue_shm_upload(upload)`, update `revision` via `if let Some(entry) = self.shm_textures.get_mut(&key) { entry.revision = revision; }`, and return `Ok(tex as Rc<dyn Texture>)`.
       - `Full` -> allocate fresh via `create_deferred_shm`, replace cache entry, queue upload.
     - `invalidate_shm`: remove from `shm_textures` and drop any matching dead uploads.
     - `invalidate_dmabuf`: remove from `dmabuf_textures`.
   - Pass `&mut self.pending_shm_uploads` into `draw::paint` from BOTH `render` (`:257, :268`) and `capture_transparent` (`:322`).

**Tests:**
- `src/render/vulkan/texture.rs`:
  - `pack_shm_subrects_clamps_aligns_offsets_and_copies_exact_subrect_rows`: verifies offset alignment (multiple of 16), exact packed row bytes from a strided image, and empty/out-of-bounds clamping.
- `src/render/vulkan/mod.rs`:
  - `vulkan_deferred_shm_partial_upload_and_explicit_sync_skip`: headless GPU test (skips cleanly if no Vulkan device) verifying `import_shm_cached` queues without blocking, renders partial sub-rect updates accurately after `render`, skips implicit sync when `explicit_sync: true`, and `test_import_dmabuf` / `invalidate_dmabuf` behave per D17.

**Done when:**
- `cargo fmt -- --check`
- `cargo test --bin tema -- render::vulkan`

**Commit:** `Add Vulkan strong dma-buf LRU cache, deferred partial SHM uploads, and explicit-sync skip`

---

## Phase M8a-P3c [PARALLEL] — AMDGPU Strong Dma-Buf LRU, In-Place Partial SHM Upload & Explicit-Sync Skip

**Goal:** Switch AMDGPU to a strong bounded-LRU dma-buf cache with non-caching `test_import_dmabuf`, add bounded-LRU cached SHM textures with race-free in-place linear BO partial sub-rect writes (fresh-BO fallback while in-flight), and skip implicit `DMA_BUF_SYNC_READ` on explicit-sync surfaces.

**Edit (disjoint from P3a and P3b):**
- `src/render/amdgpu/renderer.rs`
- `src/render/amdgpu/resources.rs`
- `src/render/amdgpu/compare_tests.rs`

**Contracts:**

```rust
// src/render/amdgpu/resources.rs:
/// Copy only the clamped damaged sub-rects from `image` into an existing linear `AmdGpuTexture`'s
/// CPU-mapped BO. Caller MUST ensure `Rc::strong_count == 1 && Rc::weak_count == 0` on both `tex`
/// and `tex.bo` (no in-flight `PendingFrame` or other holder reading the BO).
pub(crate) fn update_shm_texture_subrects(
    tex: &mut AmdGpuTexture,
    image: ShmImage<'_>,
    rects: &[RectI],
) -> Result<(), RendererError>

/// Pure row-copy helper shared by `update_shm_texture_subrects` and unit tests.
pub(crate) fn copy_shm_subrects_into_linear_slice(
    src: &[u8],
    src_stride: usize,
    width: i32,
    height: i32,
    bpp: usize,
    dst: &mut [u8],
    dst_stride: usize,
    rects: &[RectI],
) -> Result<(), RendererError>
```

```rust
// src/render/amdgpu/renderer.rs:
struct CachedAmdShm {
    texture: Rc<AmdGpuTexture>,
    revision: u64,
    width: i32,
    height: i32,
    fourcc: DrmFourcc,
}

// Fields on AmdGpuRenderer (after `pending_frames`/`pending_acquires` and BEFORE `ctx`):
dmabuf_textures: BoundedLruCache<DmaBufId, Rc<dyn Texture>>,
shm_textures: BoundedLruCache<ShmTextureKey, CachedAmdShm>,
```

**Steps:**
1. **`src/render/amdgpu/resources.rs` (`2-#2`, `3-#4`):**
   - Implement `copy_shm_subrects_into_linear_slice` (validates `width`/`height`/`bpp`/`src_stride`/`dst_stride`/slice lengths, clamps each rect to `(0, 0, width, height)`, skips empty rects, copies `rect.height` spans of `rect.width * bpp` bytes from `src[y * src_stride + x * bpp..]` to `dst[y * dst_stride + x * bpp..]`).
   - Implement `update_shm_texture_subrects(tex: &mut AmdGpuTexture, image: ShmImage<'_>, rects: &[RectI]) -> Result<(), RendererError>`:
     - Calls `parse_m3b_color_fourcc(image.fourcc)?` and `checked_rows(...)`, and verifies `tex.format == format && tex.surface.width == w && tex.surface.height == h` (returning `Err(RendererError::UploadFailed)` on mismatch).
     - Gets `&mut GpuBo` via `Rc::get_mut(&mut tex.bo).ok_or(RendererError::UploadFailed)?`, `dst = bo.as_mut_slice().ok_or(RendererError::UploadFailed)?`, `dst_stride = tex.surface.stride_bytes as usize`, and calls `copy_shm_subrects_into_linear_slice`.
2. **`src/render/amdgpu/renderer.rs` (`D17`, `3-#13`, `2-#2`, `3-#4`):**
   - Update `FrameResources::record_texture(&mut self, tex: &AmdGpuTexture, explicit_sync: bool)` (`renderer.rs:97–123`):
     - Always push `sampled_bos` and `foreign_read_bos`.
     - Only push `tex.dmabuf_fds` into `sampled_dmabuf_fds` when `!explicit_sync`!
     - Update caller at `renderer.rs:1240`: `resources.record_texture(tex, element.explicit_sync);`.
   - Replace `dmabuf_textures: HashMap<DmaBufId, Weak<dyn Texture>>` with `BoundedLruCache::new(MAX_DMABUF_CACHE_ENTRIES)` and add `shm_textures: BoundedLruCache::new(MAX_SHM_CACHE_ENTRIES)` (declared BEFORE `ctx`, cleared in `mark_device_lost` at `:247–257` and in `Drop` after waiting on `pending_frames`).
   - Override `test_import_dmabuf(&mut self, source: &DmaBuf)`: `self.ensure_not_lost()?; self.reap(); self.ensure_not_lost()?; import_dmabuf_texture(&self.ctx.device, source).map(drop)` (bypasses `dmabuf_textures` cache!).
   - Update `import_dmabuf` (`renderer.rs:349–362`) to use strong `BoundedLruCache`.
   - Implement `cached_shm_revision`, `import_shm_cached`, `invalidate_shm`, `invalidate_dmabuf`:
     - `import_shm_cached`: call `self.ensure_not_lost()?; self.reap(); self.ensure_not_lost()?;`.
       - If existing entry in `self.shm_textures.get_mut(&key)` matches `(image.width, image.height, image.fourcc)`:
         - `ShmUploadDamage::None`: update `entry.revision = revision`; return `Ok(Rc::clone(&entry.texture) as Rc<dyn Texture>)`.
         - `ShmUploadDamage::Partial(rects)`: if `Rc::strong_count(&entry.texture) == 1 && Rc::weak_count(&entry.texture) == 0 && Rc::strong_count(&entry.texture.bo) == 1 && Rc::weak_count(&entry.texture.bo) == 0`, call `update_shm_texture_subrects(Rc::get_mut(&mut entry.texture).unwrap(), image, rects)?`, update `entry.revision = revision`, return `Ok(Rc::clone(&entry.texture) as Rc<dyn Texture>)`. Otherwise (still referenced by an in-flight `PendingFrame`, another holder, or a `Weak` pointer), fall through to allocate a fresh linear BO via `import_shm_texture` and replace the cache entry (zero race, zero CPU stall!).
         - `ShmUploadDamage::Full`: fall through to `import_shm_texture` and replace the cache entry.
       - Miss / fallback / `Full`: call `import_shm_texture(&self.ctx.device, image)?`, wrap in `Rc::new`, insert `CachedAmdShm`, return `Ok(tex as Rc<dyn Texture>)`.
     - `invalidate_shm`: `self.shm_textures.remove(&key);`
     - `invalidate_dmabuf`: `self.dmabuf_textures.remove(&id);`
3. **`src/render/amdgpu/compare_tests.rs`:**
   - Update `live_conformance_dmabuf_cache_sync_and_ownership_guards` (`compare_tests.rs:480–501`): assert strong LRU persistence after local `Rc` drops (`assert!(weak.upgrade().is_some())`), then call `rig.amdgpu.invalidate_dmabuf(cache_dmabuf.id)` and assert `weak.upgrade().is_none()`, and re-import allocates a fresh texture!

**Tests:**
- `src/render/amdgpu/resources.rs`:
  - `copy_shm_subrects_into_linear_slice_updates_only_damaged_subrects_with_aligned_dst_stride`: verifies partial copy from packed/strided source into 256-byte-aligned linear destination leaves undamaged pixels untouched and updates exact sub-rects.
- `src/render/amdgpu/renderer.rs`:
  - `frame_resources_record_texture_skips_dmabuf_fds_on_explicit_sync`: verifies `record_texture(..., true)` keeps `sampled_dmabuf_fds` empty while `record_texture(..., false)` records them (note: if constructing `AmdGpuTexture` requires a real `GpuBo`, test via a pure helper `should_record_implicit_dmabuf_fds(explicit_sync: bool) -> bool` or in `compare_tests.rs`).

**Done when:**
- `cargo fmt -- --check`
- `cargo test --bin tema -- render::amdgpu`

**Commit:** `Add AMDGPU strong dma-buf LRU cache, in-place partial SHM uploads, and explicit-sync skip`
