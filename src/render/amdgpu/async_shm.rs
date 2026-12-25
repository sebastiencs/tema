//! AMDGPU double-buffered SHM slot tracking and async upload state.

#![cfg_attr(not(test), allow(dead_code))]

use std::os::fd::OwnedFd;

use crate::{
    kms::DrmFourcc,
    region::{DamageRegion, RectI, MAX_DAMAGE_RECTS},
    render::AsyncShmDamage,
};

use super::resources::AmdGpuTexture;

/// Abstraction over an AMDGPU async SHM BO target so the state machine (`AmdAsyncShmState<T>`)
/// can be unit-tested deterministically without a real AMDGPU render node.
pub(super) trait AsyncShmTarget {
    fn mapped_write_target(&self) -> Option<(*mut u8, usize, usize)>;
    fn unsignaled_gfx_use_fd(&self) -> std::io::Result<Option<OwnedFd>>;
}

impl AsyncShmTarget for AmdGpuTexture {
    fn mapped_write_target(&self) -> Option<(*mut u8, usize, usize)> {
        AmdGpuTexture::mapped_write_target(self)
    }

    fn unsignaled_gfx_use_fd(&self) -> std::io::Result<Option<OwnedFd>> {
        AmdGpuTexture::unsignaled_gfx_use_fd(self)
    }
}

/// Pure double-buffered damage tracker (generic over texture payload `T`).
#[derive(Debug)]
pub(super) struct DoubleBufferedSlot<T> {
    pub texture: Option<T>,
    pub width: i32,
    pub height: i32,
    pub fourcc: Option<DrmFourcc>,
    pub damage: DamageRegion,
    pub full_damage: bool,
}

impl<T> Default for DoubleBufferedSlot<T> {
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

#[derive(Debug)]
pub(super) struct DoubleBufferedShm<T> {
    pub front: DoubleBufferedSlot<T>,
    pub front_revision: u64,
    pub back: DoubleBufferedSlot<T>,
}

impl<T> Default for DoubleBufferedShm<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> DoubleBufferedShm<T> {
    pub(super) fn new() -> Self {
        Self {
            front: DoubleBufferedSlot::default(),
            front_revision: 0,
            back: DoubleBufferedSlot::default(),
        }
    }

    /// Compute the effective upload rects for `back` given incoming `(width, height, fourcc, damage)`,
    /// unioning onto `back.damage` (or promoting to full if `back` is missing / incompatible / already full).
    /// Returns `(needs_alloc, upload_rects)` where `upload_rects` is clamped to `0..width x 0..height`.
    pub(super) fn prepare_back_upload(
        &mut self,
        width: i32,
        height: i32,
        fourcc: DrmFourcc,
        damage: &AsyncShmDamage,
    ) -> (bool, Vec<RectI>) {
        let Some(bounds) = RectI::new(0, 0, width, height) else {
            return (false, Vec::new());
        };

        let compatible = self.back.texture.is_some()
            && self.back.width == width
            && self.back.height == height
            && self.back.fourcc == Some(fourcc);

        if !compatible {
            self.back.texture = None;
            self.back.width = width;
            self.back.height = height;
            self.back.fourcc = Some(fourcc);
            self.back.damage.clear();
            self.back.full_damage = true;
            return (true, vec![bounds]);
        }

        match damage {
            AsyncShmDamage::Full => {
                self.back.full_damage = true;
                self.back.damage.clear();
                (false, vec![bounds])
            }
            AsyncShmDamage::Partial(rects) => {
                if self.back.full_damage {
                    return (false, vec![bounds]);
                }
                if !self.back.damage.is_empty() {
                    self.back.damage.intersect_rect(bounds);
                }
                for rect in rects {
                    if let Some(clamped) = rect.intersection(bounds) {
                        if !clamped.is_empty() {
                            self.back.damage.add_rect_capped(clamped, MAX_DAMAGE_RECTS);
                        }
                    }
                }
                (false, self.back.damage.rects().to_vec())
            }
        }
    }

    /// Promote `back` to `front` on commit apply, stamp `revision` on `front`, clear the new
    /// `front`'s damage, and union `applied_damage` (or `full_damage`) onto the demoted `back`
    /// so the next commit targeting `back` never reverts pixels to an older frame.
    pub(super) fn commit_front(
        &mut self,
        revision: u64,
        applied_damage: &[RectI],
        full_damage: bool,
    ) {
        if self.back.texture.is_none() {
            return;
        }
        std::mem::swap(&mut self.front, &mut self.back);
        self.front_revision = revision;
        self.front.damage.clear();
        self.front.full_damage = false;

        if full_damage || self.back.texture.is_none() {
            self.back.full_damage = true;
            self.back.damage.clear();
        } else {
            for rect in applied_damage {
                self.back.damage.add_rect_capped(*rect, MAX_DAMAGE_RECTS);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn double_buffer_flip_accumulates_damage_onto_demoted_back() {
        let mut db = DoubleBufferedShm::<u32>::new();
        let bounds = RectI::new(0, 0, 100, 100).unwrap();

        // Commit 1 (full -> T1)
        let (needs_alloc, rects) =
            db.prepare_back_upload(100, 100, DrmFourcc::Argb8888, &AsyncShmDamage::Full);
        assert!(needs_alloc);
        assert_eq!(rects, vec![bounds]);
        db.back.texture = Some(1);
        db.back.damage.clear();
        db.back.full_damage = false;
        db.commit_front(1, &[], true);
        assert_eq!(db.front.texture, Some(1));
        assert_eq!(db.front_revision, 1);
        assert!(db.back.texture.is_none());

        // Commit 2 (partial D2 -> T2)
        let d2 = RectI::new(10, 10, 20, 20).unwrap();
        let (needs_alloc, rects) = db.prepare_back_upload(
            100,
            100,
            DrmFourcc::Argb8888,
            &AsyncShmDamage::Partial(vec![d2]),
        );
        assert!(needs_alloc);
        assert_eq!(rects, vec![bounds]);
        db.back.texture = Some(2);
        db.back.damage.clear();
        db.back.full_damage = false;
        db.commit_front(2, &[d2], false);
        assert_eq!(db.front.texture, Some(2));
        assert_eq!(db.front_revision, 2);
        assert_eq!(db.back.texture, Some(1));
        assert!(!db.back.full_damage);

        // Commit 3 (partial D3 -> T1): upload rects must include D2 U D3, not just D3.
        let d3 = RectI::new(50, 50, 15, 15).unwrap();
        let (needs_alloc, rects) = db.prepare_back_upload(
            100,
            100,
            DrmFourcc::Argb8888,
            &AsyncShmDamage::Partial(vec![d3]),
        );
        assert!(!needs_alloc);
        assert_eq!(db.back.texture, Some(1));

        let mut actual = DamageRegion::new();
        for rect in &rects {
            actual.add_rect(*rect);
        }
        let mut expected = DamageRegion::new();
        expected.add_rect(d2);
        expected.add_rect(d3);
        assert_eq!(actual, expected);
        assert_ne!(rects, vec![bounds]);
    }

    #[test]
    fn double_buffer_size_or_format_change_reallocates_and_marks_full() {
        let mut db = DoubleBufferedShm::<u32>::new();
        let bounds_100 = RectI::new(0, 0, 100, 100).unwrap();
        let d2 = RectI::new(10, 10, 20, 20).unwrap();
        let d3 = RectI::new(5, 5, 10, 10).unwrap();

        // Populate front = T2, back = T1 (100x100 Argb8888) with partial damage d2.
        db.prepare_back_upload(100, 100, DrmFourcc::Argb8888, &AsyncShmDamage::Full);
        db.back.texture = Some(1);
        db.back.damage.clear();
        db.back.full_damage = false;
        db.commit_front(1, &[], true);

        db.prepare_back_upload(100, 100, DrmFourcc::Argb8888, &AsyncShmDamage::Partial(vec![d2]));
        db.back.texture = Some(2);
        db.back.damage.clear();
        db.back.full_damage = false;
        db.commit_front(2, &[d2], false);
        assert_eq!(db.back.texture, Some(1));

        // Size change must reallocate back and require full upload.
        let bounds_120 = RectI::new(0, 0, 120, 100).unwrap();
        let (needs_alloc, rects) = db.prepare_back_upload(
            120,
            100,
            DrmFourcc::Argb8888,
            &AsyncShmDamage::Partial(vec![d3]),
        );
        assert!(needs_alloc);
        assert!(db.back.texture.is_none());
        assert!(db.back.full_damage);
        assert_eq!(rects, vec![bounds_120]);

        // Install T3 (120x100 Argb8888) and clear damage as if upload completed.
        db.back.texture = Some(3);
        db.back.damage.clear();
        db.back.full_damage = false;

        // Format change at same size must also reallocate back and require full upload.
        let (needs_alloc, rects) = db.prepare_back_upload(
            120,
            100,
            DrmFourcc::Xrgb8888,
            &AsyncShmDamage::Partial(vec![d3]),
        );
        assert!(needs_alloc);
        assert!(db.back.texture.is_none());
        assert!(db.back.full_damage);
        assert_eq!(rects, vec![bounds_120]);
        assert_ne!(bounds_100, bounds_120);
    }

    #[test]
    fn double_buffer_full_damage_promotes_back_to_full() {
        let mut db = DoubleBufferedShm::<u32>::new();
        let bounds = RectI::new(0, 0, 80, 60).unwrap();
        let d1 = RectI::new(0, 0, 10, 10).unwrap();
        let d2 = RectI::new(20, 20, 10, 10).unwrap();

        // Populate front = T2, back = T1.
        db.prepare_back_upload(80, 60, DrmFourcc::Argb8888, &AsyncShmDamage::Full);
        db.back.texture = Some(1);
        db.back.damage.clear();
        db.back.full_damage = false;
        db.commit_front(1, &[], true);

        db.prepare_back_upload(80, 60, DrmFourcc::Argb8888, &AsyncShmDamage::Full);
        db.back.texture = Some(2);
        db.back.damage.clear();
        db.back.full_damage = false;

        // Commit 2 applies partial d1 first, then commit_front with full_damage=true promotes demoted back to full.
        db.commit_front(2, &[d1], true);
        assert!(db.back.full_damage);
        assert!(db.back.damage.is_empty());

        // Subsequent partial upload on back must return full bounds.
        let (needs_alloc, rects) =
            db.prepare_back_upload(80, 60, DrmFourcc::Argb8888, &AsyncShmDamage::Partial(vec![d2]));
        assert!(!needs_alloc);
        assert_eq!(rects, vec![bounds]);

        // Reset back's full_damage with partial damage, then send AsyncShmDamage::Full.
        db.back.damage.clear();
        db.back.full_damage = false;
        let (needs_alloc, rects) =
            db.prepare_back_upload(80, 60, DrmFourcc::Argb8888, &AsyncShmDamage::Partial(vec![d1]));
        assert!(!needs_alloc);
        assert_eq!(rects, vec![d1]);

        let (needs_alloc, rects) =
            db.prepare_back_upload(80, 60, DrmFourcc::Argb8888, &AsyncShmDamage::Full);
        assert!(!needs_alloc);
        assert!(db.back.full_damage);
        assert!(db.back.damage.is_empty());
        assert_eq!(rects, vec![bounds]);
    }
}
