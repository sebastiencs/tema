//! Double-buffered Vulkan SHM slot tracking and staging `BufferImageCopy` builder.

use ash::vk;

use crate::{
    kms::DrmFourcc,
    region::{DamageRegion, RectI, MAX_DAMAGE_RECTS},
    render::AsyncShmDamage,
};

use super::texture::color_layers;

/// One slot (`front` or `back`) of a double-buffered SHM surface texture.
#[derive(Debug)]
pub(super) struct VulkanDoubleBufferedSlot<T> {
    pub texture: Option<T>,
    pub width: i32,
    pub height: i32,
    pub fourcc: Option<DrmFourcc>,
    pub damage: DamageRegion,
    pub full_damage: bool,
}

impl<T> Default for VulkanDoubleBufferedSlot<T> {
    fn default() -> Self {
        Self {
            texture: None,
            width: 0,
            height: 0,
            fourcc: None,
            damage: DamageRegion::new(),
            full_damage: true,
        }
    }
}

/// Pure double-buffered SHM slot tracker enforcing the B1 coherence invariant:
/// uploads target `back` with accumulated damage, and `commit_front` swaps `front` <-> `back`
/// while unioning the committed damage onto the newly demoted `back`.
#[derive(Debug)]
pub(super) struct VulkanDoubleBufferedShm<T> {
    pub front: VulkanDoubleBufferedSlot<T>,
    pub front_revision: u64,
    pub back: VulkanDoubleBufferedSlot<T>,
}

impl<T> Default for VulkanDoubleBufferedShm<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> VulkanDoubleBufferedShm<T> {
    pub(super) fn new() -> Self {
        Self {
            front: VulkanDoubleBufferedSlot::default(),
            front_revision: 0,
            back: VulkanDoubleBufferedSlot::default(),
        }
    }

    /// Prepare `back` for an upload of `(width, height, fourcc)` with `damage`.
    ///
    /// Unions incoming damage onto `back.damage`, or promotes to full damage if `back` is missing,
    /// has incompatible dimensions/format, or already requires full damage.
    /// Returns `(needs_alloc, upload_rects)` clamped to `0..width x 0..height`.
    pub(super) fn prepare_back_upload(
        &mut self,
        width: i32,
        height: i32,
        fourcc: DrmFourcc,
        damage: &AsyncShmDamage,
    ) -> (bool, Vec<RectI>) {
        let Some(full) = RectI::new(0, 0, width, height).filter(|r| !r.is_empty()) else {
            return (false, Vec::new());
        };
        let compatible = self.back.texture.is_some()
            && self.back.width == width
            && self.back.height == height
            && self.back.fourcc == Some(fourcc);
        let needs_alloc = !compatible;
        if needs_alloc {
            self.back.texture = None;
            self.back.width = width;
            self.back.height = height;
            self.back.fourcc = Some(fourcc);
            self.back.damage.clear();
            self.back.full_damage = true;
        }

        if self.back.full_damage || matches!(damage, AsyncShmDamage::Full) {
            self.back.full_damage = true;
            self.back.damage.clear();
            return (needs_alloc, vec![full]);
        }

        if let AsyncShmDamage::Partial(rects) = damage {
            for raw in rects {
                if let Some(clamped) = raw.intersection(full).filter(|r| !r.is_empty()) {
                    self.back.damage.add_rect_capped(clamped, MAX_DAMAGE_RECTS);
                }
            }
        }
        self.back.damage.intersect_rect(full);
        (needs_alloc, self.back.damage.rects().to_vec())
    }

    /// Clear `back`'s pending damage after an upload completes.
    pub(super) fn clear_back_damage(&mut self) {
        self.back.damage.clear();
        self.back.full_damage = false;
    }

    /// Drop `back`'s texture and mark it full-damage so a future upload reallocates cleanly.
    pub(super) fn invalidate_back(&mut self) {
        self.back.texture = None;
        self.back.damage.clear();
        self.back.full_damage = true;
    }

    /// Promote `back` to `front`, stamp `revision` on `front`, clear the new `front`'s damage,
    /// and union `applied_damage` (or `full_damage`) onto the demoted `back`.
    pub(super) fn commit_front(
        &mut self,
        revision: u64,
        applied_damage: &[RectI],
        full_damage: bool,
    ) {
        if self.back.texture.is_some() {
            std::mem::swap(&mut self.front, &mut self.back);
        }
        self.front_revision = revision;
        self.front.damage.clear();
        self.front.full_damage = false;

        if full_damage {
            self.back.full_damage = true;
            self.back.damage.clear();
        } else {
            for rect in applied_damage {
                if !rect.is_empty() {
                    self.back.damage.add_rect_capped(*rect, MAX_DAMAGE_RECTS);
                }
            }
        }
    }
}

/// Build `vk::BufferImageCopy` regions targeting a full-image-layout persistently-mapped staging
/// buffer with `staging_stride = (width * bpp).next_multiple_of(4)`.
pub(super) fn build_staging_copy_regions(
    width: i32,
    height: i32,
    staging_stride: usize,
    bpp: usize,
    rects: &[RectI],
) -> Vec<vk::BufferImageCopy> {
    if width <= 0 || height <= 0 || bpp == 0 {
        return Vec::new();
    }
    let Some(row_bytes) = (width as usize).checked_mul(bpp) else {
        return Vec::new();
    };
    if staging_stride < row_bytes {
        return Vec::new();
    }
    let Some(full) = RectI::new(0, 0, width, height).filter(|r| !r.is_empty()) else {
        return Vec::new();
    };
    let Ok(buffer_row_length) = u32::try_from(staging_stride / bpp) else {
        return Vec::new();
    };
    let buffer_image_height = height as u32;

    let mut regions = Vec::with_capacity(rects.len());
    for raw in rects {
        let Some(r) = raw.intersection(full).filter(|r| !r.is_empty()) else {
            continue;
        };
        let Some(y_off) = (r.y as usize).checked_mul(staging_stride) else {
            continue;
        };
        let Some(x_off) = (r.x as usize).checked_mul(bpp) else {
            continue;
        };
        let Some(buffer_offset) = y_off.checked_add(x_off) else {
            continue;
        };
        regions.push(
            vk::BufferImageCopy::default()
                .buffer_offset(buffer_offset as u64)
                .buffer_row_length(buffer_row_length)
                .buffer_image_height(buffer_image_height)
                .image_subresource(color_layers())
                .image_offset(vk::Offset3D { x: r.x, y: r.y, z: 0 })
                .image_extent(vk::Extent3D {
                    width: r.width as u32,
                    height: r.height as u32,
                    depth: 1,
                }),
        );
    }
    regions
}

#[cfg(test)]
mod tests {
    use ash::vk;

    use crate::{
        kms::DrmFourcc,
        region::{DamageRegion, RectI},
        render::AsyncShmDamage,
    };

    use super::{build_staging_copy_regions, VulkanDoubleBufferedShm};

    #[test]
    fn double_buffer_flip_accumulates_damage_onto_demoted_back() {
        let mut slots = VulkanDoubleBufferedShm::<&'static str>::new();

        // Commit 1: full upload into T1.
        let (needs_alloc, rects) =
            slots.prepare_back_upload(100, 100, DrmFourcc::Argb8888, &AsyncShmDamage::Full);
        assert!(needs_alloc);
        assert_eq!(rects, vec![RectI::new(0, 0, 100, 100).unwrap()]);
        slots.back.texture = Some("T1");
        slots.clear_back_damage();
        slots.commit_front(1, &[], true);
        assert_eq!(slots.front.texture, Some("T1"));
        assert_eq!(slots.front_revision, 1);
        assert_eq!(slots.back.texture, None);
        assert!(slots.back.full_damage);

        // Commit 2: partial damage D2, but back is unallocated so it allocates T2 and uploads full.
        let d2 = RectI::new(10, 12, 20, 15).unwrap();
        let (needs_alloc, rects) = slots.prepare_back_upload(
            100,
            100,
            DrmFourcc::Argb8888,
            &AsyncShmDamage::Partial(vec![d2]),
        );
        assert!(needs_alloc);
        assert_eq!(rects, vec![RectI::new(0, 0, 100, 100).unwrap()]);
        slots.back.texture = Some("T2");
        slots.clear_back_damage();
        slots.commit_front(2, &[d2], false);
        assert_eq!(slots.front.texture, Some("T2"));
        assert_eq!(slots.front_revision, 2);
        assert_eq!(slots.back.texture, Some("T1"));
        assert!(!slots.back.full_damage);

        // Commit 3: partial damage D3 targeting demoted T1 must upload D2 U D3.
        let d3 = RectI::new(50, 60, 10, 10).unwrap();
        let (needs_alloc, rects) = slots.prepare_back_upload(
            100,
            100,
            DrmFourcc::Argb8888,
            &AsyncShmDamage::Partial(vec![d3]),
        );
        assert!(!needs_alloc);
        let mut expected = DamageRegion::new();
        expected.add_rect(d2);
        expected.add_rect(d3);
        assert_eq!(rects, expected.rects());
        slots.clear_back_damage();
        slots.commit_front(3, &[d3], false);
        assert_eq!(slots.front.texture, Some("T1"));
        assert_eq!(slots.front_revision, 3);
        assert_eq!(slots.back.texture, Some("T2"));

        // Size change on next commit reallocates T2 and resets to full damage.
        let d4 = RectI::new(0, 0, 8, 8).unwrap();
        let (needs_alloc, rects) = slots.prepare_back_upload(
            120,
            80,
            DrmFourcc::Argb8888,
            &AsyncShmDamage::Partial(vec![d4]),
        );
        assert!(needs_alloc);
        assert_eq!(rects, vec![RectI::new(0, 0, 120, 80).unwrap()]);
        assert_eq!(slots.back.texture, None);
    }

    #[test]
    fn build_staging_copy_regions_computes_aligned_offsets_and_extents() {
        let width = 17;
        let height = 10;
        let bpp = 4;
        let staging_stride = (width as usize * bpp).next_multiple_of(4);
        assert_eq!(staging_stride, 68);

        let rects = [
            // Out-of-bounds: skipped.
            RectI::new(20, 0, 4, 4).unwrap(),
            // Empty: skipped.
            RectI::new(1, 1, 0, 3).unwrap(),
            // Clamped from (-2, 3, 6, 4) -> (0, 3, 4, 4).
            RectI::new(-2, 3, 6, 4).unwrap(),
            // Clamped from (12, 7, 10, 10) -> (12, 7, 5, 3).
            RectI::new(12, 7, 10, 10).unwrap(),
        ];

        let regions = build_staging_copy_regions(width, height, staging_stride, bpp, &rects);
        assert_eq!(regions.len(), 2);

        assert_eq!(regions[0].buffer_offset, (3 * staging_stride) as u64);
        assert_eq!(regions[0].buffer_offset % 4, 0);
        assert_eq!(regions[0].buffer_offset % bpp as u64, 0);
        assert_eq!(regions[0].buffer_row_length, 17);
        assert_eq!(regions[0].buffer_image_height, 10);
        assert_eq!(regions[0].image_offset, vk::Offset3D { x: 0, y: 3, z: 0 });
        assert_eq!(regions[0].image_extent, vk::Extent3D { width: 4, height: 4, depth: 1 });

        assert_eq!(regions[1].buffer_offset, (7 * staging_stride + 12 * bpp) as u64);
        assert_eq!(regions[1].buffer_offset % 4, 0);
        assert_eq!(regions[1].buffer_offset % bpp as u64, 0);
        assert_eq!(regions[1].buffer_row_length, 17);
        assert_eq!(regions[1].buffer_image_height, 10);
        assert_eq!(regions[1].image_offset, vk::Offset3D { x: 12, y: 7, z: 0 });
        assert_eq!(regions[1].image_extent, vk::Extent3D { width: 5, height: 3, depth: 1 });
    }
}
