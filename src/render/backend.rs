//! Renderer boundary shared by the OpenGL and Vulkan backends.
//!
//! GLES implements this contract on [`crate::render::gles::GlesRenderer`]. Callers
//! outside that module draw, import, and read back through [`Renderer`].
//! Recipe textures are [`Texture`] handles. A GLES texture records the DRM device
//! that created it, and that backend rejects a handle from another device.
//!
//! An acquire fence is waited on separately from dma-buf import. Direct scanout
//! passes that fence to KMS and does not wait in the renderer.

use std::{
    any::Any,
    fmt::Debug,
    os::fd::OwnedFd,
    rc::Rc,
    sync::atomic::{AtomicU64, Ordering},
};

use crate::{
    dmabuf::{DmaBuf, DmaBufId},
    kms::DrmFourcc,
    region::{DamageRegion, RectI},
    render::{FrameElement, OutputFrameRecipe},
    sync::AcquireSync,
    transform::OutputPresentationTransform,
};

pub const MAX_DMABUF_CACHE_ENTRIES: usize = 256;
pub const MAX_SHM_CACHE_ENTRIES: usize = 128;

/// Monotonic per-surface key for cached SHM textures across renderers.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ShmTextureKey(pub u64);

impl ShmTextureKey {
    pub fn next() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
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

/// Unique non-zero identifier for one in-flight async SHM upload, assigned by `AsyncShmDriver`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub(crate) struct AsyncShmTransferId(pub(crate) u64);

/// Damage specification for an async SHM upload request (owned, no lifetimes).
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum AsyncShmDamage {
    Full,
    Partial(Vec<RectI>),
}

/// Owned input to [`Renderer::begin_async_shm_upload`].
#[derive(Debug)]
pub(crate) struct AsyncShmUploadRequest {
    pub key: ShmTextureKey,
    /// Device tag (`drm_cpu_tag(drm_id)`) to attach to any [`ShmCopyJob`] emitted by the backend.
    pub tag: u64,
    pub desc: crate::buffer_content::ShmReadDesc,
    pub fourcc: DrmFourcc,
    pub damage: AsyncShmDamage,
    pub udmabuf: Option<crate::buffer_content::ShmUdmabuf>,
}

/// Wait tokens returned by a backend step. At least one field must be `Some`.
#[derive(Debug)]
pub(crate) struct AsyncShmPending {
    /// A `sync_file` fd for the driver to poll via `IoUringAction::Poll`.
    pub sync_file: Option<std::os::fd::OwnedFd>,
    /// A CPU copy/`pread` job for the driver to submit to `CpuWorker`.
    pub cpu_job: Option<crate::cpu_worker::ShmCopyJob>,
}

/// Failure category for an async SHM upload.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AsyncShmError {
    /// Client's unsealed SHM file was truncated; caller should disconnect with `wl_shm.invalid_fd`.
    Truncated,
    /// GPU device was lost; caller should follow existing device-loss handling.
    DeviceLost,
    /// Non-fatal upload/import failure (invalid geometry, allocation failure, I/O error).
    UploadFailed,
}

/// Output of [`Renderer::begin_async_shm_upload`] or [`Renderer::advance_async_shm_upload`].
#[derive(Debug)]
pub(crate) enum AsyncShmStep {
    /// Upload completed (or was a no-op / immediate zero-copy).
    Ready,
    /// Backend is waiting on one or two newly armed async operations.
    Pending(AsyncShmPending),
    /// Backend is still waiting on an already-armed sibling wait (e.g., `SyncFile` finished
    /// while a parallel `CpuJob` is still running); driver arms no new wait.
    Waiting,
    /// Upload failed.
    Failed(AsyncShmError),
}

/// Completion event delivered by `AsyncShmDriver` to [`Renderer::advance_async_shm_upload`].
#[derive(Debug)]
pub(crate) enum AsyncShmEvent {
    SyncFileReady { ok: bool },
    CpuJobDone(crate::cpu_worker::CpuJobOutcome),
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
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            clock: 0,
            entries: std::collections::HashMap::with_capacity(capacity),
        }
    }

    fn next_tick(&mut self) -> u64 {
        self.clock = self.clock.saturating_add(1);
        self.clock
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    pub fn peek(&self, key: &K) -> Option<&V> {
        self.entries.get(key).map(|(v, _)| v)
    }

    pub fn get(&mut self, key: &K) -> Option<&V> {
        if !self.entries.contains_key(key) {
            return None;
        }
        let tick = self.next_tick();
        self.entries.get_mut(key).map(|(v, t)| {
            *t = tick;
            &*v
        })
    }

    pub fn get_mut(&mut self, key: &K) -> Option<&mut V> {
        if !self.entries.contains_key(key) {
            return None;
        }
        let tick = self.next_tick();
        self.entries.get_mut(key).map(|(v, t)| {
            *t = tick;
            v
        })
    }

    pub fn remove(&mut self, key: &K) -> Option<V> {
        self.entries.remove(key).map(|(v, _)| v)
    }

    pub fn insert(&mut self, key: K, value: V) -> Option<V> {
        if self.capacity == 0 {
            return None;
        }
        if !self.entries.contains_key(&key) && self.entries.len() >= self.capacity {
            if let Some(lru_key) = self
                .entries
                .iter()
                .min_by_key(|(_, (_, tick))| *tick)
                .map(|(k, _)| *k)
            {
                self.entries.remove(&lru_key);
            }
        }
        let tick = self.next_tick();
        self.entries.insert(key, (value, tick)).map(|(v, _)| v)
    }
}

/// Identifies the DRM device whose renderer created a texture.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RenderDeviceId(u64);

impl RenderDeviceId {
    pub(crate) fn next() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GraphicsApi {
    OpenGl,
    Vulkan,
    AmdGpu,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RenderSyncMode {
    ExplicitInFence,
    BlockingFinishFallback,
}

#[derive(Debug)]
pub struct RenderCompletion {
    pub in_fence_fd: Option<OwnedFd>,
    pub used_blocking_fallback: bool,
}

impl RenderCompletion {
    pub(crate) fn explicit(in_fence_fd: OwnedFd) -> Self {
        Self {
            in_fence_fd: Some(in_fence_fd),
            used_blocking_fallback: false,
        }
    }

    pub(crate) fn blocking_fallback() -> Self {
        Self { in_fence_fd: None, used_blocking_fallback: true }
    }
}

/// One DRM format and the modifiers a backend can sample or render.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FormatSupport {
    pub fourcc: DrmFourcc,
    pub modifiers: Vec<u64>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RendererCapabilities {
    /// Formats that can be sampled from a client buffer.
    pub sample_formats: Vec<FormatSupport>,
    /// Formats that can be rendered into an output buffer.
    pub render_formats: Vec<FormatSupport>,
    pub explicit_sync: bool,
    /// Maximum 2D render target / texture dimension in pixels (`0` if unknown).
    pub max_render_target_size: u32,
    /// Whether the renderer supports linear-light two-pass FP16 GPU downsampling (`gpu-2pass`).
    pub supports_gpu_supersample: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum RendererError {
    #[error("format or modifier is not supported")]
    UnsupportedFormat,
    #[error("buffer import failed")]
    ImportFailed,
    #[error("pixel upload failed")]
    UploadFailed,
    #[error("render target creation failed")]
    TargetFailed,
    #[error("render failed")]
    RenderFailed,
    #[error("readback failed")]
    ReadbackFailed,
    #[error("acquire wait failed")]
    AcquireWaitFailed,
    #[error("fence wait failed")]
    FenceWaitFailed,
    #[error("renderer device lost")]
    DeviceLost,
    #[error("not implemented: {0}")]
    NotImplemented(&'static str),
}

/// Backend-owned image. Sampling stays inside the renderer that created it.
pub trait Texture: Debug + Any {
    /// Dropping the texture deletes a GPU object, so its device context must be current.
    fn requires_device_context_on_drop(&self) -> bool {
        false
    }

    /// The format has no alpha channel. GLES must sample alpha as 1. Vulkan already does.
    fn samples_as_opaque(&self) -> bool {
        false
    }

    /// `0` is one RGBA texture. `1` is NV12 and `2` is P010, both BT.709 limited.
    fn yuv_mode(&self) -> u32 {
        0
    }

    /// Luma size in pixels. Used to site the chroma sample.
    fn yuv_size(&self) -> [f32; 2] {
        [0.0, 0.0]
    }
}

/// GPU-free texture for tests that build recipes without rendering.
#[derive(Debug)]
pub struct InertTexture;

impl Texture for InertTexture {}

pub fn inert_texture() -> Rc<dyn Texture> {
    Rc::new(InertTexture)
}

/// Color target for an output or an offscreen image.
pub trait RenderTarget: Debug {
    fn as_any(&self) -> &dyn Any;
    fn as_any_mut(&mut self) -> &mut dyn Any;
    fn width(&self) -> i32;
    fn height(&self) -> i32;

    /// Release transient per-target scratch allocations (e.g. linear-blend FBOs).
    fn trim_caches(&mut self) {}
}

/// Offscreen color target. It is not a KMS buffer.
pub trait OffscreenTarget: RenderTarget {}

/// Shared-memory image copied into a renderer texture.
///
/// `bytes` uses the layout described by `fourcc` and `stride`. It is not
/// necessarily tightly packed or DRM `ARGB8888`.
pub struct ShmImage<'a> {
    pub bytes: &'a [u8],
    pub width: i32,
    pub height: i32,
    pub stride: usize,
    pub fourcc: DrmFourcc,
}

/// Parameters for linear-light two-pass separable GPU downsampling (`gpu-2pass`).
///
/// The scene recipe and `damage` are expressed in `(render_width, render_height)` pixels
/// (`2x` logical); the renderer composites into an FP16 linear target of that size, runs
/// a horizontal + vertical separable filter, and encodes `output_tf` into the physical
/// `RenderTarget`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GpuSupersampleFrame {
    pub render_width: i32,
    pub render_height: i32,
    pub filter: crate::config::SupersampleFilter,
    pub output_tf: crate::color::TransferFunction,
}

/// 1D separable reconstruction kernel weight for distance `x` (support `|x| < 2.0`).
/// Starts with `let x = x.abs();` so negative distances are handled identically.
pub fn supersample_kernel_weight(filter: crate::config::SupersampleFilter, x: f32) -> f32 {
    let x = x.abs();
    match filter {
        crate::config::SupersampleFilter::Catmull => {
            if x < 1.0 {
                1.5 * x * x * x - 2.5 * x * x + 1.0
            } else if x < 2.0 {
                -0.5 * x * x * x + 2.5 * x * x - 4.0 * x + 2.0
            } else {
                0.0
            }
        }
        crate::config::SupersampleFilter::Mitchell => {
            if x < 1.0 {
                (7.0 * x * x * x - 12.0 * x * x + 16.0 / 3.0) / 6.0
            } else if x < 2.0 {
                (-7.0 / 3.0 * x * x * x + 12.0 * x * x - 20.0 * x + 32.0 / 3.0) / 6.0
            } else {
                0.0
            }
        }
        crate::config::SupersampleFilter::Lanczos2 => {
            if x < 1e-5 {
                1.0
            } else if x < 2.0 {
                let sinc = |t: f32| {
                    let pt = std::f32::consts::PI * t;
                    pt.sin() / pt
                };
                sinc(x) * sinc(x * 0.5)
            } else {
                0.0
            }
        }
    }
}

/// Exact damage regions for two-pass GPU supersampling (Catmull/Mitchell/Lanczos2,
/// 8-tap `i ∈ [-3, 4]` shader loop, support `|x| < 2.0`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SupersampleDamagePlan {
    /// Physical output damage (`[0, phys_w] × [0, phys_h]`) for Pass 3 and KMS `FB_DAMAGE_CLIPS`.
    pub phys_damage: DamageRegion,
    /// Horizontal-pass damage (`[0, phys_w] × [0, render_h]`) for Pass 2 (`horiz_image`).
    pub horiz_damage: DamageRegion,
    /// Backward-expanded 2× source damage (`[0, render_w] × [0, render_h]`) for Pass 1 (`full_image`).
    pub scene_damage: DamageRegion,
}

/// Computes forward/backward filter-halo damage regions for two-pass GPU supersampling.
pub fn supersample_damage_plan(
    accumulated_2x: &DamageRegion,
    render_size: (i32, i32),
    phys_size: (i32, i32),
) -> SupersampleDamagePlan {
    let (render_w, render_h) = render_size;
    let (phys_w, phys_h) = phys_size;
    let mut phys_damage = DamageRegion::new();
    let mut horiz_damage = DamageRegion::new();
    let mut scene_damage = DamageRegion::new();
    if render_w <= 0 || render_h <= 0 || phys_w <= 0 || phys_h <= 0 {
        return SupersampleDamagePlan { phys_damage, horiz_damage, scene_damage };
    }

    for &r in accumulated_2x.rects() {
        // Forward 2× -> physical (±2 px halo).
        let px1 =
            ((r.x as i64 * phys_w as i64).div_euclid(render_w as i64) as i32 - 2).clamp(0, phys_w);
        let py1 =
            ((r.y as i64 * phys_h as i64).div_euclid(render_h as i64) as i32 - 2).clamp(0, phys_h);
        let px2 = ((((r.x + r.width) as i64 * phys_w as i64 + render_w as i64 - 1)
            .div_euclid(render_w as i64)) as i32
            + 2)
        .clamp(0, phys_w);
        let py2 = ((((r.y + r.height) as i64 * phys_h as i64 + render_h as i64 - 1)
            .div_euclid(render_h as i64)) as i32
            + 2)
        .clamp(0, phys_h);
        if px2 <= px1 || py2 <= py1 {
            continue;
        }
        if let Some(rect) = RectI::new(px1, py1, px2 - px1, py2 - py1) {
            phys_damage.add_rect(rect);
        }

        // Backward physical -> 2× (covers all `i ∈ [-3, 4]` shader taps plus ±1 texel
        // `f32`/`f64` `floor()` safety margin so `0.0 * NaN` cannot occur).
        let rx1 = ((((px1 as f64 + 0.5) * render_w as f64 / phys_w as f64) - 0.5).floor() as i32
            - 4)
        .clamp(0, render_w);
        let rx2 = ((((px2 as f64 - 0.5) * render_w as f64 / phys_w as f64) - 0.5).floor() as i32
            + 6)
        .clamp(0, render_w);
        let ry1 = ((((py1 as f64 + 0.5) * render_h as f64 / phys_h as f64) - 0.5).floor() as i32
            - 4)
        .clamp(0, render_h);
        let ry2 = ((((py2 as f64 - 0.5) * render_h as f64 / phys_h as f64) - 0.5).floor() as i32
            + 6)
        .clamp(0, render_h);
        if let Some(rect) = RectI::new(px1, ry1, px2 - px1, ry2 - ry1) {
            horiz_damage.add_rect(rect);
        }
        if let Some(rect) = RectI::new(rx1, ry1, rx2 - rx1, ry2 - ry1) {
            scene_damage.add_rect(rect);
        }
    }

    SupersampleDamagePlan { phys_damage, horiz_damage, scene_damage }
}

/// One composited draw into an existing target.
///
/// The backend builds its projection from the target size and
/// `presentation_transform`. Damage is in top-left target coordinates.
pub struct RenderFrame<'a> {
    pub recipe: &'a OutputFrameRecipe,
    pub damage: &'a DamageRegion,
    pub preserve_contents: bool,
    pub presentation_transform: OutputPresentationTransform,
    pub sync_mode: RenderSyncMode,
    /// Replaces the target's usual clear. Output frames leave this empty.
    pub clear_color: Option<[f32; 4]>,
    /// Blur padding uses this size instead of the target size.
    ///
    /// Output rendering leaves this empty and measures blur against the target.
    /// Window capture sets it to the output size.
    pub blur_reference: Option<(i32, i32)>,
    /// Output transfer when translucent pixels composite in a linear FP16 buffer.
    ///
    /// `None` blends in the framebuffer encoding. A PQ output sets this to
    /// [`crate::color::TransferFunction::St2084Pq`].
    pub linear_blend: Option<crate::color::TransferFunction>,
    /// Linear-light two-pass separable GPU downsample parameters (`gpu-2pass`).
    pub supersample: Option<GpuSupersampleFrame>,
    /// Precomputed filter-halo damage regions for partial `gpu-2pass` supersampling.
    pub supersample_damage: Option<&'a SupersampleDamagePlan>,
}

/// One renderer for one DRM device.
pub trait Renderer: Debug {
    fn api(&self) -> GraphicsApi;

    fn capabilities(&self) -> &RendererCapabilities;

    /// DRM render node `dev_t` backing this renderer, when known.
    ///
    /// On split display/render KMSRO devices (e.g. `apple-drm` + `asahi`/`drm_aurora`),
    /// the GBM allocator fd is the display-only primary node while EGL/Vulkan renders
    /// on a separate `renderD*` node. Returning that render node lets dmabuf feedback
    /// advertise the real render device to clients.
    fn render_node_dev(&self) -> Option<libc::dev_t> {
        None
    }

    /// DRM formats this renderer can sample from a client buffer.
    fn sampleable_formats(&self) -> &[FormatSupport] {
        &self.capabilities().sample_formats
    }

    /// Shared-memory formats this renderer can copy into a texture.
    ///
    /// The 8-bit pair, the packed 10-bit RGB formats, and the FP16 pair are the
    /// default. A GLES 2 context overrides this and drops 10-bit and FP16.
    fn accepts_shm_format(&self, fourcc: DrmFourcc) -> bool {
        matches!(
            fourcc,
            DrmFourcc::Argb8888
                | DrmFourcc::Xrgb8888
                | DrmFourcc::Argb2101010
                | DrmFourcc::Xrgb2101010
                | DrmFourcc::Abgr2101010
                | DrmFourcc::Xbgr2101010
                | DrmFourcc::Abgr16161616f
                | DrmFourcc::Xbgr16161616f
        )
    }

    fn import_dmabuf(&mut self, source: &DmaBuf) -> Result<Rc<dyn Texture>, RendererError>;

    /// Import `source` and drop it. A failure here is a bad client buffer, not a later hot-unplug.
    fn test_import_dmabuf(&mut self, source: &DmaBuf) -> Result<(), RendererError> {
        self.make_current();
        self.import_dmabuf(source).map(drop)
    }

    fn import_shm(&mut self, image: ShmImage<'_>) -> Result<Rc<dyn Texture>, RendererError>;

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

    /// Upload tightly packed RGBA bytes, four bytes per pixel.
    fn upload_rgba(
        &mut self,
        pixels: &[u8],
        width: i32,
        height: i32,
    ) -> Result<Rc<dyn Texture>, RendererError>;

    fn import_output_target(
        &mut self,
        source: &DmaBuf,
    ) -> Result<Box<dyn RenderTarget>, RendererError>;

    fn create_offscreen_target(
        &mut self,
        width: i32,
        height: i32,
    ) -> Result<Box<dyn OffscreenTarget>, RendererError>;

    fn render(
        &mut self,
        target: &mut dyn RenderTarget,
        frame: RenderFrame<'_>,
    ) -> Result<RenderCompletion, RendererError>;

    /// Read top-left `ARGB8888` bytes (`B, G, R, A` in memory) into `dst`.
    fn readback(
        &mut self,
        target: &dyn RenderTarget,
        rect: RectI,
        stride: usize,
        dst: &mut [u8],
    ) -> Result<(), RendererError>;

    /// Draw `elements` into a new transparent texture of `width` by `height`.
    ///
    /// `blur_reference` is the output size blur padding is measured against.
    fn capture_transparent(
        &mut self,
        elements: &[FrameElement],
        width: i32,
        height: i32,
        blur_reference: (i32, i32),
        presentation_transform: OutputPresentationTransform,
    ) -> Result<Rc<dyn Texture>, RendererError>;

    /// Wait until `acquire` is readable by this renderer.
    ///
    /// Import does not wait. Direct scanout skips this call and passes the
    /// fence to KMS instead.
    fn wait_acquire(&mut self, acquire: &AcquireSync) -> Result<(), RendererError>;

    /// Make this device current so a later drop can delete its GPU resources.
    fn make_current(&self);

    /// Wait for a fence previously returned by [`Renderer::render`].
    fn wait_fence(&mut self, fence: OwnedFd) -> Result<(), RendererError>;

    /// Whether this renderer supports off-thread / asynchronous SHM uploads.
    fn supports_async_shm(&self) -> bool {
        false
    }

    /// Begin an asynchronous SHM upload for `request.key`.
    /// Default synchronous-only backends return [`AsyncShmStep::Ready`].
    fn begin_async_shm_upload(
        &mut self,
        _transfer_id: AsyncShmTransferId,
        _request: AsyncShmUploadRequest,
    ) -> AsyncShmStep {
        AsyncShmStep::Ready
    }

    /// Advance an in-flight asynchronous SHM upload after a wait token completes.
    fn advance_async_shm_upload(
        &mut self,
        _transfer_id: AsyncShmTransferId,
        _event: AsyncShmEvent,
    ) -> AsyncShmStep {
        AsyncShmStep::Ready
    }

    /// Cancel an in-flight asynchronous SHM upload (surface destroyed / commit dropped).
    /// Note: if a `CpuJob` is still running on `CpuWorker`, the backend must retain its
    /// destination BO until either `CpuJobDone` arrives or `cancel_all_async_shm` runs after drain.
    fn cancel_async_shm_upload(&mut self, _transfer_id: AsyncShmTransferId) {}

    /// Promote the uploaded `back` slot to `front` on commit apply, stamping `revision` on `front`
    /// and unioning `applied_damage` (or full damage when `full_damage` is true) onto the demoted
    /// `back` slot so subsequent partial uploads remain coherent.
    fn commit_async_shm_front(
        &mut self,
        _key: ShmTextureKey,
        _revision: u64,
        _applied_damage: &[RectI],
        _full_damage: bool,
    ) {
    }

    /// Cancel and clear all async SHM state on DRM device hot-unplug (called only *after*
    /// `CpuWorker::drain_tag` has confirmed zero worker threads are touching this device's BOs).
    fn cancel_all_async_shm(&mut self) {}

    /// Release idle transient VRAM/host pools without dropping active textures or shaders.
    fn trim_caches(&mut self) {}
}

#[cfg(test)]
mod tests {
    use std::{fs::File, os::fd::OwnedFd};

    use super::{RenderCompletion, RenderSyncMode, Renderer, Texture};

    #[test]
    fn renderer_traits_are_object_safe() {
        let _renderer = std::any::TypeId::of::<Box<dyn Renderer>>();
        let _texture = std::any::TypeId::of::<Box<dyn Texture>>();
        let _target = std::any::TypeId::of::<Box<dyn super::RenderTarget>>();
        let _offscreen = std::any::TypeId::of::<Box<dyn super::OffscreenTarget>>();
    }

    #[test]
    fn explicit_completion_owns_the_fence_without_a_blocking_fallback() {
        let completion =
            RenderCompletion::explicit(OwnedFd::from(File::open("/dev/null").unwrap()));

        assert!(completion.in_fence_fd.is_some());
        assert!(!completion.used_blocking_fallback);
        assert_ne!(RenderSyncMode::ExplicitInFence, RenderSyncMode::BlockingFinishFallback);
    }

    #[test]
    fn blocking_completion_has_no_fence() {
        let completion = RenderCompletion::blocking_fallback();

        assert!(completion.in_fence_fd.is_none());
        assert!(completion.used_blocking_fallback);
    }

    #[test]
    fn bounded_lru_cache_evicts_least_recently_used_and_honors_remove() {
        let mut cache = super::BoundedLruCache::new(2);
        assert!(cache.is_empty());
        assert_eq!(cache.len(), 0);

        assert_eq!(cache.insert(1u32, "a"), None);
        assert_eq!(cache.insert(2u32, "b"), None);
        assert_eq!(cache.len(), 2);
        assert!(!cache.is_empty());

        // `peek` does not touch LRU order: 1 stays LRU.
        assert_eq!(cache.peek(&1), Some(&"a"));
        // `get` touches 1 so 2 becomes LRU.
        assert_eq!(cache.get(&1), Some(&"a"));
        // Inserting 3 evicts 2.
        assert_eq!(cache.insert(3u32, "c"), None);
        assert_eq!(cache.peek(&2), None);
        assert_eq!(cache.peek(&1), Some(&"a"));
        assert_eq!(cache.peek(&3), Some(&"c"));

        // Updating existing key 1 touches it and returns old value without evicting 3.
        assert_eq!(cache.insert(1u32, "a2"), Some("a"));
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.peek(&3), Some(&"c"));

        // Remove and clear.
        assert_eq!(cache.remove(&3), Some("c"));
        assert_eq!(cache.len(), 1);
        cache.clear();
        assert!(cache.is_empty());
    }

    #[test]
    fn supersample_kernel_weights_partition_of_unity_and_support() {
        use crate::config::SupersampleFilter;

        for filter in
            [SupersampleFilter::Catmull, SupersampleFilter::Lanczos2, SupersampleFilter::Mitchell]
        {
            assert_eq!(super::supersample_kernel_weight(filter, 2.0), 0.0);
            assert_eq!(super::supersample_kernel_weight(filter, -2.0), 0.0);
            assert_eq!(super::supersample_kernel_weight(filter, 2.5), 0.0);
            assert_eq!(
                super::supersample_kernel_weight(filter, -0.35),
                super::supersample_kernel_weight(filter, 0.35),
            );
        }

        assert!(
            (super::supersample_kernel_weight(SupersampleFilter::Catmull, 0.0) - 1.0).abs() < 1e-6
        );
        assert!(
            (super::supersample_kernel_weight(SupersampleFilter::Lanczos2, 0.0) - 1.0).abs() < 1e-6
        );
        assert!(
            (super::supersample_kernel_weight(SupersampleFilter::Mitchell, 0.0) - 8.0 / 9.0).abs()
                < 1e-6
        );

        for filter in [SupersampleFilter::Catmull, SupersampleFilter::Mitchell] {
            for step in 0..16 {
                let f = step as f32 / 16.0;
                let sum: f32 = (-1..=2)
                    .map(|k| super::supersample_kernel_weight(filter, (f - k as f32).abs()))
                    .sum();
                assert!(
                    (sum - 1.0).abs() < 1e-5,
                    "{filter:?} partition of unity failed at f={f}: sum={sum}"
                );
            }
        }
    }

    #[test]
    fn supersample_damage_plan_covers_forward_halo_and_all_backward_taps() {
        use crate::{
            config::SupersampleFilter,
            region::{DamageRegion, RectI},
        };

        let empty = super::supersample_damage_plan(
            &DamageRegion::from_rect(RectI::new(10, 10, 20, 20).unwrap()),
            (0, 100),
            (100, 100),
        );
        assert!(empty.phys_damage.is_empty());
        assert!(empty.horiz_damage.is_empty());
        assert!(empty.scene_damage.is_empty());

        let cases = [
            ("1.25x", (400, 320), (250, 200)),
            ("1.5x", (320, 240), (240, 180)),
            ("1.75x", (320, 240), (280, 210)),
        ];
        for (label, (render_w, render_h), (phys_w, phys_h)) in cases {
            let rects = [
                RectI::new(0, 0, 12, 9).unwrap(),
                RectI::new(111, 77, 19, 13).unwrap(),
                RectI::new(render_w - 15, render_h - 11, 15, 11).unwrap(),
            ];
            for rect in rects {
                let acc = DamageRegion::from_rect(rect);
                let plan =
                    super::supersample_damage_plan(&acc, (render_w, render_h), (phys_w, phys_h));
                assert!(!plan.phys_damage.is_empty(), "{label} phys_damage empty");

                let scale_x = (render_w as f32 / phys_w as f32).max(1.0);
                let scale_y = (render_h as f32 / phys_h as f32).max(1.0);
                let in_region = |region: &DamageRegion, x: i32, y: i32| {
                    region
                        .rects()
                        .iter()
                        .any(|r| x >= r.x && x < r.x2() && y >= r.y && y < r.y2())
                };

                for py in 0..phys_h {
                    let src_pos_y = ((py as f32 + 0.5) / phys_h as f32) * render_h as f32 - 0.5;
                    let base_y = src_pos_y.floor();
                    for px in 0..phys_w {
                        let src_pos_x = ((px as f32 + 0.5) / phys_w as f32) * render_w as f32 - 0.5;
                        let base_x = src_pos_x.floor();
                        let mut touches_acc_with_nonzero_weight = false;
                        for j in -3..=4 {
                            let tap_y = (base_y as i32 + j).clamp(0, render_h - 1);
                            let dy = (base_y + j as f32 - src_pos_y).abs() / scale_y;
                            for i in -3..=4 {
                                let tap_x = (base_x as i32 + i).clamp(0, render_w - 1);
                                let dx = (base_x + i as f32 - src_pos_x).abs() / scale_x;
                                for filter in [
                                    SupersampleFilter::Catmull,
                                    SupersampleFilter::Mitchell,
                                    SupersampleFilter::Lanczos2,
                                ] {
                                    let wx = super::supersample_kernel_weight(filter, dx);
                                    let wy = super::supersample_kernel_weight(filter, dy);
                                    if wx != 0.0 && wy != 0.0 && in_region(&acc, tap_x, tap_y) {
                                        touches_acc_with_nonzero_weight = true;
                                    }
                                }
                            }
                        }
                        if touches_acc_with_nonzero_weight {
                            assert!(
                                in_region(&plan.phys_damage, px, py),
                                "{label} rect={rect:?}: physical pixel ({px},{py}) has non-zero weight on damaged tap but is outside phys_damage"
                            );
                        }
                        if in_region(&plan.phys_damage, px, py) {
                            for j in -3..=4 {
                                let tap_y = (base_y as i32 + j).clamp(0, render_h - 1);
                                assert!(
                                    in_region(&plan.horiz_damage, px, tap_y),
                                    "{label} rect={rect:?}: horiz_damage missing ({px},{tap_y}) for phys ({px},{py})"
                                );
                                for i in -3..=4 {
                                    let tap_x = (base_x as i32 + i).clamp(0, render_w - 1);
                                    assert!(
                                        in_region(&plan.scene_damage, tap_x, tap_y),
                                        "{label} rect={rect:?}: scene_damage missing ({tap_x},{tap_y}) for phys ({px},{py})"
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
