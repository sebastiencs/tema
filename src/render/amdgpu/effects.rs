//! Visual effect preparation, rounded-rect mask uniforms, and multi-pass
//! format-aware Dual Kawase pyramid blur PM4 recording for [`super::AmdGpuRenderer`].

use std::{collections::HashMap, hash::Hash, rc::Rc};

use crate::{
    region::RectI,
    render::{
        blend::{padded_blur_rect, premul_color, shadow_coverage},
        visual::{
            blur_source_transform, shadow_geometry, BlurRegion, BlurVisualStyle, BorderGradient,
            DualKawasePlan, RoundedRing, ShadowVisualStyle,
        },
        EffectElement, RenderFrame, RendererError, TextureMask,
    },
    state::RootSurfaceClip,
    transform::{project_box, Mat3, OutputPresentationTransform},
};

use super::{
    descriptors::{
        build_cb_color0_linear, build_sq_img_rsrc_linear, build_sq_img_samp_2d, CbColorTargetRegs,
        LinearColorFormat, LinearSurfaceDesc, LinearTexFormat, SamplerFilter,
        GFX11_LINEAR_ALIGN_BYTES, GFX11_MAX_DIM,
    },
    device::AmdGpuDevice,
    memory::{BoDomain, GpuBo},
    pipeline::{
        emit_bind_color_target, emit_bind_shaders, emit_blend_mode, emit_draw_quad,
        emit_gs_user_data, emit_ps_user_data, emit_scissor, GpuShader, ScissorRect,
    },
    pm4::Pm4Builder,
    regs::BlendMode,
    renderer::{amdgpu_scissor, framebuffer_rect, mat3_columns},
    resources::TargetView,
    shaders_basic::{Basic3dContext, QuadVertexUniforms},
    shaders_effects::{
        BorderPsUniforms, DimPsUniforms, EffectShaders, KawasePsUniforms, MaskedTexturePsUniforms,
        ShadowPsUniforms,
    },
    va::VaZone,
};

pub(super) struct PreparedTexturedDraw {
    pub quad_ubo_va: u64,
    pub ps_ubo_va: Option<u64>,
    pub img_rsrc: [u32; 8],
    pub alpha: f32,
    pub scissors: Vec<ScissorRect>,
}

pub(super) struct PreparedColorTexturedDraw {
    pub shader: Rc<GpuShader>,
    pub quad_ubo_va: u64,
    pub ps_ubo_va: u64,
    pub img_rsrc: [u32; 8],
    pub scissors: Vec<ScissorRect>,
}

pub(super) struct PreparedEffectDraw {
    pub quad_ubo_va: u64,
    pub ps_ubo_va: u64,
    pub scissors: Vec<ScissorRect>,
}

pub(super) struct BlurSurfaceQuad {
    pub quad_ubo_va: u64,
    pub scissors: Vec<ScissorRect>,
}

pub(super) enum BlurCompositeKind {
    Masked { quad_ubo_va: u64, ps_ubo_va: u64, scissors: Vec<ScissorRect> },
    Surface { quads: Vec<BlurSurfaceQuad> },
}

pub(super) struct PreparedKawasePass {
    pub is_up: bool,
    pub src_rsrc: [u32; 8],
    pub dst_cb_regs: CbColorTargetRegs,
    pub dst_width: u32,
    pub dst_height: u32,
    pub ps_ubo_va: u64,
}

pub(super) struct PreparedBlurOp {
    pub bounds_width: u32,
    pub bounds_height: u32,
    pub alpha: f32,
    pub target_sample_rsrc: [u32; 8],
    pub copy_quad_ubo_va: u64,
    pub pass_quad_ubo_va: u64,
    pub input_cb_regs: CbColorTargetRegs,
    pub passes: Vec<PreparedKawasePass>,
    pub result_rsrc: [u32; 8],
    pub composite: BlurCompositeKind,
}

pub(super) enum RenderOp {
    Textured(PreparedTexturedDraw),
    ColorTextured(PreparedColorTexturedDraw),
    Border(PreparedEffectDraw),
    Shadow(PreparedEffectDraw),
    Dim(PreparedEffectDraw),
    Cutout(PreparedEffectDraw),
    Blur(PreparedBlurOp),
}

struct BlurScratchTarget {
    bo: GpuBo,
    width: u32,
    height: u32,
    cb_regs: CbColorTargetRegs,
    img_rsrc: [u32; 8],
}

pub(super) const UBO_SLAB_BYTES: u64 = 64 * 1024;
pub(super) const UBO_ALIGN_BYTES: u64 = 64;
pub(super) const MAX_FREE_UBO_SLABS: usize = 16;
pub(super) const MAX_BLUR_SCRATCH_POOL: usize = 16;

pub(super) fn align_ubo_cursor(cursor: usize) -> Option<usize> {
    let align = UBO_ALIGN_BYTES as usize;
    let rem = cursor % align;
    if rem == 0 {
        Some(cursor)
    } else {
        cursor.checked_add(align - rem)
    }
}

pub(super) struct UboArena {
    slabs: Vec<(GpuBo, u64, usize)>, // (bo, base_va, cursor)
}

impl UboArena {
    pub(super) fn new() -> Self {
        Self { slabs: Vec::new() }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.slabs.is_empty()
    }

    pub(super) fn alloc_bytes(
        &mut self,
        device: &Rc<AmdGpuDevice>,
        pool: &mut Vec<GpuBo>,
        bytes: &[u8],
        label: &str,
    ) -> Result<u64, RendererError> {
        if bytes.is_empty() {
            return Err(RendererError::RenderFailed);
        }
        if let Some((bo, base_va, cursor)) = self.slabs.last_mut() {
            if let Some(aligned) = align_ubo_cursor(*cursor) {
                if let Some(end) = aligned.checked_add(bytes.len()) {
                    if (end as u64) <= bo.size() {
                        if let Some(dst) = bo.as_mut_slice() {
                            if dst.len() >= end {
                                dst[aligned..end].copy_from_slice(bytes);
                                *cursor = end;
                                return Ok(*base_va + aligned as u64);
                            }
                        }
                    }
                }
            }
        }

        let needed = u64::try_from(bytes.len()).map_err(|_| RendererError::RenderFailed)?;
        let mut bo = if let Some(idx) = pool.iter().rposition(|bo| bo.size() >= needed) {
            pool.swap_remove(idx)
        } else {
            device
                .alloc_bo(
                    BoDomain::GttWriteCombined,
                    VaZone::Main,
                    needed.max(UBO_SLAB_BYTES),
                    256,
                    true,
                    false,
                )
                .map_err(|e| {
                    log::warn!("amdgpu {label} UBO slab allocation failed: {e}");
                    RendererError::RenderFailed
                })?
        };

        let base_va = bo.va().ok_or(RendererError::RenderFailed)?;
        let dst = bo.as_mut_slice().ok_or(RendererError::RenderFailed)?;
        if dst.len() < bytes.len() {
            return Err(RendererError::RenderFailed);
        }
        dst[..bytes.len()].copy_from_slice(bytes);
        self.slabs.push((bo, base_va, bytes.len()));
        Ok(base_va)
    }

    pub(super) fn into_slabs(self) -> Vec<GpuBo> {
        self.slabs.into_iter().map(|(bo, _, _)| bo).collect()
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) struct BlurScratchKey {
    pub(super) format: LinearColorFormat,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) iterations: u8,
}

pub(super) struct BlurScratchPyramid {
    pub(super) key: BlurScratchKey,
    levels: Vec<BlurScratchTarget>,
}

pub(super) struct BoundedKeyedPool<K, V> {
    entries: HashMap<K, Vec<V>>,
    total: usize,
    cap: usize,
}

impl<K: Eq + Hash + Copy, V> BoundedKeyedPool<K, V> {
    pub(super) fn new(cap: usize) -> Self {
        Self { entries: HashMap::new(), total: 0, cap }
    }

    pub(super) fn take(&mut self, key: &K) -> Option<V> {
        let bucket = self.entries.get_mut(key)?;
        let value = bucket.pop()?;
        if bucket.is_empty() {
            self.entries.remove(key);
        }
        self.total -= 1;
        Some(value)
    }

    pub(super) fn put(&mut self, key: K, value: V) {
        if self.cap == 0 {
            return;
        }
        while self.total >= self.cap {
            let Some(&evict_key) = self.entries.keys().next() else {
                break;
            };
            if let Some(bucket) = self.entries.get_mut(&evict_key) {
                bucket.pop();
                if bucket.is_empty() {
                    self.entries.remove(&evict_key);
                }
                self.total -= 1;
            }
        }
        self.entries.entry(key).or_default().push(value);
        self.total += 1;
    }

    pub(super) fn clear(&mut self) {
        self.entries.clear();
        self.total = 0;
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.total
    }
}

pub(super) struct BlurScratchPool(BoundedKeyedPool<BlurScratchKey, BlurScratchPyramid>);

impl Default for BlurScratchPool {
    fn default() -> Self {
        Self(BoundedKeyedPool::new(MAX_BLUR_SCRATCH_POOL))
    }
}

impl BlurScratchPool {
    pub(super) fn take(&mut self, key: BlurScratchKey) -> Option<BlurScratchPyramid> {
        self.0.take(&key)
    }

    pub(super) fn put(&mut self, pyramid: BlurScratchPyramid) {
        self.0.put(pyramid.key, pyramid);
    }

    pub(super) fn clear(&mut self) {
        self.0.clear();
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.0.len()
    }
}

fn rect_vec(rect: RectI) -> [f32; 4] {
    [rect.x as f32, rect.y as f32, rect.width as f32, rect.height as f32]
}

pub(super) fn make_quad_uniforms(
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    projection: Mat3,
    tex_transform: Mat3,
) -> QuadVertexUniforms {
    let proj_cols = mat3_columns(project_box(x, y, w, h, projection));
    let tex_cols = mat3_columns(tex_transform);
    QuadVertexUniforms {
        transform_c0: proj_cols[0],
        transform_c1: proj_cols[1],
        transform_c2: proj_cols[2],
        tex_c0: tex_cols[0],
        tex_c1: tex_cols[1],
        tex_c2: tex_cols[2],
        item_size: [w, h, 0.0, 0.0],
    }
}

pub(super) fn masked_texture_ps_uniforms(
    mask: &TextureMask,
    alpha: f32,
) -> MaskedTexturePsUniforms {
    let (clip_mode, outer_rect, inner_rect, radii_powers) = match mask {
        TextureMask::None => (0, [0.0; 4], [0.0; 4], [0.0, 0.0001, 0.0, 0.0001]),
        TextureMask::RoundedClip { clip } => (
            1,
            rect_vec(clip.outer_rect),
            [0.0; 4],
            [clip.corner_radius.max(0) as f32, clip.rounding_power.get().max(0.0001), 0.0, 0.0001],
        ),
        TextureMask::FrameRing { ring } => (
            2,
            rect_vec(ring.outer.outer_rect),
            rect_vec(ring.inner.outer_rect),
            [
                ring.outer.corner_radius.max(0) as f32,
                ring.outer.rounding_power.get().max(0.0001),
                ring.inner.corner_radius.max(0) as f32,
                ring.inner.rounding_power.get().max(0.0001),
            ],
        ),
        TextureMask::CornerRoundedClip { clip } => (
            3,
            rect_vec(clip.outer_rect),
            [0.0; 4],
            [clip.corner_radius.max(0) as f32, clip.rounding_power.get().max(0.0001), 0.0, 0.0001],
        ),
        TextureMask::RoundedClipUnderBorder { clip } => (
            4,
            rect_vec(clip.outer_rect),
            [0.0; 4],
            [clip.corner_radius.max(0) as f32, clip.rounding_power.get().max(0.0001), 0.0, 0.0001],
        ),
    };
    MaskedTexturePsUniforms {
        outer_rect,
        inner_rect,
        radii_powers,
        params: [alpha, 0.0, 0.0, 0.0],
        clip_mode_pad: [clip_mode, 0, 0, 0],
    }
}

pub(super) fn effect_scissors(
    target_w: i32,
    target_h: i32,
    frame: &RenderFrame<'_>,
    bounds: RectI,
) -> Option<Vec<ScissorRect>> {
    let output_bounds = RectI::new(0, 0, target_w, target_h)?;
    let mut clipped = frame.damage.clone();
    clipped.intersect_rect(output_bounds);
    clipped.intersect_rect(bounds);
    if clipped.is_empty() {
        return None;
    }
    let scissors = clipped
        .rects()
        .iter()
        .filter_map(|rect| framebuffer_rect(target_h, *rect, frame.presentation_transform))
        .filter_map(amdgpu_scissor)
        .collect::<Vec<_>>();
    if scissors.is_empty() {
        None
    } else {
        Some(scissors)
    }
}

pub(super) fn blur_snapshot_bounds_for_rect(
    target_w: i32,
    target_h: i32,
    reference: Option<(i32, i32)>,
    rect: RectI,
    style: BlurVisualStyle,
) -> Option<RectI> {
    let (reference_width, reference_height) = reference.unwrap_or((target_w, target_h));
    let reference_bounds = RectI::new(0, 0, reference_width, reference_height)?;
    let target_bounds = RectI::new(0, 0, target_w, target_h)?;
    let padded = padded_blur_rect(rect, style)?;
    padded
        .intersection(reference_bounds)?
        .intersection(target_bounds)
}

pub(super) fn blur_snapshot_bounds(
    target_w: i32,
    target_h: i32,
    reference: Option<(i32, i32)>,
    clip: RootSurfaceClip,
    style: BlurVisualStyle,
) -> Option<RectI> {
    blur_snapshot_bounds_for_rect(target_w, target_h, reference, clip.outer_rect, style)
}

pub(super) fn upload_ubo_bytes_with_va(
    device: &Rc<AmdGpuDevice>,
    ubo_arena: &mut UboArena,
    ubo_pool: &mut Vec<GpuBo>,
    bytes: &[u8],
    label: &str,
) -> Result<u64, RendererError> {
    ubo_arena.alloc_bytes(device, ubo_pool, bytes, label)
}

pub(super) fn upload_quad_ubo_with_va(
    device: &Rc<AmdGpuDevice>,
    ubo_arena: &mut UboArena,
    ubo_pool: &mut Vec<GpuBo>,
    ubo: &QuadVertexUniforms,
    label: &str,
) -> Result<u64, RendererError> {
    upload_ubo_bytes_with_va(device, ubo_arena, ubo_pool, &ubo.to_le_bytes(), label)
}

fn prepare_border(
    ctx: &Basic3dContext,
    target_w: i32,
    target_h: i32,
    projection: Mat3,
    frame: &RenderFrame<'_>,
    ring: RoundedRing,
    gradient: BorderGradient,
    alpha: u8,
    ubo_arena: &mut UboArena,
    ubo_pool: &mut Vec<GpuBo>,
) -> Result<Option<RenderOp>, RendererError> {
    let bounds = ring.outer.outer_rect;
    let Some(scissors) = effect_scissors(target_w, target_h, frame, bounds) else {
        return Ok(None);
    };
    let bw = bounds.width as f32;
    let bh = bounds.height as f32;
    let quad_ubo =
        make_quad_uniforms(bounds.x as f32, bounds.y as f32, bw, bh, projection, Mat3::identity());
    let quad_ubo_va =
        upload_quad_ubo_with_va(&ctx.device, ubo_arena, ubo_pool, &quad_ubo, "border quad")?;

    let angle_rad = (gradient.angle_degrees as f32).to_radians();
    let ps_ubo = BorderPsUniforms {
        outer_rect: [0.0, 0.0, bw, bh],
        inner_rect: [
            ring.inner.outer_rect.x.saturating_sub(bounds.x) as f32,
            ring.inner.outer_rect.y.saturating_sub(bounds.y) as f32,
            ring.inner.outer_rect.width as f32,
            ring.inner.outer_rect.height as f32,
        ],
        radii_powers: [
            ring.outer.corner_radius.max(0) as f32,
            ring.outer.rounding_power.get().max(0.0001),
            ring.inner.corner_radius.max(0) as f32,
            ring.inner.rounding_power.get().max(0.0001),
        ],
        gradient_start: premul_color(gradient.start_color, frame.linear_blend),
        gradient_end: premul_color(gradient.end_color, frame.linear_blend),
        item_and_dir: [bw.max(1.0), bh.max(1.0), angle_rad.cos(), angle_rad.sin()],
        alpha_pad: [f32::from(alpha) / 255.0, 0.0, 0.0, 0.0],
    };
    let ps_ubo_va = upload_ubo_bytes_with_va(
        &ctx.device,
        ubo_arena,
        ubo_pool,
        &ps_ubo.to_le_bytes(),
        "border ps",
    )?;

    Ok(Some(RenderOp::Border(PreparedEffectDraw { quad_ubo_va, ps_ubo_va, scissors })))
}

fn prepare_shadow(
    ctx: &Basic3dContext,
    target_w: i32,
    target_h: i32,
    projection: Mat3,
    frame: &RenderFrame<'_>,
    clip: RootSurfaceClip,
    style: ShadowVisualStyle,
    alpha: u8,
    ubo_arena: &mut UboArena,
    ubo_pool: &mut Vec<GpuBo>,
) -> Result<Option<RenderOp>, RendererError> {
    let Some(geom) = shadow_geometry(clip, style) else {
        return Ok(None);
    };
    let bounds = geom.bounds;
    let Some(scissors) = effect_scissors(target_w, target_h, frame, bounds) else {
        return Ok(None);
    };
    let bw = bounds.width as f32;
    let bh = bounds.height as f32;
    let quad_ubo =
        make_quad_uniforms(bounds.x as f32, bounds.y as f32, bw, bh, projection, Mat3::identity());
    let quad_ubo_va =
        upload_quad_ubo_with_va(&ctx.device, ubo_arena, ubo_pool, &quad_ubo, "shadow quad")?;

    let ps_ubo = ShadowPsUniforms {
        inner_rect: rect_vec(geom.inner_rect),
        shadow_color: shadow_coverage(style.color, alpha, frame.linear_blend),
        params: [
            clip.corner_radius.max(0) as f32,
            clip.rounding_power.get().max(0.0001),
            geom.shadow_range as f32,
            style.power.get(),
        ],
    };
    let ps_ubo_va = upload_ubo_bytes_with_va(
        &ctx.device,
        ubo_arena,
        ubo_pool,
        &ps_ubo.to_le_bytes(),
        "shadow ps",
    )?;

    Ok(Some(RenderOp::Shadow(PreparedEffectDraw { quad_ubo_va, ps_ubo_va, scissors })))
}

fn prepare_dim(
    ctx: &Basic3dContext,
    target_w: i32,
    target_h: i32,
    projection: Mat3,
    frame: &RenderFrame<'_>,
    clip: RootSurfaceClip,
    alpha: u8,
    ubo_arena: &mut UboArena,
    ubo_pool: &mut Vec<GpuBo>,
) -> Result<Option<RenderOp>, RendererError> {
    let bounds = clip.outer_rect;
    let Some(scissors) = effect_scissors(target_w, target_h, frame, bounds) else {
        return Ok(None);
    };
    let bw = bounds.width as f32;
    let bh = bounds.height as f32;
    let quad_ubo =
        make_quad_uniforms(bounds.x as f32, bounds.y as f32, bw, bh, projection, Mat3::identity());
    let quad_ubo_va =
        upload_quad_ubo_with_va(&ctx.device, ubo_arena, ubo_pool, &quad_ubo, "dim quad")?;

    let ps_ubo = DimPsUniforms {
        outer_rect: [0.0, 0.0, bw, bh],
        params: [
            clip.corner_radius.max(0) as f32,
            clip.rounding_power.get().max(0.0001),
            f32::from(alpha) / 255.0,
            0.0,
        ],
    };
    let ps_ubo_va = upload_ubo_bytes_with_va(
        &ctx.device,
        ubo_arena,
        ubo_pool,
        &ps_ubo.to_le_bytes(),
        "dim ps",
    )?;

    Ok(Some(RenderOp::Dim(PreparedEffectDraw { quad_ubo_va, ps_ubo_va, scissors })))
}

fn cutout_ps_uniforms(clip: RootSurfaceClip, grow_under_border: bool) -> DimPsUniforms {
    DimPsUniforms {
        outer_rect: [0.0, 0.0, clip.outer_rect.width as f32, clip.outer_rect.height as f32],
        params: [
            clip.corner_radius.max(0) as f32,
            clip.rounding_power.get().max(0.0001),
            1.0,
            if grow_under_border { 1.0 } else { 0.0 },
        ],
    }
}

fn prepare_cutout(
    ctx: &Basic3dContext,
    target_w: i32,
    target_h: i32,
    projection: Mat3,
    frame: &RenderFrame<'_>,
    clip: RootSurfaceClip,
    grow_under_border: bool,
    ubo_arena: &mut UboArena,
    ubo_pool: &mut Vec<GpuBo>,
) -> Result<Option<RenderOp>, RendererError> {
    let bounds = clip.outer_rect;
    let Some(scissors) = effect_scissors(target_w, target_h, frame, bounds) else {
        return Ok(None);
    };
    let bw = bounds.width as f32;
    let bh = bounds.height as f32;
    let quad_ubo =
        make_quad_uniforms(bounds.x as f32, bounds.y as f32, bw, bh, projection, Mat3::identity());
    let quad_ubo_va =
        upload_quad_ubo_with_va(&ctx.device, ubo_arena, ubo_pool, &quad_ubo, "cutout quad")?;

    let ps_ubo = cutout_ps_uniforms(clip, grow_under_border);
    let ps_ubo_va = upload_ubo_bytes_with_va(
        &ctx.device,
        ubo_arena,
        ubo_pool,
        &ps_ubo.to_le_bytes(),
        "cutout ps",
    )?;

    Ok(Some(RenderOp::Cutout(PreparedEffectDraw { quad_ubo_va, ps_ubo_va, scissors })))
}

fn allocate_blur_scratch(
    device: &Rc<AmdGpuDevice>,
    levels: &[(u32, u32)],
    format: LinearColorFormat,
) -> Result<Vec<BlurScratchTarget>, RendererError> {
    let bpp = format.bytes_per_pixel();
    let cb_and_sample_fmt =
        if format == LinearColorFormat::Xrgb8888 { LinearColorFormat::Argb8888 } else { format };

    let mut targets = Vec::with_capacity(levels.len());
    for &(width, height) in levels {
        if width == 0 || height == 0 || width > GFX11_MAX_DIM || height > GFX11_MAX_DIM {
            return Err(RendererError::RenderFailed);
        }
        let stride_u64 = u64::from(width)
            .checked_mul(u64::from(bpp))
            .ok_or(RendererError::RenderFailed)?
            .next_multiple_of(GFX11_LINEAR_ALIGN_BYTES);
        let stride_bytes = u32::try_from(stride_u64).map_err(|_| RendererError::RenderFailed)?;
        let size = u64::from(stride_bytes)
            .checked_mul(u64::from(height))
            .ok_or(RendererError::RenderFailed)?
            .max(4096);
        let bo = device
            .alloc_bo(BoDomain::Vram, VaZone::Main, size, GFX11_LINEAR_ALIGN_BYTES, false, false)
            .map_err(|e| {
                log::warn!("amdgpu blur scratch BO allocation failed: {e}");
                RendererError::RenderFailed
            })?;
        let va = bo.va().ok_or(RendererError::RenderFailed)?;
        let surface = LinearSurfaceDesc { va, width, height, stride_bytes };
        let cb_regs = build_cb_color0_linear(surface, cb_and_sample_fmt).map_err(|e| {
            log::warn!("amdgpu blur scratch CB descriptor failed: {e}");
            RendererError::RenderFailed
        })?;
        let img_rsrc = build_sq_img_rsrc_linear(surface, LinearTexFormat::Color(cb_and_sample_fmt))
            .map_err(|e| {
                log::warn!("amdgpu blur scratch SQ_IMG_RSRC failed: {e}");
                RendererError::RenderFailed
            })?;
        targets.push(BlurScratchTarget { bo, width, height, cb_regs, img_rsrc });
    }
    Ok(targets)
}

#[allow(clippy::too_many_arguments)]
fn prepare_blur_common(
    ctx: &Basic3dContext,
    target_view: &TargetView,
    frame: &RenderFrame<'_>,
    bounds: RectI,
    style: BlurVisualStyle,
    alpha: u8,
    composite: BlurCompositeKind,
    ubo_arena: &mut UboArena,
    ubo_pool: &mut Vec<GpuBo>,
    blur_pool: &mut BlurScratchPool,
    used_blurs: &mut Vec<BlurScratchPyramid>,
) -> Result<Option<RenderOp>, RendererError> {
    let tw = target_view.surface.width;
    let th = target_view.surface.height;
    let th_i32 = th as i32;
    let Some(copy_rect) = framebuffer_rect(th_i32, bounds, frame.presentation_transform) else {
        return Ok(None);
    };
    if amdgpu_scissor(copy_rect).is_none() {
        return Ok(None);
    }
    let bw = u32::try_from(bounds.width).map_err(|_| RendererError::RenderFailed)?;
    let bh = u32::try_from(bounds.height).map_err(|_| RendererError::RenderFailed)?;
    let Some(plan) = DualKawasePlan::new(bw, bh, style) else {
        return Ok(None);
    };

    let cb_and_sample_fmt = if target_view.format == LinearColorFormat::Xrgb8888 {
        LinearColorFormat::Argb8888
    } else {
        target_view.format
    };
    let key = BlurScratchKey {
        format: cb_and_sample_fmt,
        width: bw,
        height: bh,
        iterations: plan.iterations,
    };
    let pyramid = match blur_pool.take(key) {
        Some(pyramid) => pyramid,
        None => {
            let levels = allocate_blur_scratch(&ctx.device, &plan.levels, cb_and_sample_fmt)?;
            BlurScratchPyramid { key, levels }
        }
    };
    let target_sample_rsrc = target_view.sample_img_rsrc;

    let (tex_c1_y, tex_c2_y) = match frame.presentation_transform {
        OutputPresentationTransform::FlipY => {
            (copy_rect.height as f32 / th as f32, copy_rect.y as f32 / th as f32)
        }
        OutputPresentationTransform::Normal => (
            -(copy_rect.height as f32) / th as f32,
            (copy_rect.y + copy_rect.height) as f32 / th as f32,
        ),
    };
    let copy_quad_ubo = QuadVertexUniforms {
        transform_c0: [2.0, 0.0, 0.0, 0.0],
        transform_c1: [0.0, 2.0, 0.0, 0.0],
        transform_c2: [-1.0, -1.0, 0.0, 0.0],
        tex_c0: [copy_rect.width as f32 / tw as f32, 0.0, 0.0, 0.0],
        tex_c1: [0.0, tex_c1_y, 0.0, 0.0],
        tex_c2: [copy_rect.x as f32 / tw as f32, tex_c2_y, 0.0, 0.0],
        item_size: [copy_rect.width as f32, copy_rect.height as f32, 0.0, 0.0],
    };
    let copy_quad_ubo_va = upload_quad_ubo_with_va(
        &ctx.device,
        ubo_arena,
        ubo_pool,
        &copy_quad_ubo,
        "blur copy quad",
    )?;

    let pass_quad_ubo = QuadVertexUniforms::fullscreen();
    let pass_quad_ubo_va = upload_quad_ubo_with_va(
        &ctx.device,
        ubo_arena,
        ubo_pool,
        &pass_quad_ubo,
        "blur pass quad",
    )?;

    let mut passes = Vec::with_capacity(plan.passes.len());
    for pass in &plan.passes {
        let src_target = pyramid
            .levels
            .get(pass.src_level)
            .ok_or(RendererError::RenderFailed)?;
        let dst_target = pyramid
            .levels
            .get(pass.dst_level)
            .ok_or(RendererError::RenderFailed)?;
        let ps_ubo = KawasePsUniforms {
            scaled_halfpixel: [
                pass.halfpixel[0] * pass.offset,
                pass.halfpixel[1] * pass.offset,
                0.0,
                0.0,
            ],
        };
        let ps_ubo_va = upload_ubo_bytes_with_va(
            &ctx.device,
            ubo_arena,
            ubo_pool,
            &ps_ubo.to_le_bytes(),
            if pass.is_up { "kawase up ps" } else { "kawase down ps" },
        )?;
        passes.push(PreparedKawasePass {
            is_up: pass.is_up,
            src_rsrc: src_target.img_rsrc,
            dst_cb_regs: dst_target.cb_regs,
            dst_width: dst_target.width,
            dst_height: dst_target.height,
            ps_ubo_va,
        });
    }

    let base_level = pyramid.levels.first().ok_or(RendererError::RenderFailed)?;
    let input_cb_regs = base_level.cb_regs;
    let result_rsrc = base_level.img_rsrc;
    for level in &pyramid.levels {
        let _ = &level.bo;
    }
    used_blurs.push(pyramid);

    Ok(Some(RenderOp::Blur(PreparedBlurOp {
        bounds_width: bw,
        bounds_height: bh,
        alpha: f32::from(alpha) / 255.0,
        target_sample_rsrc,
        copy_quad_ubo_va,
        pass_quad_ubo_va,
        input_cb_regs,
        passes,
        result_rsrc,
        composite,
    })))
}

#[allow(clippy::too_many_arguments)]
fn prepare_window_blur(
    ctx: &Basic3dContext,
    target_view: &TargetView,
    projection: Mat3,
    frame: &RenderFrame<'_>,
    ring: RoundedRing,
    style: BlurVisualStyle,
    alpha: u8,
    ubo_arena: &mut UboArena,
    ubo_pool: &mut Vec<GpuBo>,
    blur_pool: &mut BlurScratchPool,
    used_blurs: &mut Vec<BlurScratchPyramid>,
) -> Result<Option<RenderOp>, RendererError> {
    let tw = target_view.surface.width as i32;
    let th = target_view.surface.height as i32;
    let Some(bounds) = blur_snapshot_bounds(tw, th, frame.blur_reference, ring.outer, style) else {
        return Ok(None);
    };
    let Some(visible_outer) = ring.outer.outer_rect.intersection(bounds) else {
        return Ok(None);
    };
    let Some(scissors) = effect_scissors(tw, th, frame, visible_outer) else {
        return Ok(None);
    };

    let translated_mask = TextureMask::FrameRing {
        ring: RoundedRing {
            outer: RootSurfaceClip::new(
                ring.outer
                    .outer_rect
                    .translate(bounds.x.saturating_neg(), bounds.y.saturating_neg()),
                ring.outer.corner_radius,
                ring.outer.rounding_power,
            ),
            inner: RootSurfaceClip::new(
                ring.inner
                    .outer_rect
                    .translate(bounds.x.saturating_neg(), bounds.y.saturating_neg()),
                ring.inner.corner_radius,
                ring.inner.rounding_power,
            ),
        },
    };
    let blur_alpha = f32::from(alpha) / 255.0;
    let quad_ubo = make_quad_uniforms(
        bounds.x as f32,
        bounds.y as f32,
        bounds.width as f32,
        bounds.height as f32,
        projection,
        Mat3::identity(),
    );
    let quad_ubo_va =
        upload_quad_ubo_with_va(&ctx.device, ubo_arena, ubo_pool, &quad_ubo, "window blur quad")?;
    let ps_ubo = masked_texture_ps_uniforms(&translated_mask, blur_alpha);
    let ps_ubo_va = upload_ubo_bytes_with_va(
        &ctx.device,
        ubo_arena,
        ubo_pool,
        &ps_ubo.to_le_bytes(),
        "window blur mask",
    )?;

    prepare_blur_common(
        ctx,
        target_view,
        frame,
        bounds,
        style,
        alpha,
        BlurCompositeKind::Masked { quad_ubo_va, ps_ubo_va, scissors },
        ubo_arena,
        ubo_pool,
        blur_pool,
        used_blurs,
    )
}

fn surviving_surface_blur_rects(
    target_w: i32,
    target_h: i32,
    frame: &RenderFrame<'_>,
    region: &BlurRegion,
    style: BlurVisualStyle,
) -> Option<(RectI, Vec<(RectI, Vec<ScissorRect>)>)> {
    let Some(bounds) = blur_snapshot_bounds_for_rect(
        target_w,
        target_h,
        frame.blur_reference,
        region.bounds,
        style,
    ) else {
        return None;
    };
    let mut surviving = Vec::new();
    for rect in region.rects.iter().copied() {
        let Some(rect) = rect
            .intersection(region.bounds)
            .and_then(|r| r.intersection(bounds))
        else {
            continue;
        };
        let Some(scissors) = effect_scissors(target_w, target_h, frame, rect) else {
            continue;
        };
        surviving.push((rect, scissors));
    }
    if surviving.is_empty() {
        None
    } else {
        Some((bounds, surviving))
    }
}

#[allow(clippy::too_many_arguments)]
fn prepare_surface_blur(
    ctx: &Basic3dContext,
    target_view: &TargetView,
    projection: Mat3,
    frame: &RenderFrame<'_>,
    region: &BlurRegion,
    style: BlurVisualStyle,
    alpha: u8,
    ubo_arena: &mut UboArena,
    ubo_pool: &mut Vec<GpuBo>,
    blur_pool: &mut BlurScratchPool,
    used_blurs: &mut Vec<BlurScratchPyramid>,
) -> Result<Option<RenderOp>, RendererError> {
    let tw = target_view.surface.width as i32;
    let th = target_view.surface.height as i32;
    let Some((bounds, surviving)) = surviving_surface_blur_rects(tw, th, frame, region, style)
    else {
        return Ok(None);
    };

    let mut quads = Vec::with_capacity(surviving.len());
    for (rect, scissors) in surviving {
        let quad_ubo = make_quad_uniforms(
            rect.x as f32,
            rect.y as f32,
            rect.width as f32,
            rect.height as f32,
            projection,
            blur_source_transform(bounds, rect),
        );
        let quad_ubo_va = upload_quad_ubo_with_va(
            &ctx.device,
            ubo_arena,
            ubo_pool,
            &quad_ubo,
            "surface blur quad",
        )?;
        quads.push(BlurSurfaceQuad { quad_ubo_va, scissors });
    }

    prepare_blur_common(
        ctx,
        target_view,
        frame,
        bounds,
        style,
        alpha,
        BlurCompositeKind::Surface { quads },
        ubo_arena,
        ubo_pool,
        blur_pool,
        used_blurs,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn prepare_effect(
    ctx: &Basic3dContext,
    target_view: &TargetView,
    projection: Mat3,
    frame: &RenderFrame<'_>,
    element: &EffectElement,
    ubo_arena: &mut UboArena,
    ubo_pool: &mut Vec<GpuBo>,
    blur_pool: &mut BlurScratchPool,
    used_blurs: &mut Vec<BlurScratchPyramid>,
) -> Result<Option<RenderOp>, RendererError> {
    let tw = target_view.surface.width as i32;
    let th = target_view.surface.height as i32;
    match element {
        EffectElement::WindowBorder { ring, gradient, alpha } => prepare_border(
            ctx, tw, th, projection, frame, *ring, *gradient, *alpha, ubo_arena, ubo_pool,
        ),
        EffectElement::WindowShadow { clip, style, alpha } => prepare_shadow(
            ctx, tw, th, projection, frame, *clip, *style, *alpha, ubo_arena, ubo_pool,
        ),
        EffectElement::DimOverlay { clip, alpha } => {
            prepare_dim(ctx, tw, th, projection, frame, *clip, *alpha, ubo_arena, ubo_pool)
        }
        EffectElement::TransparentCutout { clip, grow_under_border } => prepare_cutout(
            ctx,
            tw,
            th,
            projection,
            frame,
            *clip,
            *grow_under_border,
            ubo_arena,
            ubo_pool,
        ),
        EffectElement::WindowBlurBackdrop { ring, style, alpha } => prepare_window_blur(
            ctx,
            target_view,
            projection,
            frame,
            *ring,
            *style,
            *alpha,
            ubo_arena,
            ubo_pool,
            blur_pool,
            used_blurs,
        ),
        EffectElement::SurfaceBlurBackdrop { region, style, alpha } => prepare_surface_blur(
            ctx,
            target_view,
            projection,
            frame,
            region,
            *style,
            *alpha,
            ubo_arena,
            ubo_pool,
            blur_pool,
            used_blurs,
        ),
    }
}

pub(super) fn emit_gs_user_data_ubo(pm4: &mut Pm4Builder, attr_rsrc: &[u32; 4], ubo_va: u64) {
    emit_gs_user_data(
        pm4,
        0,
        &[
            attr_rsrc[0],
            attr_rsrc[1],
            attr_rsrc[2],
            attr_rsrc[3],
            ubo_va as u32,
            (ubo_va >> 32) as u32,
        ],
    );
}

pub(super) fn emit_ps_tex_user_data(
    pm4: &mut Pm4Builder,
    img_rsrc: &[u32; 8],
    samp: &[u32; 4],
    alpha: f32,
    force_opaque_alpha: u32,
) {
    let mut ps_data = [0u32; 14];
    ps_data[..8].copy_from_slice(img_rsrc);
    ps_data[8..12].copy_from_slice(samp);
    ps_data[12] = alpha.to_bits();
    ps_data[13] = force_opaque_alpha;
    emit_ps_user_data(pm4, 0, &ps_data);
}

pub(super) fn emit_ps_img_ubo_user_data(
    pm4: &mut Pm4Builder,
    img_rsrc: &[u32; 8],
    samp: &[u32; 4],
    ps_ubo_va: u64,
) {
    let mut ps_data = [0u32; 14];
    ps_data[..8].copy_from_slice(img_rsrc);
    ps_data[8..12].copy_from_slice(samp);
    ps_data[12] = ps_ubo_va as u32;
    ps_data[13] = (ps_ubo_va >> 32) as u32;
    emit_ps_user_data(pm4, 0, &ps_data);
}

pub(super) fn emit_blur_op(
    pm4: &mut Pm4Builder,
    ctx: &Basic3dContext,
    effect_shaders: &EffectShaders,
    target_view: &TargetView,
    op: &PreparedBlurOp,
) {
    let attr_rsrc = ctx.attr_ring.buf_rsrc();
    let tw = target_view.surface.width;
    let th = target_view.surface.height;
    let bw = op.bounds_width;
    let bh = op.bounds_height;
    let samp_nearest = build_sq_img_samp_2d(SamplerFilter::Nearest);
    let samp_linear = build_sq_img_samp_2d(SamplerFilter::Linear);

    // Flush prior draws on `target` to L2/VRAM before copying out.
    pm4.pws_cb_flush_and_wait(false, false);

    // Copy target[copy_rect] -> levels[0].
    emit_bind_color_target(pm4, &op.input_cb_regs, bw, bh);
    emit_bind_shaders(pm4, &ctx.gs_1_param, &ctx.ps_tex_fp16);
    emit_blend_mode(pm4, BlendMode::None);
    emit_gs_user_data_ubo(pm4, &attr_rsrc, op.copy_quad_ubo_va);
    emit_ps_tex_user_data(pm4, &op.target_sample_rsrc, &samp_nearest, 1.0, 0);
    emit_draw_quad(pm4);
    pm4.pws_cb_flush_and_wait(false, false);

    // Dual Kawase pyramid down/up passes.
    emit_blend_mode(pm4, BlendMode::None);
    emit_gs_user_data_ubo(pm4, &attr_rsrc, op.pass_quad_ubo_va);
    let mut bound_is_up: Option<bool> = None;
    for pass in &op.passes {
        if bound_is_up != Some(pass.is_up) {
            let ps = if pass.is_up {
                &effect_shaders.ps_kawase_up
            } else {
                &effect_shaders.ps_kawase_down
            };
            emit_bind_shaders(pm4, &ctx.gs_1_param, ps);
            bound_is_up = Some(pass.is_up);
        }
        emit_bind_color_target(pm4, &pass.dst_cb_regs, pass.dst_width, pass.dst_height);
        emit_ps_img_ubo_user_data(pm4, &pass.src_rsrc, &samp_linear, pass.ps_ubo_va);
        emit_draw_quad(pm4);
        pm4.pws_cb_flush_and_wait(false, false);
    }

    // Rebind target and composite levels[0].
    emit_bind_color_target(pm4, &target_view.cb_regs, tw, th);
    emit_blend_mode(pm4, BlendMode::Premultiplied);
    match &op.composite {
        BlurCompositeKind::Masked { quad_ubo_va, ps_ubo_va, scissors } => {
            emit_bind_shaders(pm4, &ctx.gs_1_param, &effect_shaders.ps_masked_tex);
            emit_gs_user_data_ubo(pm4, &attr_rsrc, *quad_ubo_va);
            emit_ps_img_ubo_user_data(pm4, &op.result_rsrc, &samp_linear, *ps_ubo_va);
            for &scissor in scissors {
                emit_scissor(pm4, scissor);
                emit_draw_quad(pm4);
            }
        }
        BlurCompositeKind::Surface { quads } => {
            emit_bind_shaders(pm4, &ctx.gs_1_param, &ctx.ps_tex_fp16);
            emit_ps_tex_user_data(pm4, &op.result_rsrc, &samp_linear, op.alpha, 0);
            for quad in quads {
                emit_gs_user_data_ubo(pm4, &attr_rsrc, quad.quad_ubo_va);
                for &scissor in &quad.scissors {
                    emit_scissor(pm4, scissor);
                    emit_draw_quad(pm4);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            config::RoundingPower,
            region::DamageRegion,
            render::{
                amdgpu::{
                    open_test_navi31,
                    resources::{create_offscreen_target, resolve_target},
                },
                OutputFrameRecipe, RenderSyncMode,
            },
            transform::output_projection,
        },
    };

    #[test]
    fn effects_mask_uniforms_and_blur_bounds_match_spec() {
        let power2 = RoundingPower::DEFAULT;
        let power3 = RoundingPower::sanitize(3.0);
        let outer = RectI::new(10, 20, 100, 80).expect("outer rect");
        let inner = RectI::new(14, 24, 92, 72).expect("inner rect");
        let clip = RootSurfaceClip::new(outer, 12, power2);
        let ring = RoundedRing {
            outer: RootSurfaceClip::new(outer, 14, power2),
            inner: RootSurfaceClip::new(inner, 10, power3),
        };

        let u0 = masked_texture_ps_uniforms(&TextureMask::None, 0.5);
        assert_eq!(u0.clip_mode_pad, [0, 0, 0, 0]);
        assert_eq!(u0.params, [0.5, 0.0, 0.0, 0.0]);

        let u1 = masked_texture_ps_uniforms(&TextureMask::RoundedClip { clip }, 0.75);
        assert_eq!(u1.clip_mode_pad, [1, 0, 0, 0]);
        assert_eq!(u1.outer_rect, [10.0, 20.0, 100.0, 80.0]);
        assert_eq!(u1.radii_powers, [12.0, power2.get(), 0.0, 0.0001]);
        assert_eq!(u1.params[0], 0.75);

        let u2 = masked_texture_ps_uniforms(&TextureMask::FrameRing { ring }, 1.0);
        assert_eq!(u2.clip_mode_pad, [2, 0, 0, 0]);
        assert_eq!(u2.outer_rect, [10.0, 20.0, 100.0, 80.0]);
        assert_eq!(u2.inner_rect, [14.0, 24.0, 92.0, 72.0]);
        assert_eq!(u2.radii_powers, [14.0, power2.get(), 10.0, power3.get()]);

        let u3 = masked_texture_ps_uniforms(&TextureMask::CornerRoundedClip { clip }, 0.25);
        assert_eq!(u3.clip_mode_pad, [3, 0, 0, 0]);
        assert_eq!(u3.outer_rect, [10.0, 20.0, 100.0, 80.0]);
        assert_eq!(u3.params[0], 0.25);

        let u4 = masked_texture_ps_uniforms(&TextureMask::RoundedClipUnderBorder { clip }, 0.8);
        assert_eq!(u4.clip_mode_pad, [4, 0, 0, 0]);
        assert_eq!(u4.outer_rect, [10.0, 20.0, 100.0, 80.0]);
        assert_eq!(u4.params[0], 0.8);

        // blur_snapshot_bounds clamping to blur_reference and target bounds:
        let style = BlurVisualStyle { radius: 4, passes: 2 }; // padding = 4 * 2 * 4 = 32
        let win_clip = RootSurfaceClip::new(RectI::new(10, 10, 40, 30).expect("win"), 0, power2);
        // Padded is (-22, -22, 104, 94) => x2=82, y2=72.
        // Clamped to blur_reference (60, 50) and target (100, 100) => (0, 0, 60, 50).
        assert_eq!(
            blur_snapshot_bounds(100, 100, Some((60, 50)), win_clip, style),
            Some(RectI::new(0, 0, 60, 50).expect("clamped ref"))
        );
        // When target is smaller than blur_reference:
        assert_eq!(
            blur_snapshot_bounds(45, 35, Some((200, 200)), win_clip, style),
            Some(RectI::new(0, 0, 45, 35).expect("clamped target"))
        );
        // Completely outside blur_reference -> None:
        let offscreen_clip =
            RootSurfaceClip::new(RectI::new(200, 200, 10, 10).expect("off"), 0, power2);
        assert_eq!(blur_snapshot_bounds(300, 300, Some((50, 50)), offscreen_clip, style), None);

        // SurfaceBlurBackdrop empty-scissor skip (both pure helper & full prepare_effect if GPU present):
        let region = BlurRegion {
            bounds: RectI::new(0, 0, 40, 40).expect("region bounds"),
            rects: Rc::from(vec![
                RectI::new(0, 0, 10, 10).expect("r1"),
                RectI::new(20, 20, 10, 10).expect("r2"),
            ]),
        };
        let disjoint_damage = DamageRegion::from_rect(RectI::new(10, 10, 10, 10).expect("gap"));
        let empty_recipe = OutputFrameRecipe { elements: Vec::new() };
        let frame = RenderFrame {
            recipe: &empty_recipe,
            damage: &disjoint_damage,
            preserve_contents: true,
            presentation_transform: OutputPresentationTransform::FlipY,
            sync_mode: RenderSyncMode::BlockingFinishFallback,
            clear_color: None,
            blur_reference: None,
            linear_blend: None,
            supersample: None,
            supersample_damage: None,
        };
        assert!(surviving_surface_blur_rects(64, 64, &frame, &region, style).is_none());

        // surviving_surface_blur_rects pads region.bounds by blur radius and clamps to blur_reference & target bounds:
        let padded_region = BlurRegion {
            bounds: RectI::new(10, 10, 30, 30).expect("padded region bounds"),
            rects: Rc::from(vec![
                RectI::new(10, 10, 10, 10).expect("r1"),
                RectI::new(25, 25, 10, 10).expect("r2"),
            ]),
        };
        let full_damage = DamageRegion::from_rect(RectI::new(0, 0, 100, 100).expect("full"));
        let ref_frame = RenderFrame {
            recipe: &empty_recipe,
            damage: &full_damage,
            preserve_contents: true,
            presentation_transform: OutputPresentationTransform::FlipY,
            sync_mode: RenderSyncMode::BlockingFinishFallback,
            clear_color: None,
            blur_reference: Some((55, 50)),
            linear_blend: None,
            supersample: None,
            supersample_damage: None,
        };
        let (surface_bounds, surviving) =
            surviving_surface_blur_rects(100, 100, &ref_frame, &padded_region, style)
                .expect("padded surface bounds");
        assert_eq!(surface_bounds, RectI::new(0, 0, 55, 50).expect("clamped surface bounds"));
        assert_eq!(surviving.len(), 2);
        let (target_clamped_bounds, _) =
            surviving_surface_blur_rects(45, 35, &ref_frame, &padded_region, style)
                .expect("target-clamped surface bounds");
        assert_eq!(
            target_clamped_bounds,
            RectI::new(0, 0, 45, 35).expect("clamped to target bounds")
        );

        if let Some(dev) = open_test_navi31() {
            let ctx = Basic3dContext::new(Rc::clone(&dev)).expect("Basic3dContext");
            let target = create_offscreen_target(&dev, 64, 64).expect("offscreen");
            let target_view = resolve_target(&target, dev.device_id(), RendererError::RenderFailed)
                .expect("resolve_target");
            let mut ubo_arena = UboArena::new();
            let mut ubo_pool = Vec::new();
            let mut blur_pool = BlurScratchPool::default();
            let mut used_blurs = Vec::new();
            let op = prepare_effect(
                &ctx,
                &target_view,
                output_projection(64.0, 64.0, OutputPresentationTransform::FlipY),
                &frame,
                &EffectElement::SurfaceBlurBackdrop { region, style, alpha: 255 },
                &mut ubo_arena,
                &mut ubo_pool,
                &mut blur_pool,
                &mut used_blurs,
            )
            .expect("prepare_effect");
            assert!(op.is_none());
            assert!(ubo_arena.is_empty());
            assert!(used_blurs.is_empty());
        }
    }

    #[test]
    fn align_ubo_cursor_rounds_up_to_64_bytes_and_rejects_overflow() {
        assert_eq!(align_ubo_cursor(0), Some(0));
        assert_eq!(align_ubo_cursor(1), Some(64));
        assert_eq!(align_ubo_cursor(63), Some(64));
        assert_eq!(align_ubo_cursor(64), Some(64));
        assert_eq!(align_ubo_cursor(65), Some(128));
        assert_eq!(align_ubo_cursor(112), Some(128));
        assert_eq!(align_ubo_cursor(usize::MAX - 63), Some(usize::MAX - 63));
        assert_eq!(align_ubo_cursor(usize::MAX - 62), None);
        assert_eq!(align_ubo_cursor(usize::MAX), None);
    }

    #[test]
    fn bounded_keyed_pool_respects_key_lookup_and_capacity_bound() {
        let k_argb_10 = BlurScratchKey {
            format: LinearColorFormat::Argb8888,
            width: 10,
            height: 20,
            iterations: 2,
        };
        let k_argb_10_iter3 = BlurScratchKey {
            format: LinearColorFormat::Argb8888,
            width: 10,
            height: 20,
            iterations: 3,
        };
        let k_argb_30 = BlurScratchKey {
            format: LinearColorFormat::Argb8888,
            width: 30,
            height: 40,
            iterations: 2,
        };
        let k_fp16_10 = BlurScratchKey {
            format: LinearColorFormat::Abgr16161616F,
            width: 10,
            height: 20,
            iterations: 2,
        };

        let mut pool: BoundedKeyedPool<BlurScratchKey, usize> = BoundedKeyedPool::new(2);
        assert_eq!(pool.len(), 0);
        assert_eq!(pool.take(&k_argb_10), None);

        pool.put(k_argb_10, 1);
        pool.put(k_argb_10, 2);
        assert_eq!(pool.len(), 2);
        assert_eq!(pool.take(&k_argb_10_iter3), None);
        assert_eq!(pool.take(&k_fp16_10), None);
        assert_eq!(pool.take(&k_argb_10), Some(2));
        assert_eq!(pool.len(), 1);

        // Inserting distinct key and exceeding cap evicts cleanly while keeping total <= cap.
        pool.put(k_argb_30, 3);
        assert_eq!(pool.len(), 2);
        pool.put(k_fp16_10, 4);
        assert_eq!(pool.len(), 2);
        assert_eq!(pool.take(&k_fp16_10), Some(4));
        assert_eq!(pool.len(), 1);

        pool.clear();
        assert_eq!(pool.len(), 0);
        assert_eq!(pool.take(&k_argb_10), None);
        assert_eq!(pool.take(&k_argb_30), None);
    }

    #[test]
    fn prepare_cutout_encodes_grow_flag_and_unit_alpha() {
        let power = RoundingPower::sanitize(3.0);
        let clip =
            RootSurfaceClip::new(RectI::new(12, 24, 320, 180).expect("cutout rect"), 14, power);

        let plain = cutout_ps_uniforms(clip, false);
        assert_eq!(plain.outer_rect, [0.0, 0.0, 320.0, 180.0]);
        assert_eq!(plain.params, [14.0, power.get(), 1.0, 0.0]);

        let grown = cutout_ps_uniforms(clip, true);
        assert_eq!(grown.outer_rect, [0.0, 0.0, 320.0, 180.0]);
        assert_eq!(grown.params, [14.0, power.get(), 1.0, 1.0]);

        let neg_radius_clip =
            RootSurfaceClip::new(RectI::new(0, 0, 64, 32).expect("neg radius rect"), -5, power);
        let clamped = cutout_ps_uniforms(neg_radius_clip, true);
        assert_eq!(clamped.outer_rect, [0.0, 0.0, 64.0, 32.0]);
        assert_eq!(clamped.params, [0.0, power.get(), 1.0, 1.0]);
    }
}
