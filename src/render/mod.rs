pub(crate) mod amdgpu;
pub(crate) mod amdgpu_isa;
pub mod backend;
mod blend;
mod color_pipeline;
mod factory;
pub mod gles;
pub mod recipe;
mod shader_source;
pub(crate) mod single_pixel;
pub mod visual;
mod vulkan;

/// Color written into output pixels that no surface covers. `#282828`.
pub const OUTPUT_BACKGROUND: [f32; 4] = [40.0 / 255.0, 40.0 / 255.0, 40.0 / 255.0, 1.0];

#[cfg(test)]
pub(crate) mod mock;

pub(crate) use blend::padded_blur_rect;
pub use factory::create_renderer;

#[cfg(test)]
pub use {backend::inert_texture, visual::rounded_ring};

#[allow(unused_imports)]
pub use backend::{BoundedLruCache, MAX_DMABUF_CACHE_ENTRIES, MAX_SHM_CACHE_ENTRIES};

#[allow(unused_imports)]
pub(crate) use backend::{
    AsyncShmDamage, AsyncShmError, AsyncShmEvent, AsyncShmPending, AsyncShmStep,
    AsyncShmTransferId, AsyncShmUploadRequest,
};

#[allow(unused_imports)]
pub use visual::{DualKawasePass, DualKawasePlan};

pub use {
    backend::{
        FormatSupport, GpuSupersampleFrame, GraphicsApi, OffscreenTarget, RenderCompletion,
        RenderDeviceId, RenderFrame, RenderSyncMode, RenderTarget, Renderer, RendererCapabilities,
        RendererError, ShmImage, ShmTextureKey, ShmUploadDamage, SupersampleDamagePlan, Texture,
    },
    recipe::{
        effective_alpha, EffectElement, FrameElement, FramePhase, OutputFrameRecipe,
        TextureElement, TextureMask, TextureSource,
    },
    visual::{
        blur_source_transform, map_layout_rect, place_visual_frame, shadow_geometry, BlurRegion,
        BlurVisualStyle, BorderGradient, BorderVisualStyle, EffectColor, RectMapping,
        RootSurfaceVisualState, RoundedRing, ShadowVisualStyle, SurfaceEffectStyle, WindowClip,
        WindowRenderMapping,
    },
};

/// Effective frame damage clipped to `target_bounds`. When `preserve_contents` is false,
/// the entire target is cleared and must be repainted.
pub(crate) fn effective_frame_damage(
    damage: &crate::region::DamageRegion,
    target_bounds: crate::region::RectI,
    preserve_contents: bool,
) -> crate::region::DamageRegion {
    if !preserve_contents {
        return crate::region::DamageRegion::from_rect(target_bounds);
    }
    let mut clipped = damage.clone();
    clipped.intersect_rect(target_bounds);
    clipped.coalesce_extents(crate::region::MAX_DAMAGE_RECTS);
    clipped
}

/// True only when the target may be cleared unscissored: either contents are not preserved,
/// or `effective_damage` actually covers every pixel of `target_bounds` (not merely its
/// bounding box).
pub(crate) fn should_full_clear(
    effective_damage: &crate::region::DamageRegion,
    target_bounds: crate::region::RectI,
    preserve_contents: bool,
) -> bool {
    !preserve_contents || effective_damage.covers_rect(target_bounds)
}

/// Intersect frame damage with optional target bounds, element bounds, and the element's
/// own visible damage region. An empty `item_damage` stays empty (skipping fully occluded
/// items) rather than expanding to `item_bounds`.
pub(crate) fn clipped_element_damage(
    frame_damage: &crate::region::DamageRegion,
    target_bounds: Option<crate::region::RectI>,
    item_bounds: crate::region::RectI,
    item_damage: &crate::region::DamageRegion,
) -> crate::region::DamageRegion {
    if frame_damage.is_empty() || item_damage.is_empty() || item_bounds.is_empty() {
        return crate::region::DamageRegion::new();
    }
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
}

#[cfg(test)]
mod tests {
    use {
        super::{clipped_element_damage, effective_frame_damage, should_full_clear},
        crate::region::{DamageRegion, RectI},
    };

    #[test]
    fn effective_frame_damage_expands_to_target_when_not_preserving_contents() {
        let target_bounds = RectI::new(0, 0, 100, 100).unwrap();
        let partial = DamageRegion::from_rect(RectI::new(0, 0, 10, 10).unwrap());

        let effective_unpreserved = effective_frame_damage(&partial, target_bounds, false);
        assert_eq!(effective_unpreserved, DamageRegion::from_rect(target_bounds));
        assert!(should_full_clear(&effective_unpreserved, target_bounds, false));

        let mut corners = DamageRegion::new();
        corners.add_rect(RectI::new(0, 0, 10, 10).unwrap());
        corners.add_rect(RectI::new(90, 90, 10, 10).unwrap());
        assert_eq!(corners.extents(), Some(target_bounds));

        let effective_preserved = effective_frame_damage(&corners, target_bounds, true);
        assert!(!should_full_clear(&effective_preserved, target_bounds, true));
    }

    #[test]
    fn clipped_element_damage_skips_empty_and_intersects_non_convex_region() {
        let target_bounds = RectI::new(0, 0, 100, 100).unwrap();
        let item_bounds = RectI::new(0, 0, 100, 100).unwrap();
        let full_frame = DamageRegion::from_rect(target_bounds);
        let empty_damage = DamageRegion::new();

        assert!(clipped_element_damage(
            &full_frame,
            Some(target_bounds),
            item_bounds,
            &empty_damage
        )
        .is_empty());

        // L-shaped region covering (0,0)-(100,50) and (0,50)-(50,100), leaving (50,50)-(100,100) hollow.
        let mut l_shape = DamageRegion::new();
        l_shape.add_rect(RectI::new(0, 0, 100, 50).unwrap());
        l_shape.add_rect(RectI::new(0, 50, 50, 50).unwrap());
        let hollow_corner = DamageRegion::from_rect(RectI::new(60, 60, 20, 20).unwrap());

        assert!(clipped_element_damage(&hollow_corner, Some(target_bounds), item_bounds, &l_shape)
            .is_empty());
    }
}
