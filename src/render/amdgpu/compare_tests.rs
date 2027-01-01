//! Live Navi 31 conformance and `VulkanRenderer` pixel-comparison tests for `AmdGpuRenderer`.

use std::{
    os::fd::{AsFd, AsRawFd, OwnedFd},
    ptr,
    rc::Rc,
    time::Duration,
};

use crate::{
    color::{
        yuv::{apply_rows, bt709_limited_rgb, encode_byte, CoefficientKind, VideoRange},
        Coefficients, ColorManager, ColorRepresentation, ColorTransform, ImageDescriptionParams,
        Luminances, NamedPrimaries, Primaries, RenderIntent, TransferFunction, YuvConversion,
    },
    config::{RgbaColor, RoundingPower, ShadowPower, SupersampleFilter},
    dmabuf::{
        export_sync_file, DmaBuf, DmaBufId, DmaBufPlane, DMA_BUF_SYNC_READ, DMA_BUF_SYNC_WRITE,
    },
    drm::{node::open_matching_render_node, DrmFd, Modifier},
    gbm::{BufferObject, GbmDevice, UseFlags},
    kms::DrmFourcc,
    region::{DamageRegion, RectI},
    render::{
        inert_texture, vulkan::VulkanRenderer, BlurRegion, BlurVisualStyle, BorderGradient,
        EffectElement, FrameElement, FramePhase, GpuSupersampleFrame, OffscreenTarget,
        OutputFrameRecipe, RenderCompletion, RenderFrame, RenderSyncMode, RenderTarget, Renderer,
        RendererError, RoundedRing, ShadowVisualStyle, ShmImage, Texture, TextureElement,
        TextureMask, TextureSource, OUTPUT_BACKGROUND,
    },
    state::RootSurfaceClip,
    sync::{AcquireSync, SyncTimeline},
    transform::{
        surface_sample_transform, BufferTransform, Mat3, OutputPresentationTransform, RectF, SizeI,
        SurfaceViewport,
    },
};

use super::{
    descriptors::{
        encode_amd_gfx11_modifier, AmdGfx11TileMode, DecodedDccModifier,
        AMD_FMT_MOD_DCC_BLOCK_128B, AMD_FMT_MOD_DCC_BLOCK_64B,
    },
    device::AmdGpuDevice,
    ioctl::{
        amdgpu_cs, amdgpu_ctx_alloc, amdgpu_ctx_free, amdgpu_info_hw_ip, AmdGpuCsChunk,
        AmdGpuCsChunkIb, AmdGpuCsChunkSem, AMDGPU_CHUNK_ID_IB, AMDGPU_CHUNK_ID_SYNCOBJ_OUT,
    },
    memory::{BoDomain, GpuBo},
    open_test_navi31,
    pm4::{pkt3_header, GFX11_NOP_EMPTY},
    resources::make_test_linear_yuv_dmabuf,
    sync::SyncObj,
    va::VaZone,
    AmdGpuRenderer,
};

const AMDGPU_HW_IP_COMPUTE: u32 = 1;
const PKT3_WAIT_REG_MEM: u8 = 0x3C;

/// Unsignaled `sync_file` backed by an independent compute-ring `WAIT_REG_MEM`,
/// so GFX ring submissions remain free to run unless they explicitly wait on it.
struct ComputeBlockedSyncFile {
    dev: Rc<AmdGpuDevice>,
    ctx_id: u32,
    completion: SyncObj,
    flag_ptr: *mut u32,
    _flag_bo: GpuBo,
    _ib_bo: GpuBo,
    fd: OwnedFd,
    released: bool,
}

impl ComputeBlockedSyncFile {
    fn open(drm: &DrmFd) -> Option<Self> {
        let dev = AmdGpuDevice::open_from_drm(drm.as_fd().as_raw_fd()).ok()?;
        let hw_ip = amdgpu_info_hw_ip(dev.raw_fd(), AMDGPU_HW_IP_COMPUTE, 0).ok()?;
        if hw_ip.available_rings == 0 {
            return None;
        }

        let flag_bo = dev
            .alloc_bo(BoDomain::GttUncached, VaZone::Main, 4096, 256, true, false)
            .expect("alloc compute blocker flag BO");
        let flag_va = flag_bo.va().expect("flag VA");
        let flag_ptr = flag_bo.mapped_ptr().expect("flag mapped_ptr").cast::<u32>();
        unsafe { ptr::write_volatile(flag_ptr, 0u32) };

        // WAIT_REG_MEM: function=3 (EQUAL), mem_space=1 (memory), engine=0 (MEC).
        let mut raw_dwords = vec![
            pkt3_header(PKT3_WAIT_REG_MEM, 6),
            0x0000_0013,
            flag_va as u32,
            (flag_va >> 32) as u32,
            1u32,
            0xFFFF_FFFF,
            0x10,
        ];
        while raw_dwords.len() % 8 != 0 {
            raw_dwords.push(GFX11_NOP_EMPTY);
        }
        let mut ib_bo = dev
            .alloc_bo(BoDomain::GttUncached, VaZone::Main, 4096, 32, true, true)
            .expect("alloc compute blocker IB BO");
        let ib_va = ib_bo.va().expect("IB VA");
        let dst = ib_bo.as_mut_slice().expect("IB slice");
        for (i, &dw) in raw_dwords.iter().enumerate() {
            dst[i * 4..(i + 1) * 4].copy_from_slice(&dw.to_le_bytes());
        }

        let ctx_id = amdgpu_ctx_alloc(dev.raw_fd()).expect("alloc compute ctx");
        let completion = SyncObj::new(&dev, false).expect("create compute completion syncobj");

        let ib_data = AmdGpuCsChunkIb {
            _pad: 0,
            flags: 0,
            va_start: ib_va,
            ib_bytes: (raw_dwords.len() * 4) as u32,
            ip_type: AMDGPU_HW_IP_COMPUTE,
            ip_instance: 0,
            ring: 0,
        };
        let out_sem = [AmdGpuCsChunkSem { handle: completion.handle() }];
        let chunks = [
            AmdGpuCsChunk {
                chunk_id: AMDGPU_CHUNK_ID_IB,
                length_dw: 8,
                chunk_data: (&raw const ib_data) as u64,
            },
            AmdGpuCsChunk {
                chunk_id: AMDGPU_CHUNK_ID_SYNCOBJ_OUT,
                length_dw: 1,
                chunk_data: out_sem.as_ptr() as u64,
            },
        ];
        let chunk_ptrs: [u64; 2] = [
            (&chunks[0] as *const AmdGpuCsChunk) as u64,
            (&chunks[1] as *const AmdGpuCsChunk) as u64,
        ];
        amdgpu_cs(dev.raw_fd(), ctx_id, 0, &chunk_ptrs).expect("submit compute WAIT_REG_MEM");
        let fd = completion
            .export_sync_file()
            .expect("export compute sync_file");

        Some(Self {
            dev,
            ctx_id,
            completion,
            flag_ptr,
            _flag_bo: flag_bo,
            _ib_bo: ib_bo,
            fd,
            released: false,
        })
    }

    fn fd(&self) -> &OwnedFd {
        &self.fd
    }

    fn release(&mut self) {
        if !self.released {
            self.released = true;
            unsafe { ptr::write_volatile(self.flag_ptr, 1u32) };
            let _ = self.completion.wait_cpu(Duration::from_secs(2));
        }
    }
}

impl Drop for ComputeBlockedSyncFile {
    fn drop(&mut self) {
        self.release();
        let _ = amdgpu_ctx_free(self.dev.raw_fd(), self.ctx_id);
    }
}

struct TestRig {
    drm: DrmFd,
    gbm: GbmDevice,
    amdgpu: AmdGpuRenderer,
    vulkan: VulkanRenderer,
}

fn open_test_rig() -> Option<TestRig> {
    let dev = open_test_navi31()?;
    let gbm_fd = open_matching_render_node(dev.raw_fd()).ok()?;
    let drm = DrmFd::from_owned(gbm_fd);
    let gbm = GbmDevice::new(&drm).ok()?;
    let amdgpu = AmdGpuRenderer::from_drm(&drm).expect("open AmdGpuRenderer");
    let vulkan = VulkanRenderer::from_drm(&drm).expect("open VulkanRenderer");
    Some(TestRig { drm, gbm, amdgpu, vulkan })
}

fn dup_fd(fd: &OwnedFd) -> OwnedFd {
    nix::unistd::dup(fd).expect("dup fd")
}

fn sync_file_ready(fd: &OwnedFd) -> bool {
    let mut polled = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    unsafe { libc::poll(&mut polled, 1, 0) > 0 && (polled.revents & libc::POLLIN) != 0 }
}

fn solid(color: [u8; 4], width: i32, height: i32) -> Vec<u8> {
    let mut bytes = Vec::with_capacity((width * height) as usize * 4);
    for _ in 0..width * height {
        bytes.extend_from_slice(&color);
    }
    bytes
}

fn tex_element(
    texture: Rc<dyn Texture>,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    blend: bool,
    alpha: u8,
    alpha_multiplier: u32,
    tex_transform: Mat3,
) -> FrameElement {
    let rect = RectI::new(x, y, width, height).expect("rect");
    FrameElement::Texture {
        phase: FramePhase::Content,
        element: TextureElement {
            source: TextureSource::Texture,
            texture,
            x,
            y,
            width,
            height,
            tex_transform,
            damage: DamageRegion::from_rect(rect),
            blend,
            alpha,
            alpha_multiplier,
            color: None,
            alpha_mode: 0,
            yuv: None,
            mask: TextureMask::None,
            explicit_sync: false,
        },
    }
}

fn simple_element(
    texture: Rc<dyn Texture>,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
) -> FrameElement {
    tex_element(texture, x, y, width, height, false, u8::MAX, u32::MAX, Mat3::identity())
}

fn render_offscreen_with_blur_ref(
    renderer: &mut dyn Renderer,
    elements: Vec<FrameElement>,
    width: i32,
    height: i32,
    presentation: OutputPresentationTransform,
    sync_mode: RenderSyncMode,
    clear_color: Option<[f32; 4]>,
    blur_reference: Option<(i32, i32)>,
) -> (Box<dyn OffscreenTarget>, RenderCompletion) {
    let mut target = renderer
        .create_offscreen_target(width, height)
        .expect("offscreen target");
    let recipe = OutputFrameRecipe { elements };
    let damage = DamageRegion::from_rect(RectI::new(0, 0, width, height).expect("damage"));
    let completion = renderer
        .render(
            &mut *target,
            RenderFrame {
                recipe: &recipe,
                damage: &damage,
                preserve_contents: false,
                presentation_transform: presentation,
                sync_mode,
                blur_reference,
                clear_color,
                linear_blend: None,
                supersample: None,
                supersample_damage: None,
            },
        )
        .expect("render offscreen");
    (target, completion)
}

fn render_offscreen(
    renderer: &mut dyn Renderer,
    elements: Vec<FrameElement>,
    width: i32,
    height: i32,
    presentation: OutputPresentationTransform,
    sync_mode: RenderSyncMode,
    clear_color: Option<[f32; 4]>,
) -> (Box<dyn OffscreenTarget>, RenderCompletion) {
    render_offscreen_with_blur_ref(
        renderer,
        elements,
        width,
        height,
        presentation,
        sync_mode,
        clear_color,
        None,
    )
}

fn paint_offscreen_with_blur_ref(
    renderer: &mut dyn Renderer,
    elements: Vec<FrameElement>,
    width: i32,
    height: i32,
    presentation: OutputPresentationTransform,
    clear_color: Option<[f32; 4]>,
    blur_reference: Option<(i32, i32)>,
) -> Vec<u8> {
    let (target, _completion) = render_offscreen_with_blur_ref(
        renderer,
        elements,
        width,
        height,
        presentation,
        RenderSyncMode::BlockingFinishFallback,
        clear_color,
        blur_reference,
    );
    read_target(renderer, &*target, width, height)
}

fn paint_offscreen(
    renderer: &mut dyn Renderer,
    elements: Vec<FrameElement>,
    width: i32,
    height: i32,
    presentation: OutputPresentationTransform,
    clear_color: Option<[f32; 4]>,
) -> Vec<u8> {
    let (target, _completion) = render_offscreen(
        renderer,
        elements,
        width,
        height,
        presentation,
        RenderSyncMode::BlockingFinishFallback,
        clear_color,
    );
    read_target(renderer, &*target, width, height)
}

fn read_target(
    renderer: &mut dyn Renderer,
    target: &dyn RenderTarget,
    width: i32,
    height: i32,
) -> Vec<u8> {
    let stride = width as usize * 4;
    let mut bytes = vec![0_u8; stride * height as usize];
    renderer
        .readback(target, RectI::new(0, 0, width, height).expect("read rect"), stride, &mut bytes)
        .expect("readback");
    bytes
}

fn pixel(bytes: &[u8], width: i32, x: i32, y: i32) -> &[u8] {
    let start = ((y * width + x) * 4) as usize;
    &bytes[start..start + 4]
}

fn assert_pixels_close(label: &str, amdgpu: &[u8], vulkan: &[u8], tolerance: u8) {
    assert_eq!(amdgpu.len(), vulkan.len(), "{label}: buffer lengths differ");
    for (index, (a, v)) in amdgpu.iter().zip(vulkan).enumerate() {
        let delta = a.abs_diff(*v);
        assert!(
            delta <= tolerance,
            "{label}: byte {index} (px {}, ch {}): amdgpu={a} vulkan={v} delta={delta} > {tolerance}",
            index / 4,
            index % 4
        );
    }
}

fn green_quad(renderer: &mut dyn Renderer) -> FrameElement {
    let texture = renderer
        .import_shm(ShmImage {
            bytes: &[0, 255, 0, 255],
            width: 1,
            height: 1,
            stride: 4,
            fourcc: DrmFourcc::Argb8888,
        })
        .expect("green SHM texture");
    simple_element(texture, 0, 0, 1, 1)
}

fn held_green_frame(renderer: &mut AmdGpuRenderer, quad: FrameElement, release: impl FnOnce()) {
    let (target, completion) = render_offscreen(
        renderer,
        vec![quad],
        1,
        1,
        OutputPresentationTransform::FlipY,
        RenderSyncMode::ExplicitInFence,
        None,
    );
    let (other, _other_completion) = render_offscreen(
        renderer,
        Vec::new(),
        1,
        1,
        OutputPresentationTransform::FlipY,
        RenderSyncMode::ExplicitInFence,
        None,
    );
    let fence = completion.in_fence_fd.expect("explicit fence");
    assert!(!sync_file_ready(&fence), "render fence signaled before acquire release");
    release();
    renderer
        .wait_fence(fence)
        .expect("wait for render fence after acquire release");
    assert_eq!(read_target(renderer, target.as_ref(), 1, 1), [0, 255, 0, 255]);
    drop(other);
}

fn clone_dmabuf_with_plane(src: &DmaBuf, offset: u32, stride: u32) -> DmaBuf {
    let planes = src
        .planes
        .iter()
        .enumerate()
        .map(|(i, plane)| DmaBufPlane {
            offset: if i == 0 { offset } else { plane.offset },
            stride: if i == 0 { stride } else { plane.stride },
            fd: plane.fd.try_clone().expect("clone dmabuf plane fd"),
        })
        .collect::<Vec<_>>()
        .into_boxed_slice();
    DmaBuf {
        id: DmaBufId::next(),
        width: src.width,
        height: src.height,
        format: src.format,
        modifier: src.modifier,
        planes,
        sampling_device: src.sampling_device,
    }
}

fn create_linear_scanout_bo(
    gbm: &GbmDevice,
    width: u32,
    height: u32,
    fourcc: DrmFourcc,
) -> BufferObject {
    gbm.create_bo_with_size(
        width,
        height,
        fourcc,
        UseFlags::RENDERING | UseFlags::SCANOUT,
        &[Modifier::LINEAR],
    )
}

fn linear_cursor_bo(gbm: &GbmDevice, size: u32) -> Option<BufferObject> {
    [Some(UseFlags::SCANOUT | UseFlags::RENDERING), Some(UseFlags::empty()), None]
        .into_iter()
        .find_map(|flags| gbm.try_create_linear_cursor_bo(size, size, flags))
}

#[test]
fn live_conformance_dmabuf_cache_sync_and_ownership_guards() {
    let Some(mut rig) = open_test_rig() else {
        eprintln!(
            "skipping live_conformance_dmabuf_cache_sync_and_ownership_guards: no Navi 31 node"
        );
        return;
    };

    // 1. DmaBufId strong LRU cache: Rc::ptr_eq across local drops until invalidate_dmabuf.
    let cache_bo = create_linear_scanout_bo(&rig.gbm, 64, 64, DrmFourcc::Xrgb8888);
    let cache_dmabuf = cache_bo.dmabuf().expect("linear dmabuf");
    let first = rig
        .amdgpu
        .import_dmabuf(cache_dmabuf)
        .expect("first import");
    let second = rig
        .amdgpu
        .import_dmabuf(cache_dmabuf)
        .expect("cached import");
    assert!(Rc::ptr_eq(&first, &second), "DmaBufId cache must return same Rc while alive");
    let weak = Rc::downgrade(&first);
    drop(first);
    drop(second);
    assert!(weak.upgrade().is_some(), "strong LRU cache must retain texture after local Rc drops");
    let cached_again = rig
        .amdgpu
        .import_dmabuf(cache_dmabuf)
        .expect("cached import after local drops");
    assert!(
        Rc::ptr_eq(&weak.upgrade().expect("cached alive"), &cached_again),
        "strong LRU cache must return same Rc across local drops"
    );
    drop(cached_again);
    rig.amdgpu.invalidate_dmabuf(cache_dmabuf.id);
    assert!(
        weak.upgrade().is_none(),
        "invalidate_dmabuf must drop cached texture when no external Rc remains"
    );
    let third = rig
        .amdgpu
        .import_dmabuf(cache_dmabuf)
        .expect("fresh import after invalidate_dmabuf");
    assert!(weak.upgrade().is_none(), "re-import after invalidation must allocate a fresh texture");
    drop(third);

    // 2. BlockingFinishFallback vs ExplicitInFence.
    let (_blocked_target, blocked_comp) = render_offscreen(
        &mut rig.amdgpu,
        Vec::new(),
        1,
        1,
        OutputPresentationTransform::FlipY,
        RenderSyncMode::BlockingFinishFallback,
        None,
    );
    assert!(blocked_comp.used_blocking_fallback);
    assert!(blocked_comp.in_fence_fd.is_none());

    let (_explicit_target, explicit_comp) = render_offscreen(
        &mut rig.amdgpu,
        Vec::new(),
        1,
        1,
        OutputPresentationTransform::FlipY,
        RenderSyncMode::ExplicitInFence,
        None,
    );
    assert!(!explicit_comp.used_blocking_fallback);
    let explicit_fence = explicit_comp.in_fence_fd.expect("explicit sync file");
    rig.amdgpu
        .wait_fence(explicit_fence)
        .expect("wait for explicit render fence");

    // 3. Unsignaled AcquireSync::SyncFile and AcquireSync::TimelinePoint hold render completion.
    let quad = green_quad(&mut rig.amdgpu);
    let blocked = rig
        .vulkan
        .open_blocked_sync_file()
        .expect("unsignaled sync file");
    rig.amdgpu
        .wait_acquire(&AcquireSync::from_sync_file(dup_fd(blocked.fd())))
        .expect("stash acquire sync_file");
    held_green_frame(&mut rig.amdgpu, quad, || {
        blocked.release().expect("release sync_file");
    });
    drop(blocked);

    let quad = green_quad(&mut rig.amdgpu);
    let blocked = rig
        .vulkan
        .open_blocked_sync_file()
        .expect("unsignaled timeline sync file");
    let imported = rig.drm.kms().create_syncobj(false).expect("binary syncobj");
    rig.drm
        .kms()
        .syncobj_import_sync_file(imported, blocked.fd().as_fd())
        .expect("import sync file into syncobj");
    let timeline_handle = rig
        .drm
        .kms()
        .create_syncobj(false)
        .expect("timeline syncobj");
    rig.drm
        .kms()
        .syncobj_timeline_transfer(timeline_handle, 1, imported, 0, 0)
        .expect("transfer fence onto timeline point");
    rig.drm.kms().destroy_syncobj(imported).ok();
    let timeline = SyncTimeline::new(rig.drm.clone(), timeline_handle);
    rig.amdgpu
        .wait_acquire(&AcquireSync::TimelinePoint { timeline, point: 1 })
        .expect("stash timeline point");
    held_green_frame(&mut rig.amdgpu, quad, || {
        blocked.release().expect("release timeline point");
    });
    drop(blocked);

    // 4a. Implicit sync: sampling an imported dma-buf attaches DMA_BUF_SYNC_READ.
    let sample_bo = create_linear_scanout_bo(&rig.gbm, 8, 4, DrmFourcc::Xrgb8888);
    let sample_dmabuf = sample_bo.dmabuf().expect("sample dmabuf");
    let fresh = export_sync_file(&sample_dmabuf.planes[0].fd, DMA_BUF_SYNC_READ)
        .expect("export fresh dma-buf read fence");
    assert!(sync_file_ready(&fresh), "fresh dma-buf export must already be signaled");
    drop(fresh);

    let sampled_tex = rig
        .amdgpu
        .import_dmabuf(sample_dmabuf)
        .expect("import sampled dmabuf");
    let blocked = rig
        .vulkan
        .open_blocked_sync_file()
        .expect("unsignaled sync file");
    rig.amdgpu
        .wait_acquire(&AcquireSync::from_sync_file(dup_fd(blocked.fd())))
        .expect("stash acquire");
    let (_target, completion) = render_offscreen(
        &mut rig.amdgpu,
        vec![simple_element(sampled_tex, 0, 0, 8, 4)],
        8,
        4,
        OutputPresentationTransform::FlipY,
        RenderSyncMode::ExplicitInFence,
        None,
    );
    let render_fence = completion.in_fence_fd.expect("explicit render fence");
    assert!(!sync_file_ready(&render_fence), "render fence signaled early");
    let write_fence = export_sync_file(&sample_dmabuf.planes[0].fd, DMA_BUF_SYNC_WRITE)
        .expect("export dma-buf write fence");
    assert!(
        !sync_file_ready(&write_fence),
        "sampled dma-buf became writable before render finished"
    );
    blocked.release().expect("release acquire");
    rig.amdgpu
        .wait_fence(render_fence)
        .expect("wait for render fence");
    assert!(
        sync_file_ready(&write_fence),
        "sampled dma-buf write fence did not signal after render fence"
    );
    drop(blocked);

    // 4b. Implicit sync: rendering into an external OutputTarget attaches DMA_BUF_SYNC_WRITE.
    let out_bo = create_linear_scanout_bo(&rig.gbm, 8, 4, DrmFourcc::Xrgb8888);
    let out_dmabuf = out_bo.dmabuf().expect("output dmabuf");
    let mut out_target = rig
        .amdgpu
        .import_output_target(out_dmabuf)
        .expect("import output target");
    let blocked = rig
        .vulkan
        .open_blocked_sync_file()
        .expect("unsignaled sync file");
    rig.amdgpu
        .wait_acquire(&AcquireSync::from_sync_file(dup_fd(blocked.fd())))
        .expect("stash acquire for output render");
    let full = DamageRegion::from_rect(RectI::new(0, 0, 8, 4).expect("rect"));
    let empty_recipe = OutputFrameRecipe { elements: Vec::new() };
    let out_completion = rig
        .amdgpu
        .render(
            &mut *out_target,
            RenderFrame {
                recipe: &empty_recipe,
                damage: &full,
                preserve_contents: false,
                presentation_transform: OutputPresentationTransform::FlipY,
                sync_mode: RenderSyncMode::ExplicitInFence,
                blur_reference: None,
                clear_color: Some([0.0, 1.0, 0.0, 1.0]),
                linear_blend: None,
                supersample: None,
                supersample_damage: None,
            },
        )
        .expect("render output target");
    let out_render_fence = out_completion.in_fence_fd.expect("output render fence");
    assert!(!sync_file_ready(&out_render_fence), "output render fence signaled early");
    let out_read_fence = export_sync_file(&out_dmabuf.planes[0].fd, DMA_BUF_SYNC_READ)
        .expect("export output dma-buf read fence");
    assert!(
        !sync_file_ready(&out_read_fence),
        "output dma-buf read wait signaled before write finished"
    );
    blocked.release().expect("release output acquire");
    rig.amdgpu
        .wait_fence(out_render_fence)
        .expect("wait output render fence");
    assert!(
        sync_file_ready(&out_read_fence),
        "output dma-buf write fence did not signal after output render"
    );
    drop(blocked);

    // 5. Foreign/cross-device Texture logs & skips without failing; foreign RenderTarget errors.
    let mut other_amdgpu =
        AmdGpuRenderer::from_drm(&rig.drm).expect("open second isolated AmdGpuRenderer");
    let foreign_tex = other_amdgpu
        .upload_rgba(&[255, 0, 0, 255], 1, 1)
        .expect("foreign texture");
    let inert_tex = inert_texture();
    let local_green = rig
        .amdgpu
        .upload_rgba(&[0, 255, 0, 255], 1, 1)
        .expect("local green");
    let skipped_only = paint_offscreen(
        &mut rig.amdgpu,
        vec![
            simple_element(Rc::clone(&foreign_tex), 0, 0, 1, 1),
            simple_element(Rc::clone(&inert_tex), 0, 0, 1, 1),
        ],
        1,
        1,
        OutputPresentationTransform::FlipY,
        Some([0.0, 0.0, 1.0, 1.0]),
    );
    assert_eq!(skipped_only, [255, 0, 0, 255], "foreign & inert textures must be skipped");

    let mixed = paint_offscreen(
        &mut rig.amdgpu,
        vec![
            simple_element(foreign_tex, 0, 0, 1, 1),
            simple_element(local_green, 0, 0, 1, 1),
            simple_element(inert_tex, 0, 0, 1, 1),
        ],
        1,
        1,
        OutputPresentationTransform::FlipY,
        Some([0.0, 0.0, 0.0, 1.0]),
    );
    assert_eq!(mixed, [0, 255, 0, 255], "valid texture must still draw when foreign/inert present");

    let mut other_target = other_amdgpu
        .create_offscreen_target(4, 4)
        .expect("foreign amdgpu target");
    let mut vk_target = rig
        .vulkan
        .create_offscreen_target(4, 4)
        .expect("vulkan target");
    let rect4 = RectI::new(0, 0, 4, 4).expect("rect4");
    let dmg4 = DamageRegion::from_rect(rect4);
    let mut read_buf = [0_u8; 64];
    for foreign_target in [&mut *other_target as &mut dyn RenderTarget, &mut *vk_target] {
        assert!(matches!(
            rig.amdgpu.render(
                foreign_target,
                RenderFrame {
                    recipe: &empty_recipe,
                    damage: &dmg4,
                    preserve_contents: false,
                    presentation_transform: OutputPresentationTransform::FlipY,
                    sync_mode: RenderSyncMode::BlockingFinishFallback,
                    blur_reference: None,
                    clear_color: None,
                    linear_blend: None,
                    supersample: None,
                    supersample_damage: None,
                },
            ),
            Err(RendererError::RenderFailed)
        ));
        assert!(matches!(
            rig.amdgpu
                .readback(foreign_target, rect4, 16, &mut read_buf),
            Err(RendererError::ReadbackFailed)
        ));
    }

    // Stashing an unsignaled acquire, failing render() on a foreign target, and then rendering
    // a valid frame must complete immediately without stalling (proving upfront pending_acquires drain).
    if let Some(mut compute_blocked) = ComputeBlockedSyncFile::open(&rig.drm) {
        assert!(!sync_file_ready(compute_blocked.fd()), "compute blocker must start unsignaled");
        rig.amdgpu
            .wait_acquire(&AcquireSync::from_sync_file(dup_fd(compute_blocked.fd())))
            .expect("stash compute acquire before failed render");
        assert!(matches!(
            rig.amdgpu.render(
                &mut *other_target,
                RenderFrame {
                    recipe: &empty_recipe,
                    damage: &dmg4,
                    preserve_contents: false,
                    presentation_transform: OutputPresentationTransform::FlipY,
                    sync_mode: RenderSyncMode::BlockingFinishFallback,
                    blur_reference: None,
                    clear_color: None,
                    linear_blend: None,
                    supersample: None,
                    supersample_damage: None,
                },
            ),
            Err(RendererError::RenderFailed)
        ));
        let (_drained_target, drained_comp) = render_offscreen(
            &mut rig.amdgpu,
            Vec::new(),
            4,
            4,
            OutputPresentationTransform::FlipY,
            RenderSyncMode::ExplicitInFence,
            None,
        );
        let drained_fence = drained_comp.in_fence_fd.expect("drained explicit fence");
        let mut polled = libc::pollfd {
            fd: drained_fence.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut polled, 1, 1000) };
        assert!(
            ready > 0 && (polled.revents & libc::POLLIN) != 0,
            "valid frame stalled after failed render() with stashed unsignaled acquire"
        );
        assert!(
            !sync_file_ready(compute_blocked.fd()),
            "compute blocker should still be unsignaled while GFX frame completed"
        );
        compute_blocked.release();
    }

    // 6. Unaligned linear DmaBuf returns UnsupportedFormat.
    let bad_stride = clone_dmabuf_with_plane(cache_dmabuf, 0, 260);
    assert_eq!(
        rig.amdgpu.import_dmabuf(&bad_stride).unwrap_err(),
        RendererError::UnsupportedFormat
    );
    assert_eq!(
        rig.amdgpu.import_output_target(&bad_stride).unwrap_err(),
        RendererError::UnsupportedFormat
    );
    let bad_offset = clone_dmabuf_with_plane(cache_dmabuf, 64, cache_dmabuf.planes[0].stride);
    assert_eq!(
        rig.amdgpu.import_dmabuf(&bad_offset).unwrap_err(),
        RendererError::UnsupportedFormat
    );
    assert_eq!(
        rig.amdgpu.import_output_target(&bad_offset).unwrap_err(),
        RendererError::UnsupportedFormat
    );

    // 7. Dropping AmdGpuRenderer while a frame is in flight waits cleanly without hanging or faulting.
    let mut drop_renderer = AmdGpuRenderer::from_drm(&rig.drm).expect("drop test renderer");
    let drop_quad = green_quad(&mut drop_renderer);
    let (drop_target, drop_completion) = render_offscreen(
        &mut drop_renderer,
        vec![drop_quad],
        64,
        64,
        OutputPresentationTransform::FlipY,
        RenderSyncMode::ExplicitInFence,
        None,
    );
    assert!(drop_completion.in_fence_fd.is_some());
    drop(drop_completion);
    drop(drop_target);
    drop(drop_renderer);
}

#[test]
fn live_compare_vulkan_textured_quads_shm_rgba_and_alpha() {
    let Some(mut rig) = open_test_rig() else {
        eprintln!(
            "skipping live_compare_vulkan_textured_quads_shm_rgba_and_alpha: no Navi 31 node"
        );
        return;
    };

    // 1. ARGB8888 SHM solid and multi-row, plus sub-rect quad placement.
    let green = [0_u8, 255, 0, 255];
    let blue = [255_u8, 0, 0, 255];
    let mut rows = solid(green, 2, 1);
    rows.extend(solid(blue, 2, 1));
    let amd_rows = rig
        .amdgpu
        .import_shm(ShmImage {
            bytes: &rows,
            width: 2,
            height: 2,
            stride: 8,
            fourcc: DrmFourcc::Argb8888,
        })
        .expect("amdgpu rows");
    let vk_rows = rig
        .vulkan
        .import_shm(ShmImage {
            bytes: &rows,
            width: 2,
            height: 2,
            stride: 8,
            fourcc: DrmFourcc::Argb8888,
        })
        .expect("vulkan rows");
    let amd_out = paint_offscreen(
        &mut rig.amdgpu,
        vec![simple_element(Rc::clone(&amd_rows), 0, 0, 2, 2)],
        2,
        2,
        OutputPresentationTransform::FlipY,
        None,
    );
    let vk_out = paint_offscreen(
        &mut rig.vulkan,
        vec![simple_element(Rc::clone(&vk_rows), 0, 0, 2, 2)],
        2,
        2,
        OutputPresentationTransform::FlipY,
        None,
    );
    assert_ne!(pixel(&amd_out, 2, 0, 0), pixel(&amd_out, 2, 0, 1));
    assert_pixels_close("argb8888 rows", &amd_out, &vk_out, 0);

    // Sub-rect placement (2x2 quad at (1, 1) in 4x4 target).
    let amd_placed = paint_offscreen(
        &mut rig.amdgpu,
        vec![simple_element(amd_rows, 1, 1, 2, 2)],
        4,
        4,
        OutputPresentationTransform::FlipY,
        Some([0.1, 0.2, 0.3, 1.0]),
    );
    let vk_placed = paint_offscreen(
        &mut rig.vulkan,
        vec![simple_element(vk_rows, 1, 1, 2, 2)],
        4,
        4,
        OutputPresentationTransform::FlipY,
        Some([0.1, 0.2, 0.3, 1.0]),
    );
    assert_pixels_close("argb8888 placed subrect", &amd_placed, &vk_placed, 0);

    // 2. XRGB8888 opaque sampling (alpha byte = 0 must sample as A = 255 even when blended).
    let xrgb_pixel = [10_u8, 40, 250, 0];
    let amd_xrgb = rig
        .amdgpu
        .import_shm(ShmImage {
            bytes: &xrgb_pixel,
            width: 1,
            height: 1,
            stride: 4,
            fourcc: DrmFourcc::Xrgb8888,
        })
        .expect("amdgpu xrgb");
    let vk_xrgb = rig
        .vulkan
        .import_shm(ShmImage {
            bytes: &xrgb_pixel,
            width: 1,
            height: 1,
            stride: 4,
            fourcc: DrmFourcc::Xrgb8888,
        })
        .expect("vulkan xrgb");
    let amd_xrgb_out = paint_offscreen(
        &mut rig.amdgpu,
        vec![tex_element(
            Rc::clone(&amd_xrgb),
            0,
            0,
            1,
            1,
            true,
            u8::MAX,
            u32::MAX,
            Mat3::identity(),
        )],
        1,
        1,
        OutputPresentationTransform::FlipY,
        None,
    );
    let vk_xrgb_out = paint_offscreen(
        &mut rig.vulkan,
        vec![tex_element(
            Rc::clone(&vk_xrgb),
            0,
            0,
            1,
            1,
            true,
            u8::MAX,
            u32::MAX,
            Mat3::identity(),
        )],
        1,
        1,
        OutputPresentationTransform::FlipY,
        None,
    );
    assert_eq!(amd_xrgb_out, [10, 40, 250, 255]);
    assert_pixels_close("xrgb8888 opaque blend", &amd_xrgb_out, &vk_xrgb_out, 0);

    // 3. upload_rgba (RGBA -> BGRA channel order).
    let rgba = solid([255, 40, 10, 255], 2, 2);
    let amd_rgba = rig.amdgpu.upload_rgba(&rgba, 2, 2).expect("amdgpu rgba");
    let vk_rgba = rig.vulkan.upload_rgba(&rgba, 2, 2).expect("vulkan rgba");
    let amd_rgba_out = paint_offscreen(
        &mut rig.amdgpu,
        vec![simple_element(amd_rgba, 0, 0, 2, 2)],
        2,
        2,
        OutputPresentationTransform::FlipY,
        None,
    );
    let vk_rgba_out = paint_offscreen(
        &mut rig.vulkan,
        vec![simple_element(vk_rgba, 0, 0, 2, 2)],
        2,
        2,
        OutputPresentationTransform::FlipY,
        None,
    );
    assert_eq!(&amd_rgba_out[..4], &[10, 40, 255, 255]);
    assert_pixels_close("upload_rgba", &amd_rgba_out, &vk_rgba_out, 0);

    // 4. alpha < 255 and alpha_multiplier (on ARGB8888 and XRGB8888).
    let amd_alpha_tex = rig
        .amdgpu
        .upload_rgba(&[20, 200, 80, 255], 1, 1)
        .expect("amd alpha");
    let vk_alpha_tex = rig
        .vulkan
        .upload_rgba(&[20, 200, 80, 255], 1, 1)
        .expect("vk alpha");
    let amd_alpha_out = paint_offscreen(
        &mut rig.amdgpu,
        vec![tex_element(
            Rc::clone(&amd_alpha_tex),
            0,
            0,
            1,
            1,
            true,
            128,
            u32::MAX,
            Mat3::identity(),
        )],
        1,
        1,
        OutputPresentationTransform::FlipY,
        Some([0.2, 0.1, 0.4, 1.0]),
    );
    let vk_alpha_out = paint_offscreen(
        &mut rig.vulkan,
        vec![tex_element(
            Rc::clone(&vk_alpha_tex),
            0,
            0,
            1,
            1,
            true,
            128,
            u32::MAX,
            Mat3::identity(),
        )],
        1,
        1,
        OutputPresentationTransform::FlipY,
        Some([0.2, 0.1, 0.4, 1.0]),
    );
    assert_pixels_close("alpha 128 over clear", &amd_alpha_out, &vk_alpha_out, 1);

    let factor = (0.51 * f64::from(u32::MAX)) as u32;
    let white = [255_u8, 255, 255, 255];
    for (label, tex_amd, tex_vk) in [
        ("alpha_multiplier argb", amd_alpha_tex, vk_alpha_tex),
        ("alpha_multiplier xrgb", amd_xrgb, vk_xrgb),
    ] {
        let amd_bg = rig.amdgpu.upload_rgba(&white, 1, 1).expect("amd bg");
        let vk_bg = rig.vulkan.upload_rgba(&white, 1, 1).expect("vk bg");
        let amd_mul = paint_offscreen(
            &mut rig.amdgpu,
            vec![
                simple_element(amd_bg, 0, 0, 1, 1),
                tex_element(tex_amd, 0, 0, 1, 1, false, 200, factor, Mat3::identity()),
            ],
            1,
            1,
            OutputPresentationTransform::FlipY,
            None,
        );
        let vk_mul = paint_offscreen(
            &mut rig.vulkan,
            vec![
                simple_element(vk_bg, 0, 0, 1, 1),
                tex_element(tex_vk, 0, 0, 1, 1, false, 200, factor, Mat3::identity()),
            ],
            1,
            1,
            OutputPresentationTransform::FlipY,
            None,
        );
        assert_pixels_close(label, &amd_mul, &vk_mul, 1);
    }

    // 5. tex_transform: sub-rect crop + 90 deg rotation + flip transform.
    // 4x4 RGBA texture with 4 distinct 2x2 quadrants:
    //   top-left: red, top-right: green, bottom-left: blue, bottom-right: yellow
    let mut atlas = Vec::with_capacity(4 * 4 * 4);
    for y in 0..4 {
        for x in 0..4 {
            let color = match (x < 2, y < 2) {
                (true, true) => [255_u8, 0, 0, 255],
                (false, true) => [0, 255, 0, 255],
                (true, false) => [0, 0, 255, 255],
                (false, false) => [255, 255, 0, 255],
            };
            atlas.extend_from_slice(&color);
        }
    }
    let amd_atlas = rig.amdgpu.upload_rgba(&atlas, 4, 4).expect("amd atlas");
    let vk_atlas = rig.vulkan.upload_rgba(&atlas, 4, 4).expect("vk atlas");

    let transforms = [
        (
            "crop bottom-right",
            surface_sample_transform(
                SizeI { width: 4, height: 4 },
                BufferTransform::Normal,
                1,
                SurfaceViewport {
                    src: Some(RectF { x: 2.0, y: 2.0, width: 2.0, height: 2.0 }),
                    dst: None,
                },
            ),
        ),
        (
            "rotate 90",
            surface_sample_transform(
                SizeI { width: 4, height: 4 },
                BufferTransform::Rotate90,
                1,
                SurfaceViewport::default(),
            ),
        ),
        (
            "flip",
            surface_sample_transform(
                SizeI { width: 4, height: 4 },
                BufferTransform::Flip,
                1,
                SurfaceViewport::default(),
            ),
        ),
        (
            "crop top-right + flip_rotate_90",
            surface_sample_transform(
                SizeI { width: 4, height: 4 },
                BufferTransform::FlipRotate90,
                1,
                SurfaceViewport {
                    src: Some(RectF { x: 0.0, y: 0.0, width: 4.0, height: 2.0 }),
                    dst: None,
                },
            ),
        ),
    ];

    for (label, mat) in transforms {
        let amd_tf = paint_offscreen(
            &mut rig.amdgpu,
            vec![tex_element(Rc::clone(&amd_atlas), 0, 0, 4, 4, false, u8::MAX, u32::MAX, mat)],
            4,
            4,
            OutputPresentationTransform::FlipY,
            None,
        );
        let vk_tf = paint_offscreen(
            &mut rig.vulkan,
            vec![tex_element(Rc::clone(&vk_atlas), 0, 0, 4, 4, false, u8::MAX, u32::MAX, mat)],
            4,
            4,
            OutputPresentationTransform::FlipY,
            None,
        );
        assert_pixels_close(label, &amd_tf, &vk_tf, 0);
    }
}

#[test]
fn live_compare_vulkan_blending_transforms_and_damage_preservation() {
    let Some(mut rig) = open_test_rig() else {
        eprintln!(
            "skipping live_compare_vulkan_blending_transforms_and_damage_preservation: no Navi 31 node"
        );
        return;
    };

    // 1. Layered premultiplied blending.
    let bg = solid([0, 0, 255, 255], 4, 4); // red in ARGB8888 (BGRA bytes)
    let fg_full = solid([0, 255, 0, 255], 4, 4); // green
    let fg_premul = solid([128, 0, 0, 128], 2, 2); // premultiplied 50% blue
    let make_layers = |r: &mut dyn Renderer| {
        let t_bg = r
            .import_shm(ShmImage {
                bytes: &bg,
                width: 4,
                height: 4,
                stride: 16,
                fourcc: DrmFourcc::Argb8888,
            })
            .expect("bg");
        let t_fg1 = r
            .import_shm(ShmImage {
                bytes: &fg_full,
                width: 4,
                height: 4,
                stride: 16,
                fourcc: DrmFourcc::Argb8888,
            })
            .expect("fg1");
        let t_fg2 = r
            .import_shm(ShmImage {
                bytes: &fg_premul,
                width: 2,
                height: 2,
                stride: 8,
                fourcc: DrmFourcc::Argb8888,
            })
            .expect("fg2");
        vec![
            simple_element(t_bg, 0, 0, 4, 4),
            tex_element(t_fg1, 0, 0, 4, 4, true, 128, u32::MAX, Mat3::identity()),
            tex_element(
                t_fg2,
                1,
                1,
                2,
                2,
                true,
                200,
                (0.75 * f64::from(u32::MAX)) as u32,
                Mat3::identity(),
            ),
        ]
    };
    let amd_layer_elems = make_layers(&mut rig.amdgpu);
    let amd_layers = paint_offscreen(
        &mut rig.amdgpu,
        amd_layer_elems,
        4,
        4,
        OutputPresentationTransform::FlipY,
        None,
    );
    let vk_layer_elems = make_layers(&mut rig.vulkan);
    let vk_layers = paint_offscreen(
        &mut rig.vulkan,
        vk_layer_elems,
        4,
        4,
        OutputPresentationTransform::FlipY,
        None,
    );
    assert_ne!(pixel(&amd_layers, 4, 0, 0), pixel(&amd_layers, 4, 1, 1));
    assert_pixels_close("layered premultiplied blend", &amd_layers, &vk_layers, 1);

    // 2. OutputPresentationTransform::Normal vs FlipY.
    let mut two_rows = solid([0, 255, 0, 255], 4, 2);
    two_rows.extend(solid([0, 0, 255, 255], 4, 2));
    let amd_tex = rig
        .amdgpu
        .import_shm(ShmImage {
            bytes: &two_rows,
            width: 4,
            height: 4,
            stride: 16,
            fourcc: DrmFourcc::Argb8888,
        })
        .expect("amd two_rows");
    let vk_tex = rig
        .vulkan
        .import_shm(ShmImage {
            bytes: &two_rows,
            width: 4,
            height: 4,
            stride: 16,
            fourcc: DrmFourcc::Argb8888,
        })
        .expect("vk two_rows");

    let amd_flip = paint_offscreen(
        &mut rig.amdgpu,
        vec![simple_element(Rc::clone(&amd_tex), 0, 0, 4, 4)],
        4,
        4,
        OutputPresentationTransform::FlipY,
        None,
    );
    let vk_flip = paint_offscreen(
        &mut rig.vulkan,
        vec![simple_element(Rc::clone(&vk_tex), 0, 0, 4, 4)],
        4,
        4,
        OutputPresentationTransform::FlipY,
        None,
    );
    let amd_normal = paint_offscreen(
        &mut rig.amdgpu,
        vec![simple_element(amd_tex, 0, 0, 4, 4)],
        4,
        4,
        OutputPresentationTransform::Normal,
        None,
    );
    let vk_normal = paint_offscreen(
        &mut rig.vulkan,
        vec![simple_element(vk_tex, 0, 0, 4, 4)],
        4,
        4,
        OutputPresentationTransform::Normal,
        None,
    );
    assert_ne!(
        pixel(&amd_flip, 4, 0, 0),
        pixel(&amd_normal, 4, 0, 0),
        "Normal and FlipY must flip row order"
    );
    assert_pixels_close("presentation FlipY", &amd_flip, &vk_flip, 0);
    assert_pixels_close("presentation Normal", &amd_normal, &vk_normal, 0);

    // 3. Multi-frame scanout preserve_contents: true damage preservation (clear to OUTPUT_BACKGROUND & clear_color).
    let green_8x4 = solid([0, 255, 0, 255], 8, 4);
    let amd_green = rig
        .amdgpu
        .import_shm(ShmImage {
            bytes: &green_8x4,
            width: 8,
            height: 4,
            stride: 32,
            fourcc: DrmFourcc::Argb8888,
        })
        .expect("amd green");
    let vk_green = rig
        .vulkan
        .import_shm(ShmImage {
            bytes: &green_8x4,
            width: 8,
            height: 4,
            stride: 32,
            fourcc: DrmFourcc::Argb8888,
        })
        .expect("vk green");

    for (label, presentation, second_clear) in [
        ("damage preserve FlipY default bg", OutputPresentationTransform::FlipY, None),
        (
            "damage preserve Normal explicit clear",
            OutputPresentationTransform::Normal,
            Some([1.0, 0.0, 0.0, 1.0]),
        ),
    ] {
        let amd_bo = create_linear_scanout_bo(&rig.gbm, 8, 4, DrmFourcc::Xrgb8888);
        let vk_bo = create_linear_scanout_bo(&rig.gbm, 8, 4, DrmFourcc::Xrgb8888);
        let mut amd_target = rig
            .amdgpu
            .import_output_target(amd_bo.dmabuf().expect("amd dmabuf"))
            .expect("amd output target");
        let mut vk_target = rig
            .vulkan
            .import_output_target(vk_bo.dmabuf().expect("vk dmabuf"))
            .expect("vk output target");

        let full = DamageRegion::from_rect(RectI::new(0, 0, 8, 4).expect("full"));
        let amd_recipe1 = OutputFrameRecipe {
            elements: vec![simple_element(Rc::clone(&amd_green), 0, 0, 8, 4)],
        };
        let vk_recipe1 = OutputFrameRecipe {
            elements: vec![simple_element(Rc::clone(&vk_green), 0, 0, 8, 4)],
        };
        rig.amdgpu
            .render(
                &mut *amd_target,
                RenderFrame {
                    recipe: &amd_recipe1,
                    damage: &full,
                    preserve_contents: false,
                    presentation_transform: presentation,
                    sync_mode: RenderSyncMode::BlockingFinishFallback,
                    blur_reference: None,
                    clear_color: None,
                    linear_blend: None,
                    supersample: None,
                    supersample_damage: None,
                },
            )
            .expect("amd frame 1");
        rig.vulkan
            .render(
                &mut *vk_target,
                RenderFrame {
                    recipe: &vk_recipe1,
                    damage: &full,
                    preserve_contents: false,
                    presentation_transform: presentation,
                    sync_mode: RenderSyncMode::BlockingFinishFallback,
                    blur_reference: None,
                    clear_color: None,
                    linear_blend: None,
                    supersample: None,
                    supersample_damage: None,
                },
            )
            .expect("vk frame 1");

        let damaged = DamageRegion::from_rect(RectI::new(0, 0, 4, 2).expect("damaged corner"));
        let empty = OutputFrameRecipe { elements: Vec::new() };
        rig.amdgpu
            .render(
                &mut *amd_target,
                RenderFrame {
                    recipe: &empty,
                    damage: &damaged,
                    preserve_contents: true,
                    presentation_transform: presentation,
                    sync_mode: RenderSyncMode::BlockingFinishFallback,
                    blur_reference: None,
                    clear_color: second_clear,
                    linear_blend: None,
                    supersample: None,
                    supersample_damage: None,
                },
            )
            .expect("amd frame 2");
        rig.vulkan
            .render(
                &mut *vk_target,
                RenderFrame {
                    recipe: &empty,
                    damage: &damaged,
                    preserve_contents: true,
                    presentation_transform: presentation,
                    sync_mode: RenderSyncMode::BlockingFinishFallback,
                    blur_reference: None,
                    clear_color: second_clear,
                    linear_blend: None,
                    supersample: None,
                    supersample_damage: None,
                },
            )
            .expect("vk frame 2");

        let amd_read = read_target(&mut rig.amdgpu, &*amd_target, 8, 4);
        let vk_read = read_target(&mut rig.vulkan, &*vk_target, 8, 4);
        assert_pixels_close(label, &amd_read, &vk_read, 0);

        let bg_expected = match second_clear {
            Some(_) => [0, 0, 255, 255],
            None => [
                (OUTPUT_BACKGROUND[2] * 255.0).round() as u8,
                (OUTPUT_BACKGROUND[1] * 255.0).round() as u8,
                (OUTPUT_BACKGROUND[0] * 255.0).round() as u8,
                255,
            ],
        };
        let (damaged_y, preserved_y) = match presentation {
            OutputPresentationTransform::FlipY => (0, 2),
            OutputPresentationTransform::Normal => (3, 0),
        };
        assert_eq!(pixel(&amd_read, 8, 0, damaged_y), &bg_expected);
        assert_eq!(pixel(&amd_read, 8, 6, preserved_y), &[0, 255, 0, 255]);
    }
}

/// Little-endian `2:10:10:10`. `argb_order` stores blue in the low 10 bits.
fn pack_2101010(red: u32, green: u32, blue: u32, alpha: u32, argb_order: bool) -> [u8; 4] {
    let (low, high) = if argb_order { (blue, red) } else { (red, blue) };
    let word =
        (low & 0x3ff) | ((green & 0x3ff) << 10) | ((high & 0x3ff) << 20) | ((alpha & 0x3) << 30);
    word.to_le_bytes()
}

/// Round a non-negative finite value to binary16.
fn f16_bits(value: f32) -> u16 {
    if value == 0.0 {
        return 0;
    }
    assert!(value.is_finite() && value > 0.0, "fp16 test value {value}");
    let bits = value.to_bits();
    let exponent = ((bits >> 23) & 0xff) as i32 - 127 + 15;
    let mantissa = bits & 0x7fffff;
    assert!((1..31).contains(&exponent), "fp16 exponent for {value}");
    let mut result = ((exponent as u16) << 10) | ((mantissa >> 13) as u16);
    let remainder = mantissa & 0x1fff;
    if remainder > 0x1000 || (remainder == 0x1000 && (mantissa & 0x2000) != 0) {
        result += 1;
    }
    result
}

fn fp16_pixel(red: f32, green: f32, blue: f32, alpha: f32) -> [u8; 8] {
    let mut bytes = [0_u8; 8];
    for (index, value) in [red, green, blue, alpha].into_iter().enumerate() {
        bytes[index * 2..index * 2 + 2].copy_from_slice(&f16_bits(value).to_le_bytes());
    }
    bytes
}

#[test]
fn live_compare_vulkan_10bit_fp16_and_readback_semantics() {
    let Some(mut rig) = open_test_rig() else {
        eprintln!(
            "skipping live_compare_vulkan_10bit_fp16_and_readback_semantics: no Navi 31 node"
        );
        return;
    };

    // 1. All four 10-bit SHM formats compared against VulkanRenderer (tolerance <= 1 LSB).
    let samples = [(0_u32, 1023, 512), (341, 682, 512), (682, 341, 512), (1023, 0, 512)];
    let ten_bit_cases = [
        (DrmFourcc::Xrgb2101010, true, 0_u32, true),
        (DrmFourcc::Argb2101010, true, 1, true),
        (DrmFourcc::Xbgr2101010, false, 0, true),
        (DrmFourcc::Abgr2101010, false, 3, false),
    ];
    for (fourcc, argb_order, alpha_2bit, blend) in ten_bit_cases {
        let mut bytes = Vec::with_capacity(samples.len() * 4);
        for (red, green, blue) in samples {
            bytes.extend(pack_2101010(red, green, blue, alpha_2bit, argb_order));
        }
        let amd_tex = rig
            .amdgpu
            .import_shm(ShmImage { bytes: &bytes, width: 4, height: 1, stride: 16, fourcc })
            .expect("amd 10-bit");
        let vk_tex = rig
            .vulkan
            .import_shm(ShmImage { bytes: &bytes, width: 4, height: 1, stride: 16, fourcc })
            .expect("vk 10-bit");
        let amd_out = paint_offscreen(
            &mut rig.amdgpu,
            vec![tex_element(amd_tex, 0, 0, 4, 1, blend, u8::MAX, u32::MAX, Mat3::identity())],
            4,
            1,
            OutputPresentationTransform::FlipY,
            None,
        );
        let vk_out = paint_offscreen(
            &mut rig.vulkan,
            vec![tex_element(vk_tex, 0, 0, 4, 1, blend, u8::MAX, u32::MAX, Mat3::identity())],
            4,
            1,
            OutputPresentationTransform::FlipY,
            None,
        );
        assert_pixels_close(&format!("10-bit SHM {fourcc:?}"), &amd_out, &vk_out, 1);
    }

    // 2. Both FP16 SHM formats compared against VulkanRenderer (tolerance <= 1 LSB).
    for (fourcc, alpha, blend) in [
        (DrmFourcc::Abgr16161616f, 0.5_f32, true),
        (DrmFourcc::Abgr16161616f, 1.0_f32, false),
        (DrmFourcc::Xbgr16161616f, 0.0_f32, true),
    ] {
        let mut bytes = Vec::with_capacity(16);
        bytes.extend_from_slice(&fp16_pixel(0.5, 0.25, 0.125, alpha));
        bytes.extend_from_slice(&fp16_pixel(0.25, 0.5, 0.375, alpha));
        let amd_tex = rig
            .amdgpu
            .import_shm(ShmImage { bytes: &bytes, width: 2, height: 1, stride: 16, fourcc })
            .expect("amd fp16");
        let vk_tex = rig
            .vulkan
            .import_shm(ShmImage { bytes: &bytes, width: 2, height: 1, stride: 16, fourcc })
            .expect("vk fp16");
        let amd_out = paint_offscreen(
            &mut rig.amdgpu,
            vec![tex_element(amd_tex, 0, 0, 2, 1, blend, u8::MAX, u32::MAX, Mat3::identity())],
            2,
            1,
            OutputPresentationTransform::FlipY,
            Some([0.1, 0.2, 0.3, 1.0]),
        );
        let vk_out = paint_offscreen(
            &mut rig.vulkan,
            vec![tex_element(vk_tex, 0, 0, 2, 1, blend, u8::MAX, u32::MAX, Mat3::identity())],
            2,
            1,
            OutputPresentationTransform::FlipY,
            Some([0.1, 0.2, 0.3, 1.0]),
        );
        assert_pixels_close(&format!("fp16 SHM {fourcc:?} alpha={alpha}"), &amd_out, &vk_out, 1);
    }

    // 3. 10-bit linear scanout OutputTarget (Xrgb2101010 & Xbgr2101010): clear + render + readback to ARGB8888 with A = 255.
    let quad_rgba = [220_u8, 120, 40, 255, 30, 190, 240, 255, 80, 60, 200, 255, 10, 250, 90, 255];
    for fourcc in [DrmFourcc::Xrgb2101010, DrmFourcc::Xbgr2101010] {
        let amd_bo = create_linear_scanout_bo(&rig.gbm, 4, 4, fourcc);
        let vk_bo = create_linear_scanout_bo(&rig.gbm, 4, 4, fourcc);
        let mut amd_target = rig
            .amdgpu
            .import_output_target(amd_bo.dmabuf().expect("amd 10-bit dmabuf"))
            .expect("amd 10-bit output target");
        let mut vk_target = rig
            .vulkan
            .import_output_target(vk_bo.dmabuf().expect("vk 10-bit dmabuf"))
            .expect("vk 10-bit output target");

        let amd_quad = rig.amdgpu.upload_rgba(&quad_rgba, 2, 2).expect("amd quad");
        let vk_quad = rig.vulkan.upload_rgba(&quad_rgba, 2, 2).expect("vk quad");
        let full = DamageRegion::from_rect(RectI::new(0, 0, 4, 4).expect("full"));
        for (renderer, target, tex) in [
            (
                &mut rig.amdgpu as &mut dyn Renderer,
                &mut *amd_target as &mut dyn RenderTarget,
                amd_quad,
            ),
            (
                &mut rig.vulkan as &mut dyn Renderer,
                &mut *vk_target as &mut dyn RenderTarget,
                vk_quad,
            ),
        ] {
            let recipe = OutputFrameRecipe { elements: vec![simple_element(tex, 1, 1, 2, 2)] };
            renderer
                .render(
                    target,
                    RenderFrame {
                        recipe: &recipe,
                        damage: &full,
                        preserve_contents: false,
                        presentation_transform: OutputPresentationTransform::FlipY,
                        sync_mode: RenderSyncMode::BlockingFinishFallback,
                        blur_reference: None,
                        clear_color: Some([0.2, 0.4, 0.8, 0.0]),
                        linear_blend: None,
                        supersample: None,
                        supersample_damage: None,
                    },
                )
                .expect("render 10-bit output target");
        }
        let amd_read = read_target(&mut rig.amdgpu, &*amd_target, 4, 4);
        let vk_read = read_target(&mut rig.vulkan, &*vk_target, 4, 4);
        for px in amd_read.chunks_exact(4) {
            assert_eq!(px[3], 255, "10-bit {fourcc:?} readback must have A=255, got {px:?}");
        }
        assert_pixels_close(&format!("10-bit OutputTarget {fourcc:?}"), &amd_read, &vk_read, 1);
    }

    // 4. Xrgb8888 linear scanout OutputTarget readback preserves raw byte-3 identically to VulkanRenderer.
    let amd_xrgb_bo = create_linear_scanout_bo(&rig.gbm, 4, 4, DrmFourcc::Xrgb8888);
    let vk_xrgb_bo = create_linear_scanout_bo(&rig.gbm, 4, 4, DrmFourcc::Xrgb8888);
    let mut amd_xrgb_target = rig
        .amdgpu
        .import_output_target(amd_xrgb_bo.dmabuf().expect("amd xrgb dmabuf"))
        .expect("amd xrgb output target");
    let mut vk_xrgb_target = rig
        .vulkan
        .import_output_target(vk_xrgb_bo.dmabuf().expect("vk xrgb dmabuf"))
        .expect("vk xrgb output target");
    let full = DamageRegion::from_rect(RectI::new(0, 0, 4, 4).expect("full"));
    let empty = OutputFrameRecipe { elements: Vec::new() };
    for (renderer, target) in [
        (&mut rig.amdgpu as &mut dyn Renderer, &mut *amd_xrgb_target as &mut dyn RenderTarget),
        (&mut rig.vulkan as &mut dyn Renderer, &mut *vk_xrgb_target as &mut dyn RenderTarget),
    ] {
        renderer
            .render(
                target,
                RenderFrame {
                    recipe: &empty,
                    damage: &full,
                    preserve_contents: false,
                    presentation_transform: OutputPresentationTransform::FlipY,
                    sync_mode: RenderSyncMode::BlockingFinishFallback,
                    blur_reference: None,
                    clear_color: Some([0.1, 0.2, 0.3, 0.5]),
                    linear_blend: None,
                    supersample: None,
                    supersample_damage: None,
                },
            )
            .expect("render xrgb8888 raw byte-3");
    }
    let amd_xrgb_read = read_target(&mut rig.amdgpu, &*amd_xrgb_target, 4, 4);
    let vk_xrgb_read = read_target(&mut rig.vulkan, &*vk_xrgb_target, 4, 4);
    assert!(
        amd_xrgb_read[3] >= 127 && amd_xrgb_read[3] <= 129,
        "Xrgb8888 output readback must preserve raw byte 3 (~128), got {}",
        amd_xrgb_read[3]
    );
    assert_pixels_close("Xrgb8888 raw byte-3 readback", &amd_xrgb_read, &vk_xrgb_read, 1);

    // 4b. Sub-rect readback (rect.x > 0, rect.y > 0, stride > rect.width * 4) and invalid bounds.
    let mut atlas_4x4 = Vec::with_capacity(4 * 4 * 4);
    for y in 0..4_u8 {
        for x in 0..4_u8 {
            atlas_4x4.extend_from_slice(&[x * 60 + 10, y * 60 + 20, (x + y) * 30 + 30, 255]);
        }
    }
    let amd_atlas_tex = rig
        .amdgpu
        .import_shm(ShmImage {
            bytes: &atlas_4x4,
            width: 4,
            height: 4,
            stride: 16,
            fourcc: DrmFourcc::Argb8888,
        })
        .expect("amd 4x4 atlas");
    let vk_atlas_tex = rig
        .vulkan
        .import_shm(ShmImage {
            bytes: &atlas_4x4,
            width: 4,
            height: 4,
            stride: 16,
            fourcc: DrmFourcc::Argb8888,
        })
        .expect("vk 4x4 atlas");
    let (amd_sub_target, _) = render_offscreen(
        &mut rig.amdgpu,
        vec![simple_element(amd_atlas_tex, 0, 0, 4, 4)],
        4,
        4,
        OutputPresentationTransform::FlipY,
        RenderSyncMode::BlockingFinishFallback,
        None,
    );
    let (vk_sub_target, _) = render_offscreen(
        &mut rig.vulkan,
        vec![simple_element(vk_atlas_tex, 0, 0, 4, 4)],
        4,
        4,
        OutputPresentationTransform::FlipY,
        RenderSyncMode::BlockingFinishFallback,
        None,
    );
    let sub_rect = RectI::new(1, 1, 2, 2).expect("subrect");
    let sub_stride = 16; // > rect.width * 4 (8)
    let mut amd_sub_buf = vec![0xAA_u8; sub_stride * 2];
    let mut vk_sub_buf = vec![0xAA_u8; sub_stride * 2];
    rig.amdgpu
        .readback(&*amd_sub_target, sub_rect, sub_stride, &mut amd_sub_buf)
        .expect("amd subrect readback");
    rig.vulkan
        .readback(&*vk_sub_target, sub_rect, sub_stride, &mut vk_sub_buf)
        .expect("vk subrect readback");
    assert_eq!(
        amd_sub_buf, vk_sub_buf,
        "sub-rect strided readback must match Vulkan byte-for-byte"
    );
    assert_eq!(&amd_sub_buf[0..4], &[70, 80, 90, 255]); // (1, 1)
    assert_eq!(&amd_sub_buf[4..8], &[130, 80, 120, 255]); // (2, 1)
    assert_eq!(&amd_sub_buf[8..16], &[0xAA; 8]); // row 0 padding untouched
    assert_eq!(&amd_sub_buf[16..20], &[70, 140, 120, 255]); // (1, 2)
    assert_eq!(&amd_sub_buf[20..24], &[130, 140, 150, 255]); // (2, 2)
    assert_eq!(&amd_sub_buf[24..32], &[0xAA; 8]); // row 1 padding untouched

    let mut invalid_buf = [0_u8; 32];
    assert_eq!(
        rig.amdgpu.readback(
            &*amd_sub_target,
            RectI::new(-1, 0, 2, 2).unwrap(),
            8,
            &mut invalid_buf
        ),
        Err(RendererError::ReadbackFailed)
    );
    assert_eq!(
        rig.amdgpu
            .readback(&*amd_sub_target, RectI::new(3, 1, 2, 2).unwrap(), 8, &mut invalid_buf),
        Err(RendererError::ReadbackFailed)
    );
    assert_eq!(
        rig.amdgpu
            .readback(&*amd_sub_target, RectI::new(1, 3, 2, 2).unwrap(), 8, &mut invalid_buf),
        Err(RendererError::ReadbackFailed)
    );
    assert_eq!(
        rig.amdgpu
            .readback(&*amd_sub_target, RectI::new(0, 0, 2, 2).unwrap(), 4, &mut invalid_buf),
        Err(RendererError::ReadbackFailed)
    );
    assert_eq!(
        rig.amdgpu.readback(
            &*amd_sub_target,
            RectI::new(0, 0, 2, 2).unwrap(),
            8,
            &mut invalid_buf[..15],
        ),
        Err(RendererError::ReadbackFailed)
    );

    // 5. Linear ARGB8888 cursor target with clear_color: Some([0.0; 4]).
    if let (Some(amd_cur_bo), Some(vk_cur_bo)) =
        (linear_cursor_bo(&rig.gbm, 4), linear_cursor_bo(&rig.gbm, 4))
    {
        if amd_cur_bo.modifier() == Modifier::LINEAR && vk_cur_bo.modifier() == Modifier::LINEAR {
            if let (Some(amd_dmabuf), Some(vk_dmabuf)) = (amd_cur_bo.dmabuf(), vk_cur_bo.dmabuf()) {
                let mut amd_cur = rig
                    .amdgpu
                    .import_output_target(amd_dmabuf)
                    .expect("amd cursor target");
                let mut vk_cur = rig
                    .vulkan
                    .import_output_target(vk_dmabuf)
                    .expect("vk cursor target");
                let cur_rgba = [
                    255, 0, 0, 255, 0, 255, 0, 255, //
                    0, 0, 255, 255, 255, 255, 0, 255,
                ];
                let amd_cur_tex = rig
                    .amdgpu
                    .upload_rgba(&cur_rgba, 2, 2)
                    .expect("amd cur tex");
                let vk_cur_tex = rig.vulkan.upload_rgba(&cur_rgba, 2, 2).expect("vk cur tex");
                for (renderer, target, tex) in [
                    (
                        &mut rig.amdgpu as &mut dyn Renderer,
                        &mut *amd_cur as &mut dyn RenderTarget,
                        amd_cur_tex,
                    ),
                    (
                        &mut rig.vulkan as &mut dyn Renderer,
                        &mut *vk_cur as &mut dyn RenderTarget,
                        vk_cur_tex,
                    ),
                ] {
                    let recipe = OutputFrameRecipe {
                        elements: vec![tex_element(
                            tex,
                            0,
                            0,
                            2,
                            2,
                            true,
                            u8::MAX,
                            u32::MAX,
                            Mat3::identity(),
                        )],
                    };
                    renderer
                        .render(
                            target,
                            RenderFrame {
                                recipe: &recipe,
                                damage: &full,
                                preserve_contents: false,
                                presentation_transform: OutputPresentationTransform::FlipY,
                                sync_mode: RenderSyncMode::BlockingFinishFallback,
                                blur_reference: None,
                                clear_color: Some([0.0, 0.0, 0.0, 0.0]),
                                linear_blend: None,
                                supersample: None,
                                supersample_damage: None,
                            },
                        )
                        .expect("cursor render");
                }
                let amd_cur_read = read_target(&mut rig.amdgpu, &*amd_cur, 4, 4);
                let vk_cur_read = read_target(&mut rig.vulkan, &*vk_cur, 4, 4);
                assert_eq!(pixel(&amd_cur_read, 4, 3, 3), &[0, 0, 0, 0]);
                assert_pixels_close("ARGB8888 cursor target", &amd_cur_read, &vk_cur_read, 0);
            }
        }
    }

    // 6. Live client dma-buf write visibility between frames.
    let amd_live_bo = create_linear_scanout_bo(&rig.gbm, 8, 4, DrmFourcc::Xrgb8888);
    let vk_live_bo = create_linear_scanout_bo(&rig.gbm, 8, 4, DrmFourcc::Xrgb8888);
    let amd_live_dmabuf = amd_live_bo.dmabuf().expect("amd live dmabuf");
    let vk_live_dmabuf = vk_live_bo.dmabuf().expect("vk live dmabuf");

    let amd_live_tex = rig
        .amdgpu
        .import_dmabuf(amd_live_dmabuf)
        .expect("amd live tex");
    let mut amd_live_out = rig
        .amdgpu
        .import_output_target(amd_live_dmabuf)
        .expect("amd live target");
    let vk_live_tex = rig
        .vulkan
        .import_dmabuf(vk_live_dmabuf)
        .expect("vk live tex");
    let mut vk_live_out = rig
        .vulkan
        .import_output_target(vk_live_dmabuf)
        .expect("vk live target");

    let full_8x4 = DamageRegion::from_rect(RectI::new(0, 0, 8, 4).expect("8x4"));
    for (color, expected_bgra, label) in [
        ([1.0_f32, 0.0, 0.0, 1.0], [0_u8, 0, 255, 255], "live dmabuf frame 1 (red)"),
        ([0.0_f32, 1.0, 0.0, 1.0], [0_u8, 255, 0, 255], "live dmabuf frame 2 (green)"),
    ] {
        for (renderer, target) in [
            (&mut rig.amdgpu as &mut dyn Renderer, &mut *amd_live_out as &mut dyn RenderTarget),
            (&mut rig.vulkan as &mut dyn Renderer, &mut *vk_live_out as &mut dyn RenderTarget),
        ] {
            renderer
                .render(
                    target,
                    RenderFrame {
                        recipe: &empty,
                        damage: &full_8x4,
                        preserve_contents: false,
                        presentation_transform: OutputPresentationTransform::FlipY,
                        sync_mode: RenderSyncMode::BlockingFinishFallback,
                        blur_reference: None,
                        clear_color: Some(color),
                        linear_blend: None,
                        supersample: None,
                        supersample_damage: None,
                    },
                )
                .expect("write live client dmabuf");
        }
        let amd_sampled = paint_offscreen(
            &mut rig.amdgpu,
            vec![simple_element(Rc::clone(&amd_live_tex), 0, 0, 8, 4)],
            8,
            4,
            OutputPresentationTransform::FlipY,
            None,
        );
        let vk_sampled = paint_offscreen(
            &mut rig.vulkan,
            vec![simple_element(Rc::clone(&vk_live_tex), 0, 0, 8, 4)],
            8,
            4,
            OutputPresentationTransform::FlipY,
            None,
        );
        assert_eq!(pixel(&amd_sampled, 8, 0, 0), &expected_bgra);
        assert_pixels_close(label, &amd_sampled, &vk_sampled, 0);
    }
}

fn shm_argb(renderer: &mut dyn Renderer, bytes: &[u8], width: i32, height: i32) -> Rc<dyn Texture> {
    renderer
        .import_shm(ShmImage {
            bytes,
            width,
            height,
            stride: width as usize * 4,
            fourcc: DrmFourcc::Argb8888,
        })
        .expect("argb8888 shm")
}

fn masked_tex_element(
    texture: Rc<dyn Texture>,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    alpha: u8,
    mask: TextureMask,
) -> FrameElement {
    let rect = RectI::new(x, y, width, height).expect("rect");
    FrameElement::Texture {
        phase: FramePhase::Content,
        element: TextureElement {
            source: TextureSource::Texture,
            texture,
            x,
            y,
            width,
            height,
            tex_transform: Mat3::identity(),
            damage: DamageRegion::from_rect(rect),
            blend: alpha < u8::MAX || !matches!(mask, TextureMask::None),
            alpha,
            alpha_multiplier: u32::MAX,
            color: None,
            alpha_mode: 0,
            yuv: None,
            mask,
            explicit_sync: false,
        },
    }
}

fn hard_ring(outer: RectI, inner: RectI) -> RoundedRing {
    RoundedRing {
        outer: RootSurfaceClip::new(outer, 0, RoundingPower::default()),
        inner: RootSurfaceClip::new(inner, 0, RoundingPower::default()),
    }
}

#[test]
fn live_compare_vulkan_all_texture_masks() {
    let Some(mut rig) = open_test_rig() else {
        eprintln!("skipping live_compare_vulkan_all_texture_masks: no Navi 31 node");
        return;
    };

    let green = [0_u8, 255, 0, 255];

    // 1. RoundedClip (4x4, r=8).
    let bytes_4x4 = solid(green, 4, 4);
    let amd_4x4 = shm_argb(&mut rig.amdgpu, &bytes_4x4, 4, 4);
    let vk_4x4 = shm_argb(&mut rig.vulkan, &bytes_4x4, 4, 4);
    let rounded_clip =
        RootSurfaceClip::new(RectI::new(0, 0, 4, 4).expect("clip"), 8, RoundingPower::default());
    let rounded_mask = TextureMask::RoundedClip { clip: rounded_clip };
    let amd_rounded = paint_offscreen(
        &mut rig.amdgpu,
        vec![masked_tex_element(Rc::clone(&amd_4x4), 0, 0, 4, 4, u8::MAX, rounded_mask.clone())],
        4,
        4,
        OutputPresentationTransform::FlipY,
        None,
    );
    let vk_rounded = paint_offscreen(
        &mut rig.vulkan,
        vec![masked_tex_element(Rc::clone(&vk_4x4), 0, 0, 4, 4, u8::MAX, rounded_mask)],
        4,
        4,
        OutputPresentationTransform::FlipY,
        None,
    );
    assert_pixels_close("RoundedClip (0,0)", pixel(&amd_rounded, 4, 0, 0), &[0, 97, 0, 97], 1);
    assert_pixels_close("RoundedClip (1,0)", pixel(&amd_rounded, 4, 1, 0), &[0, 234, 0, 234], 1);
    assert_eq!(pixel(&amd_rounded, 4, 2, 2), &green);
    assert_pixels_close("RoundedClip", &amd_rounded, &vk_rounded, 1);

    // 2. CornerRoundedClip ((2,2,4,4), r=8) keeps (0,0) unclipped while fading (2,2).
    let corner_clip = RootSurfaceClip::new(
        RectI::new(2, 2, 4, 4).expect("corner clip"),
        8,
        RoundingPower::default(),
    );
    let corner_mask = TextureMask::CornerRoundedClip { clip: corner_clip };
    let amd_corner = paint_offscreen(
        &mut rig.amdgpu,
        vec![masked_tex_element(amd_4x4, 0, 0, 4, 4, u8::MAX, corner_mask.clone())],
        4,
        4,
        OutputPresentationTransform::FlipY,
        None,
    );
    let vk_corner = paint_offscreen(
        &mut rig.vulkan,
        vec![masked_tex_element(vk_4x4, 0, 0, 4, 4, u8::MAX, corner_mask)],
        4,
        4,
        OutputPresentationTransform::FlipY,
        None,
    );
    assert_eq!(pixel(&amd_corner, 4, 0, 0), &green);
    assert_pixels_close("CornerRoundedClip (2,2)", pixel(&amd_corner, 4, 2, 2), &[0, 97, 0, 97], 1);
    assert_pixels_close("CornerRoundedClip", &amd_corner, &vk_corner, 1);

    // 3. FrameRing (8x8 outer r=2, (2,2,4,4) inner r=0).
    let bytes_8x8 = solid(green, 8, 8);
    let amd_8x8 = shm_argb(&mut rig.amdgpu, &bytes_8x8, 8, 8);
    let vk_8x8 = shm_argb(&mut rig.vulkan, &bytes_8x8, 8, 8);
    let ring = RoundedRing {
        outer: RootSurfaceClip::new(
            RectI::new(0, 0, 8, 8).expect("outer"),
            2,
            RoundingPower::default(),
        ),
        inner: RootSurfaceClip::new(
            RectI::new(2, 2, 4, 4).expect("inner"),
            0,
            RoundingPower::default(),
        ),
    };
    let ring_mask = TextureMask::FrameRing { ring };
    let amd_ring = paint_offscreen(
        &mut rig.amdgpu,
        vec![masked_tex_element(Rc::clone(&amd_8x8), 0, 0, 8, 8, u8::MAX, ring_mask.clone())],
        8,
        8,
        OutputPresentationTransform::FlipY,
        None,
    );
    let vk_ring = paint_offscreen(
        &mut rig.vulkan,
        vec![masked_tex_element(Rc::clone(&vk_8x8), 0, 0, 8, 8, u8::MAX, ring_mask)],
        8,
        8,
        OutputPresentationTransform::FlipY,
        None,
    );
    assert_eq!(pixel(&amd_ring, 8, 1, 4), &green);
    assert_eq!(pixel(&amd_ring, 8, 4, 4), &[0, 0, 0, 0]);
    assert_pixels_close("FrameRing", &amd_ring, &vk_ring, 1);

    // 4. RoundedClipUnderBorder vs RoundedClip (8x8, clip (1,1,6,6), r=3).
    let under_clip = RootSurfaceClip::new(
        RectI::new(1, 1, 6, 6).expect("under border clip"),
        3,
        RoundingPower::default(),
    );
    let plain_mask = TextureMask::RoundedClip { clip: under_clip };
    let grown_mask = TextureMask::RoundedClipUnderBorder { clip: under_clip };
    let amd_plain = paint_offscreen(
        &mut rig.amdgpu,
        vec![masked_tex_element(Rc::clone(&amd_8x8), 0, 0, 8, 8, u8::MAX, plain_mask)],
        8,
        8,
        OutputPresentationTransform::FlipY,
        None,
    );
    let amd_grown = paint_offscreen(
        &mut rig.amdgpu,
        vec![masked_tex_element(amd_8x8, 0, 0, 8, 8, u8::MAX, grown_mask.clone())],
        8,
        8,
        OutputPresentationTransform::FlipY,
        None,
    );
    let vk_grown = paint_offscreen(
        &mut rig.vulkan,
        vec![masked_tex_element(vk_8x8, 0, 0, 8, 8, u8::MAX, grown_mask)],
        8,
        8,
        OutputPresentationTransform::FlipY,
        None,
    );
    assert_eq!(pixel(&amd_plain, 8, 1, 1), &[0, 0, 0, 0]);
    assert_pixels_close(
        "RoundedClipUnderBorder (1,1)",
        pixel(&amd_grown, 8, 1, 1),
        &[0, 246, 0, 246],
        1,
    );
    assert_eq!(pixel(&amd_grown, 8, 0, 3), &[0, 0, 0, 0]);
    assert_pixels_close("RoundedClipUnderBorder", &amd_grown, &vk_grown, 1);
}

#[test]
fn live_compare_vulkan_dim_border_and_shadow() {
    let Some(mut rig) = open_test_rig() else {
        eprintln!("skipping live_compare_vulkan_dim_border_and_shadow: no Navi 31 node");
        return;
    };

    // 1. DimOverlay (r=0 and rounded r=2).
    let green_4x2 = solid([0, 255, 0, 255], 4, 2);
    let amd_4x2 = shm_argb(&mut rig.amdgpu, &green_4x2, 4, 2);
    let vk_4x2 = shm_argb(&mut rig.vulkan, &green_4x2, 4, 2);
    let dim_r0_clip =
        RootSurfaceClip::new(RectI::new(0, 0, 4, 2).expect("dim r0"), 0, RoundingPower::default());
    let dim_r0 = |tex| {
        vec![
            simple_element(tex, 0, 0, 4, 2),
            FrameElement::Effect {
                phase: FramePhase::OverWindow,
                element: EffectElement::DimOverlay { clip: dim_r0_clip, alpha: 128 },
            },
        ]
    };
    let amd_dim_r0 = paint_offscreen(
        &mut rig.amdgpu,
        dim_r0(amd_4x2),
        4,
        2,
        OutputPresentationTransform::FlipY,
        None,
    );
    let vk_dim_r0 = paint_offscreen(
        &mut rig.vulkan,
        dim_r0(vk_4x2),
        4,
        2,
        OutputPresentationTransform::FlipY,
        None,
    );
    assert!(amd_dim_r0[1] < 250, "dim must darken green, got {}", amd_dim_r0[1]);
    assert_pixels_close("DimOverlay r=0", &amd_dim_r0, &vk_dim_r0, 1);

    let green_8x8 = solid([0, 255, 0, 255], 8, 8);
    let amd_8x8 = shm_argb(&mut rig.amdgpu, &green_8x8, 8, 8);
    let vk_8x8 = shm_argb(&mut rig.vulkan, &green_8x8, 8, 8);
    let dim_r2_clip = RootSurfaceClip::new(
        RectI::new(1, 1, 6, 6).expect("dim r2"),
        2,
        RoundingPower::sanitize(3.0),
    );
    let dim_r2 = |tex| {
        vec![
            simple_element(tex, 0, 0, 8, 8),
            FrameElement::Effect {
                phase: FramePhase::OverWindow,
                element: EffectElement::DimOverlay { clip: dim_r2_clip, alpha: 160 },
            },
        ]
    };
    let amd_dim_r2 = paint_offscreen(
        &mut rig.amdgpu,
        dim_r2(amd_8x8),
        8,
        8,
        OutputPresentationTransform::FlipY,
        None,
    );
    let vk_dim_r2 = paint_offscreen(
        &mut rig.vulkan,
        dim_r2(vk_8x8),
        8,
        8,
        OutputPresentationTransform::FlipY,
        None,
    );
    assert_eq!(pixel(&amd_dim_r2, 8, 0, 0), &[0, 255, 0, 255]);
    assert!(pixel(&amd_dim_r2, 8, 4, 4)[1] < 200);
    assert_pixels_close("DimOverlay rounded r=2", &amd_dim_r2, &vk_dim_r2, 1);

    // 2. WindowBorder: hard white ring, rounded ring, and angled 45/90 deg gradient with custom RoundingPower.
    let outer_8x8 = RectI::new(0, 0, 8, 8).expect("outer");
    let inner_4x4 = RectI::new(2, 2, 4, 4).expect("inner");
    let hard_border = FrameElement::Effect {
        phase: FramePhase::OverWindow,
        element: EffectElement::WindowBorder {
            ring: hard_ring(outer_8x8, inner_4x4),
            gradient: BorderGradient {
                start_color: RgbaColor::new(255, 255, 255, 255).into(),
                end_color: RgbaColor::new(255, 255, 255, 255).into(),
                angle_degrees: 0,
            },
            alpha: u8::MAX,
        },
    };
    let amd_hard_border = paint_offscreen(
        &mut rig.amdgpu,
        vec![hard_border.clone()],
        8,
        8,
        OutputPresentationTransform::FlipY,
        None,
    );
    let vk_hard_border = paint_offscreen(
        &mut rig.vulkan,
        vec![hard_border],
        8,
        8,
        OutputPresentationTransform::FlipY,
        None,
    );
    assert_eq!(pixel(&amd_hard_border, 8, 0, 0), &[255, 255, 255, 255]);
    assert_eq!(pixel(&amd_hard_border, 8, 4, 4), &[0, 0, 0, 0]);
    assert_pixels_close("WindowBorder hard", &amd_hard_border, &vk_hard_border, 1);

    let rounded_border = FrameElement::Effect {
        phase: FramePhase::OverWindow,
        element: EffectElement::WindowBorder {
            ring: RoundedRing {
                outer: RootSurfaceClip::new(outer_8x8, 4, RoundingPower::default()),
                inner: RootSurfaceClip::new(inner_4x4, 2, RoundingPower::default()),
            },
            gradient: BorderGradient {
                start_color: RgbaColor::new(255, 255, 255, 255).into(),
                end_color: RgbaColor::new(255, 255, 255, 255).into(),
                angle_degrees: 0,
            },
            alpha: u8::MAX,
        },
    };
    let amd_rounded_border = paint_offscreen(
        &mut rig.amdgpu,
        vec![rounded_border.clone()],
        8,
        8,
        OutputPresentationTransform::FlipY,
        None,
    );
    let vk_rounded_border = paint_offscreen(
        &mut rig.vulkan,
        vec![rounded_border],
        8,
        8,
        OutputPresentationTransform::FlipY,
        None,
    );
    assert_eq!(pixel(&amd_rounded_border, 8, 0, 0), &[0, 0, 0, 0]);
    assert_pixels_close(
        "WindowBorder rounded (1,1)",
        pixel(&amd_rounded_border, 8, 1, 1),
        &[246, 246, 246, 246],
        1,
    );
    assert_pixels_close(
        "WindowBorder rounded (2,2)",
        pixel(&amd_rounded_border, 8, 2, 2),
        &[158, 158, 158, 158],
        1,
    );
    assert_eq!(pixel(&amd_rounded_border, 8, 4, 4), &[0, 0, 0, 0]);
    assert_pixels_close("WindowBorder rounded", &amd_rounded_border, &vk_rounded_border, 1);

    let custom_power = RoundingPower::sanitize(3.0);
    for (angle, alpha) in [(45, 255_u8), (90, 200_u8)] {
        let grad_border = FrameElement::Effect {
            phase: FramePhase::OverWindow,
            element: EffectElement::WindowBorder {
                ring: RoundedRing {
                    outer: RootSurfaceClip::new(outer_8x8, 3, custom_power),
                    inner: RootSurfaceClip::new(inner_4x4, 1, custom_power),
                },
                gradient: BorderGradient {
                    start_color: RgbaColor::new(255, 40, 20, 255).into(),
                    end_color: RgbaColor::new(20, 120, 255, 255).into(),
                    angle_degrees: angle,
                },
                alpha,
            },
        };
        let amd_grad = paint_offscreen(
            &mut rig.amdgpu,
            vec![grad_border.clone()],
            8,
            8,
            OutputPresentationTransform::FlipY,
            None,
        );
        let vk_grad = paint_offscreen(
            &mut rig.vulkan,
            vec![grad_border],
            8,
            8,
            OutputPresentationTransform::FlipY,
            None,
        );
        assert_ne!(
            pixel(&amd_grad, 8, 1, 1),
            pixel(&amd_grad, 8, 6, 6),
            "angled gradient border angle={angle} must vary across corners"
        );
        assert_pixels_close(
            &format!("WindowBorder gradient angle={angle} alpha={alpha}"),
            &amd_grad,
            &vk_grad,
            1,
        );
    }

    // 3. WindowShadow: hard cutout, rounded cutout r=2, and offset shadow with custom ShadowPower.
    let hard_shadow = FrameElement::Effect {
        phase: FramePhase::UnderWindow,
        element: EffectElement::WindowShadow {
            clip: RootSurfaceClip::new(inner_4x4, 0, RoundingPower::default()),
            style: ShadowVisualStyle {
                radius: 2,
                offset_x: 0,
                offset_y: 0,
                color: RgbaColor::new(0, 0, 0, 255).into(),
                power: ShadowPower::default(),
            },
            alpha: u8::MAX,
        },
    };
    let amd_hard_shadow = paint_offscreen(
        &mut rig.amdgpu,
        vec![hard_shadow.clone()],
        8,
        8,
        OutputPresentationTransform::FlipY,
        None,
    );
    let vk_hard_shadow = paint_offscreen(
        &mut rig.vulkan,
        vec![hard_shadow],
        8,
        8,
        OutputPresentationTransform::FlipY,
        None,
    );
    assert_pixels_close("WindowShadow hard", &amd_hard_shadow, &vk_hard_shadow, 2);

    let rounded_shadow = FrameElement::Effect {
        phase: FramePhase::UnderWindow,
        element: EffectElement::WindowShadow {
            clip: RootSurfaceClip::new(inner_4x4, 2, RoundingPower::default()),
            style: ShadowVisualStyle {
                radius: 2,
                offset_x: 0,
                offset_y: 0,
                color: RgbaColor::new(0, 0, 0, 255).into(),
                power: ShadowPower::default(),
            },
            alpha: u8::MAX,
        },
    };
    let amd_rounded_shadow = paint_offscreen(
        &mut rig.amdgpu,
        vec![rounded_shadow.clone()],
        8,
        8,
        OutputPresentationTransform::FlipY,
        None,
    );
    let vk_rounded_shadow = paint_offscreen(
        &mut rig.vulkan,
        vec![rounded_shadow],
        8,
        8,
        OutputPresentationTransform::FlipY,
        None,
    );
    assert_pixels_close(
        "WindowShadow rounded (2,2)",
        pixel(&amd_rounded_shadow, 8, 2, 2),
        &[0, 0, 0, 140],
        2,
    );
    assert_pixels_close(
        "WindowShadow rounded (2,3)",
        pixel(&amd_rounded_shadow, 8, 2, 3),
        &[0, 0, 0, 21],
        2,
    );
    assert_eq!(pixel(&amd_rounded_shadow, 8, 3, 3), &[0, 0, 0, 0]);
    assert_pixels_close("WindowShadow rounded", &amd_rounded_shadow, &vk_rounded_shadow, 2);

    let offset_shadow = FrameElement::Effect {
        phase: FramePhase::UnderWindow,
        element: EffectElement::WindowShadow {
            clip: RootSurfaceClip::new(
                RectI::new(3, 3, 4, 4).expect("offset shadow clip"),
                2,
                RoundingPower::sanitize(2.5),
            ),
            style: ShadowVisualStyle {
                radius: 3,
                offset_x: 1,
                offset_y: 2,
                color: RgbaColor::new(10, 20, 40, 220).into(),
                power: ShadowPower::sanitize(3.0),
            },
            alpha: 200,
        },
    };
    let amd_offset_shadow = paint_offscreen(
        &mut rig.amdgpu,
        vec![offset_shadow.clone()],
        12,
        12,
        OutputPresentationTransform::FlipY,
        None,
    );
    let vk_offset_shadow = paint_offscreen(
        &mut rig.vulkan,
        vec![offset_shadow],
        12,
        12,
        OutputPresentationTransform::FlipY,
        None,
    );
    assert_pixels_close(
        "WindowShadow offset custom power",
        &amd_offset_shadow,
        &vk_offset_shadow,
        2,
    );
}

#[test]
fn amdgpu_matches_vulkan_transparent_cutout() {
    let Some(mut rig) = open_test_rig() else {
        eprintln!("skipping amdgpu_matches_vulkan_transparent_cutout: no Navi 31 node");
        return;
    };

    let green_8x8 = solid([0, 255, 0, 255], 8, 8);
    let amd_8x8 = shm_argb(&mut rig.amdgpu, &green_8x8, 8, 8);
    let vk_8x8 = shm_argb(&mut rig.vulkan, &green_8x8, 8, 8);

    let cutout_clip = RootSurfaceClip::new(
        RectI::new(1, 1, 6, 6).expect("cutout clip"),
        3,
        RoundingPower::sanitize(3.0),
    );

    let mut plain_pixels = None;
    let mut grown_pixels = None;

    for grow_under_border in [false, true] {
        let scene = |tex| {
            vec![
                simple_element(tex, 0, 0, 8, 8),
                FrameElement::Effect {
                    phase: FramePhase::OverWindow,
                    element: EffectElement::TransparentCutout {
                        clip: cutout_clip,
                        grow_under_border,
                    },
                },
            ]
        };
        let amd_pixels = paint_offscreen(
            &mut rig.amdgpu,
            scene(Rc::clone(&amd_8x8)),
            8,
            8,
            OutputPresentationTransform::FlipY,
            None,
        );
        let vk_pixels = paint_offscreen(
            &mut rig.vulkan,
            scene(Rc::clone(&vk_8x8)),
            8,
            8,
            OutputPresentationTransform::FlipY,
            None,
        );
        assert_eq!(pixel(&amd_pixels, 8, 0, 0), &[0, 255, 0, 255]);
        assert_eq!(pixel(&amd_pixels, 8, 4, 4), &[0, 0, 0, 0]);
        assert_pixels_close(
            &format!("TransparentCutout grow_under_border={grow_under_border}"),
            &amd_pixels,
            &vk_pixels,
            1,
        );
        if grow_under_border {
            grown_pixels = Some(amd_pixels);
        } else {
            plain_pixels = Some(amd_pixels);
        }
    }

    let plain = plain_pixels.expect("plain cutout pixels");
    let grown = grown_pixels.expect("grown cutout pixels");
    assert!(
        pixel(&grown, 8, 1, 1)[3] < pixel(&plain, 8, 1, 1)[3],
        "grow_under_border=true must punch more corner alpha at (1,1): grown={:?} plain={:?}",
        pixel(&grown, 8, 1, 1),
        pixel(&plain, 8, 1, 1)
    );
}

#[test]
fn live_compare_vulkan_window_and_surface_blur_backdrops() {
    let Some(mut rig) = open_test_rig() else {
        eprintln!(
            "skipping live_compare_vulkan_window_and_surface_blur_backdrops: no Navi 31 node"
        );
        return;
    };

    // 1. WindowBlurBackdrop: 8x4 split green/blue backdrop + 1-pass ring blur + 1x1 blue quad on top.
    let mut split = Vec::with_capacity(8 * 4 * 4);
    for y in 0..4 {
        for _x in 0..8 {
            if y < 2 {
                split.extend_from_slice(&[0, 255, 0, 255]);
            } else {
                split.extend_from_slice(&[255, 0, 0, 255]);
            }
        }
    }
    let blue = solid([255, 0, 0, 255], 1, 1);
    let amd_split = shm_argb(&mut rig.amdgpu, &split, 8, 4);
    let vk_split = shm_argb(&mut rig.vulkan, &split, 8, 4);
    let amd_blue = shm_argb(&mut rig.amdgpu, &blue, 1, 1);
    let vk_blue = shm_argb(&mut rig.vulkan, &blue, 1, 1);
    let scene_1pass = |backdrop, mark| {
        vec![
            simple_element(backdrop, 0, 0, 8, 4),
            FrameElement::Effect {
                phase: FramePhase::UnderWindow,
                element: EffectElement::WindowBlurBackdrop {
                    ring: hard_ring(
                        RectI::new(0, 0, 8, 4).expect("outer"),
                        RectI::new(3, 1, 2, 2).expect("inner"),
                    ),
                    style: BlurVisualStyle { radius: 2, passes: 1 },
                    alpha: u8::MAX,
                },
            },
            simple_element(mark, 0, 0, 1, 1),
        ]
    };
    let amd_1pass = paint_offscreen(
        &mut rig.amdgpu,
        scene_1pass(Rc::clone(&amd_split), amd_blue),
        8,
        4,
        OutputPresentationTransform::FlipY,
        None,
    );
    let vk_1pass = paint_offscreen(
        &mut rig.vulkan,
        scene_1pass(Rc::clone(&vk_split), vk_blue),
        8,
        4,
        OutputPresentationTransform::FlipY,
        None,
    );
    assert_eq!(pixel(&amd_1pass, 8, 0, 0), &[255, 0, 0, 255]);
    assert_pixels_close("WindowBlurBackdrop 1-pass + top quad", &amd_1pass, &vk_1pass, 3);

    // 2. WindowBlurBackdrop: 2-pass with explicit blur_reference padding & translucent alpha=180
    // under both FlipY and Normal presentation transforms.
    let mut pattern = Vec::with_capacity(12 * 12 * 4);
    for y in 0..12 {
        for x in 0..12 {
            let color = match (x < 6, y < 6) {
                (true, true) => [0_u8, 255, 0, 255],
                (false, true) => [255, 0, 0, 255],
                (true, false) => [0, 0, 255, 255],
                (false, false) => [255, 255, 0, 255],
            };
            pattern.extend_from_slice(&color);
        }
    }
    let amd_pat = shm_argb(&mut rig.amdgpu, &pattern, 12, 12);
    let vk_pat = shm_argb(&mut rig.vulkan, &pattern, 12, 12);
    let blur_ring = RoundedRing {
        outer: RootSurfaceClip::new(
            RectI::new(1, 1, 8, 8).expect("blur outer"),
            2,
            RoundingPower::default(),
        ),
        inner: RootSurfaceClip::new(
            RectI::new(3, 3, 4, 4).expect("blur inner"),
            1,
            RoundingPower::default(),
        ),
    };
    let scene_2pass = |backdrop| {
        vec![
            simple_element(backdrop, 0, 0, 12, 12),
            FrameElement::Effect {
                phase: FramePhase::UnderWindow,
                element: EffectElement::WindowBlurBackdrop {
                    ring: blur_ring,
                    style: BlurVisualStyle { radius: 2, passes: 2 },
                    alpha: 180,
                },
            },
        ]
    };
    let amd_flipy = paint_offscreen_with_blur_ref(
        &mut rig.amdgpu,
        scene_2pass(Rc::clone(&amd_pat)),
        12,
        12,
        OutputPresentationTransform::FlipY,
        None,
        Some((10, 10)),
    );
    let vk_flipy = paint_offscreen_with_blur_ref(
        &mut rig.vulkan,
        scene_2pass(Rc::clone(&vk_pat)),
        12,
        12,
        OutputPresentationTransform::FlipY,
        None,
        Some((10, 10)),
    );
    assert_pixels_close("WindowBlurBackdrop 2-pass blur_ref FlipY", &amd_flipy, &vk_flipy, 3);

    let amd_normal = paint_offscreen_with_blur_ref(
        &mut rig.amdgpu,
        scene_2pass(Rc::clone(&amd_pat)),
        12,
        12,
        OutputPresentationTransform::Normal,
        None,
        Some((10, 10)),
    );
    let vk_normal = paint_offscreen_with_blur_ref(
        &mut rig.vulkan,
        scene_2pass(Rc::clone(&vk_pat)),
        12,
        12,
        OutputPresentationTransform::Normal,
        None,
        Some((10, 10)),
    );
    let row_bytes = 12 * 4;
    let amd_flipy_flipped: Vec<u8> = (0..12)
        .flat_map(|y| &amd_flipy[(12 - 1 - y) * row_bytes..(12 - y) * row_bytes])
        .copied()
        .collect();
    assert_pixels_close(
        "WindowBlurBackdrop 2-pass blur_ref Normal vs flipped FlipY",
        &amd_normal,
        &amd_flipy_flipped,
        1,
    );
    assert_pixels_close("WindowBlurBackdrop 2-pass blur_ref Normal", &amd_normal, &vk_normal, 3);

    // 3. SurfaceBlurBackdrop: 8x2 alternating stripes + multi-rect BlurRegion (opaque and translucent alpha).
    let mut stripes = Vec::with_capacity(8 * 2 * 4);
    for _y in 0..2 {
        for x in 0..8 {
            let color = if x % 2 == 0 { [255_u8, 0, 0, 255] } else { [0, 0, 255, 255] };
            stripes.extend_from_slice(&color);
        }
    }
    let amd_stripes = shm_argb(&mut rig.amdgpu, &stripes, 8, 2);
    let vk_stripes = shm_argb(&mut rig.vulkan, &stripes, 8, 2);
    let region = BlurRegion {
        bounds: RectI::new(0, 0, 7, 2).expect("bounds"),
        rects: Rc::from(vec![
            RectI::new(0, 0, 2, 2).expect("left"),
            RectI::new(5, 0, 2, 2).expect("right"),
        ]),
    };
    for (label, alpha) in
        [("SurfaceBlurBackdrop opaque", u8::MAX), ("SurfaceBlurBackdrop translucent", 160_u8)]
    {
        let scene_surface = |backdrop| {
            vec![
                simple_element(backdrop, 0, 0, 8, 2),
                FrameElement::Effect {
                    phase: FramePhase::UnderWindow,
                    element: EffectElement::SurfaceBlurBackdrop {
                        region: region.clone(),
                        style: BlurVisualStyle { radius: 2, passes: 1 },
                        alpha,
                    },
                },
            ]
        };
        let amd_surface = paint_offscreen(
            &mut rig.amdgpu,
            scene_surface(Rc::clone(&amd_stripes)),
            8,
            2,
            OutputPresentationTransform::FlipY,
            None,
        );
        let vk_surface = paint_offscreen(
            &mut rig.vulkan,
            scene_surface(Rc::clone(&vk_stripes)),
            8,
            2,
            OutputPresentationTransform::FlipY,
            None,
        );
        assert_eq!(pixel(&amd_surface, 8, 2, 0), &[255, 0, 0, 255]);
        assert_eq!(pixel(&vk_surface, 8, 2, 0), &[255, 0, 0, 255]);
        assert_ne!(pixel(&amd_surface, 8, 0, 0), &[255, 0, 0, 255]);
        assert_pixels_close(label, &amd_surface, &vk_surface, 3);
    }

    // 4. 10-bit Xrgb2101010 scanout target with WindowBlurBackdrop vs Vulkan 8-bit Xrgb8888 reference.
    let amd_10_bo = create_linear_scanout_bo(&rig.gbm, 8, 4, DrmFourcc::Xrgb2101010);
    let vk_8_bo = create_linear_scanout_bo(&rig.gbm, 8, 4, DrmFourcc::Xrgb8888);
    let mut amd_10_target = rig
        .amdgpu
        .import_output_target(amd_10_bo.dmabuf().expect("amd 10-bit dmabuf"))
        .expect("amd 10-bit target");
    let mut vk_8_target = rig
        .vulkan
        .import_output_target(vk_8_bo.dmabuf().expect("vk 8-bit dmabuf"))
        .expect("vk 8-bit target");

    let full_8x4 = DamageRegion::from_rect(RectI::new(0, 0, 8, 4).expect("8x4"));
    let blur_10_scene = |backdrop| OutputFrameRecipe {
        elements: vec![
            simple_element(backdrop, 0, 0, 8, 4),
            FrameElement::Effect {
                phase: FramePhase::UnderWindow,
                element: EffectElement::WindowBlurBackdrop {
                    ring: hard_ring(
                        RectI::new(0, 0, 8, 4).expect("outer"),
                        RectI::new(3, 1, 2, 2).expect("inner"),
                    ),
                    style: BlurVisualStyle { radius: 2, passes: 2 },
                    alpha: 200,
                },
            },
        ],
    };
    let amd_recipe = blur_10_scene(amd_split);
    let vk_recipe = blur_10_scene(vk_split);
    rig.amdgpu
        .render(
            &mut *amd_10_target,
            RenderFrame {
                recipe: &amd_recipe,
                damage: &full_8x4,
                preserve_contents: false,
                presentation_transform: OutputPresentationTransform::FlipY,
                sync_mode: RenderSyncMode::BlockingFinishFallback,
                blur_reference: None,
                clear_color: None,
                linear_blend: None,
                supersample: None,
                supersample_damage: None,
            },
        )
        .expect("amd 10-bit blur render");
    rig.vulkan
        .render(
            &mut *vk_8_target,
            RenderFrame {
                recipe: &vk_recipe,
                damage: &full_8x4,
                preserve_contents: false,
                presentation_transform: OutputPresentationTransform::FlipY,
                sync_mode: RenderSyncMode::BlockingFinishFallback,
                blur_reference: None,
                clear_color: None,
                linear_blend: None,
                supersample: None,
                supersample_damage: None,
            },
        )
        .expect("vk 8-bit blur render");

    let amd_10_read = read_target(&mut rig.amdgpu, &*amd_10_target, 8, 4);
    let vk_8_read = read_target(&mut rig.vulkan, &*vk_8_target, 8, 4);
    assert_eq!(amd_10_read.len(), vk_8_read.len());
    for (px_idx, (amd_px, vk_px)) in amd_10_read
        .chunks_exact(4)
        .zip(vk_8_read.chunks_exact(4))
        .enumerate()
    {
        assert_eq!(amd_px[3], 255, "10-bit blur px {px_idx} must have A == 255, got {amd_px:?}");
        for ch in 0..3 {
            let delta = amd_px[ch].abs_diff(vk_px[ch]);
            assert!(
                delta <= 3,
                "10-bit blur px {px_idx} ch {ch}: amdgpu={} vulkan={} delta={delta} > 3",
                amd_px[ch],
                vk_px[ch]
            );
        }
    }
}

#[test]
fn live_compare_vulkan_capture_transparent() {
    let Some(mut rig) = open_test_rig() else {
        eprintln!("skipping live_compare_vulkan_capture_transparent: no Navi 31 node");
        return;
    };

    // 1. Plain quad with transparent margin (capture_transparent -> composite onto offscreen target).
    let green_2x2 = solid([0, 255, 0, 255], 2, 2);
    let amd_2x2 = shm_argb(&mut rig.amdgpu, &green_2x2, 2, 2);
    let vk_2x2 = shm_argb(&mut rig.vulkan, &green_2x2, 2, 2);
    let amd_plain_cap = rig
        .amdgpu
        .capture_transparent(
            &[simple_element(amd_2x2, 1, 1, 2, 2)],
            4,
            4,
            (4, 4),
            OutputPresentationTransform::FlipY,
        )
        .expect("amd capture plain");
    let vk_plain_cap = rig
        .vulkan
        .capture_transparent(
            &[simple_element(vk_2x2, 1, 1, 2, 2)],
            4,
            4,
            (4, 4),
            OutputPresentationTransform::FlipY,
        )
        .expect("vk capture plain");
    let bg = [0.2_f32, 0.3, 0.4, 1.0];
    let amd_plain_comp = paint_offscreen(
        &mut rig.amdgpu,
        vec![tex_element(amd_plain_cap, 0, 0, 4, 4, true, u8::MAX, u32::MAX, Mat3::identity())],
        4,
        4,
        OutputPresentationTransform::FlipY,
        Some(bg),
    );
    let vk_plain_comp = paint_offscreen(
        &mut rig.vulkan,
        vec![tex_element(vk_plain_cap, 0, 0, 4, 4, true, u8::MAX, u32::MAX, Mat3::identity())],
        4,
        4,
        OutputPresentationTransform::FlipY,
        Some(bg),
    );
    assert_eq!(pixel(&amd_plain_comp, 4, 1, 1), &[0, 255, 0, 255]);
    assert_ne!(
        pixel(&amd_plain_comp, 4, 0, 0),
        &[0, 255, 0, 255],
        "transparent margin must let background clear show through"
    );
    assert_pixels_close("capture_transparent plain quad", &amd_plain_comp, &vk_plain_comp, 1);

    // 2. capture_transparent containing effects (WindowBorder + DimOverlay + WindowBlurBackdrop with blur_reference).
    let mut split_6x6 = Vec::with_capacity(6 * 6 * 4);
    for y in 0..6 {
        for x in 0..6 {
            let color = if (x + y) % 2 == 0 { [0_u8, 220, 40, 255] } else { [240, 40, 20, 255] };
            split_6x6.extend_from_slice(&color);
        }
    }
    let amd_bg_tex = shm_argb(&mut rig.amdgpu, &split_6x6, 6, 6);
    let vk_bg_tex = shm_argb(&mut rig.vulkan, &split_6x6, 6, 6);
    let capture_scene = |tex| {
        let outer = RectI::new(1, 1, 6, 6).expect("capture outer");
        let inner = RectI::new(2, 2, 4, 4).expect("capture inner");
        let ring = RoundedRing {
            outer: RootSurfaceClip::new(outer, 2, RoundingPower::default()),
            inner: RootSurfaceClip::new(inner, 1, RoundingPower::default()),
        };
        vec![
            simple_element(tex, 1, 1, 6, 6),
            FrameElement::Effect {
                phase: FramePhase::UnderWindow,
                element: EffectElement::WindowBlurBackdrop {
                    ring,
                    style: BlurVisualStyle { radius: 2, passes: 1 },
                    alpha: 220,
                },
            },
            FrameElement::Effect {
                phase: FramePhase::OverWindow,
                element: EffectElement::DimOverlay {
                    clip: RootSurfaceClip::new(inner, 1, RoundingPower::default()),
                    alpha: 100,
                },
            },
            FrameElement::Effect {
                phase: FramePhase::OverWindow,
                element: EffectElement::WindowBorder {
                    ring,
                    gradient: BorderGradient {
                        start_color: RgbaColor::new(255, 180, 40, 255).into(),
                        end_color: RgbaColor::new(40, 160, 255, 255).into(),
                        angle_degrees: 45,
                    },
                    alpha: u8::MAX,
                },
            },
        ]
    };

    let amd_fx_cap = rig
        .amdgpu
        .capture_transparent(
            &capture_scene(amd_bg_tex),
            8,
            8,
            (7, 7),
            OutputPresentationTransform::FlipY,
        )
        .expect("amd capture effects");
    let vk_fx_cap = rig
        .vulkan
        .capture_transparent(
            &capture_scene(vk_bg_tex),
            8,
            8,
            (7, 7),
            OutputPresentationTransform::FlipY,
        )
        .expect("vk capture effects");

    let amd_fx_comp = paint_offscreen(
        &mut rig.amdgpu,
        vec![tex_element(amd_fx_cap, 0, 0, 8, 8, true, u8::MAX, u32::MAX, Mat3::identity())],
        8,
        8,
        OutputPresentationTransform::FlipY,
        Some([0.1, 0.2, 0.3, 1.0]),
    );
    let vk_fx_comp = paint_offscreen(
        &mut rig.vulkan,
        vec![tex_element(vk_fx_cap, 0, 0, 8, 8, true, u8::MAX, u32::MAX, Mat3::identity())],
        8,
        8,
        OutputPresentationTransform::FlipY,
        Some([0.1, 0.2, 0.3, 1.0]),
    );
    assert_pixels_close("capture_transparent effects", &amd_fx_comp, &vk_fx_comp, 3);
}

fn f16_to_f32(bits: u16) -> f32 {
    if bits == 0 {
        return 0.0;
    }
    let sign = u32::from(bits & 0x8000) << 16;
    let exp = ((bits >> 10) & 0x1f) as i32;
    let mant = u32::from(bits & 0x03ff);
    assert!((1..31).contains(&exp), "expected normal binary16, got 0x{bits:04x}");
    f32::from_bits(sign | (((exp - 15 + 127) as u32) << 23) | (mant << 13))
}

fn paint_offscreen_linear_blend(
    renderer: &mut dyn Renderer,
    elements: Vec<FrameElement>,
    width: i32,
    height: i32,
    presentation: OutputPresentationTransform,
    clear_color: Option<[f32; 4]>,
    linear_blend: Option<TransferFunction>,
) -> Vec<u8> {
    let mut target = renderer
        .create_offscreen_target(width, height)
        .expect("offscreen target");
    let recipe = OutputFrameRecipe { elements };
    let damage = DamageRegion::from_rect(RectI::new(0, 0, width, height).expect("damage"));
    renderer
        .render(
            &mut *target,
            RenderFrame {
                recipe: &recipe,
                damage: &damage,
                preserve_contents: false,
                presentation_transform: presentation,
                sync_mode: RenderSyncMode::BlockingFinishFallback,
                blur_reference: None,
                clear_color,
                linear_blend,
                supersample: None,
                supersample_damage: None,
            },
        )
        .expect("render offscreen linear_blend");
    read_target(renderer, &*target, width, height)
}

fn color_tex_element(
    texture: Rc<dyn Texture>,
    width: i32,
    height: i32,
    color: Option<Rc<ColorTransform>>,
    alpha_mode: u32,
    yuv: Option<YuvConversion>,
) -> FrameElement {
    let rect = RectI::new(0, 0, width, height).expect("rect");
    FrameElement::Texture {
        phase: FramePhase::Content,
        element: TextureElement {
            source: TextureSource::Texture,
            texture,
            x: 0,
            y: 0,
            width,
            height,
            tex_transform: Mat3::identity(),
            damage: DamageRegion::from_rect(rect),
            blend: false,
            alpha: u8::MAX,
            alpha_multiplier: u32::MAX,
            color,
            alpha_mode,
            yuv,
            mask: TextureMask::None,
            explicit_sync: false,
        },
    }
}

fn bgra_from_rgb_f32(rgb: [f32; 3]) -> [u8; 4] {
    [encode_byte(rgb[2]), encode_byte(rgb[1]), encode_byte(rgb[0]), 255]
}

fn bgra_from_transform(transform: &ColorTransform, rgb: [f64; 3], alpha: u8) -> [u8; 4] {
    let mapped = transform.map_rgb(rgb);
    let ch = |v: f64| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    [ch(mapped[2]), ch(mapped[1]), ch(mapped[0]), alpha]
}

fn paint_fp16_with_color(
    renderer: &mut dyn Renderer,
    fourcc: DrmFourcc,
    rgb: [f32; 3],
    alpha: f32,
    color: Option<Rc<ColorTransform>>,
    alpha_mode: u32,
) -> Vec<u8> {
    let bytes = fp16_pixel(rgb[0], rgb[1], rgb[2], alpha);
    let tex = renderer
        .import_shm(ShmImage { bytes: &bytes, width: 1, height: 1, stride: 8, fourcc })
        .expect("fp16 shm");
    paint_offscreen(
        renderer,
        vec![color_tex_element(tex, 1, 1, color, alpha_mode, None)],
        1,
        1,
        OutputPresentationTransform::FlipY,
        None,
    )
}

#[test]
fn live_compare_vulkan_nv12_p010_and_chroma_siting() {
    let Some(mut rig) = open_test_rig() else {
        eprintln!("skipping live_compare_vulkan_nv12_p010_and_chroma_siting: no Navi 31 node");
        return;
    };

    let render_yuv = |rig: &mut TestRig,
                      fourcc: DrmFourcc,
                      w: u32,
                      h: u32,
                      luma_rows: &[u8],
                      chroma_rows: &[u8],
                      disjoint: bool,
                      yuv: Option<YuvConversion>| {
        let dmabuf = make_test_linear_yuv_dmabuf(
            rig.drm.as_raw_fd(),
            fourcc,
            w,
            h,
            luma_rows,
            chroma_rows,
            disjoint,
        )
        .expect("make_test_linear_yuv_dmabuf");
        let amd_tex = rig
            .amdgpu
            .import_dmabuf(&dmabuf)
            .expect("amdgpu import yuv");
        let vk_tex = rig
            .vulkan
            .import_dmabuf(&dmabuf)
            .expect("vulkan import yuv");
        let amd_out = paint_offscreen(
            &mut rig.amdgpu,
            vec![color_tex_element(amd_tex, w as i32, h as i32, None, 0, yuv)],
            w as i32,
            h as i32,
            OutputPresentationTransform::FlipY,
            None,
        );
        let vk_out = paint_offscreen(
            &mut rig.vulkan,
            vec![color_tex_element(vk_tex, w as i32, h as i32, None, 0, yuv)],
            w as i32,
            h as i32,
            OutputPresentationTransform::FlipY,
            None,
        );
        (amd_out, vk_out)
    };

    // 1. Flat NV12 (Y=126, Cb=64, Cr=192, element.yuv = None -> BT.709 limited 8-bit).
    let flat_nv12_luma = vec![126u8; 4 * 4];
    let flat_nv12_chroma = [64u8, 192u8].repeat(2 * 2);
    let (amd_nv12, vk_nv12) = render_yuv(
        &mut rig,
        DrmFourcc::Nv12,
        4,
        4,
        &flat_nv12_luma,
        &flat_nv12_chroma,
        false,
        None,
    );
    let cpu_nv12 =
        bgra_from_rgb_f32(bt709_limited_rgb(126.0 / 255.0, 64.0 / 255.0, 192.0 / 255.0, false));
    assert_pixels_close("flat NV12 vs Vulkan", &amd_nv12, &vk_nv12, 1);
    for px in amd_nv12.chunks_exact(4) {
        assert_pixels_close("flat NV12 vs CPU bt709_limited_rgb", px, &cpu_nv12, 1);
    }

    // 2. Flat P010 (Y=470<<6, Cb=256<<6, Cr=768<<6, element.yuv = None -> BT.709 limited 10-bit).
    let mut flat_p010_luma = Vec::with_capacity(4 * 4 * 2);
    for _ in 0..4 * 4 {
        flat_p010_luma.extend_from_slice(&(470u16 << 6).to_le_bytes());
    }
    let mut flat_p010_chroma = Vec::with_capacity(2 * 2 * 4);
    for _ in 0..2 * 2 {
        flat_p010_chroma.extend_from_slice(&(256u16 << 6).to_le_bytes());
        flat_p010_chroma.extend_from_slice(&(768u16 << 6).to_le_bytes());
    }
    let (amd_p010, vk_p010) = render_yuv(
        &mut rig,
        DrmFourcc::P010,
        4,
        4,
        &flat_p010_luma,
        &flat_p010_chroma,
        false,
        None,
    );
    let p010_norm = |code: u16| ((u32::from(code) << 6) as f32) / 65535.0;
    let cpu_p010 =
        bgra_from_rgb_f32(bt709_limited_rgb(p010_norm(470), p010_norm(256), p010_norm(768), true));
    assert_pixels_close("flat P010 vs Vulkan", &amd_p010, &vk_p010, 1);
    for px in amd_p010.chunks_exact(4) {
        assert_pixels_close("flat P010 vs CPU bt709_limited_rgb", px, &cpu_p010, 1);
    }

    // 3. Explicit BT.601 limited & BT.2020 full-range NV12 vs Vulkan & CPU.
    for (label, kind, range) in [
        ("NV12 BT.601 limited", CoefficientKind::Bt601, VideoRange::Limited),
        ("NV12 BT.2020 full", CoefficientKind::Bt2020, VideoRange::Full),
    ] {
        let conv = ColorRepresentation {
            coefficients: Some(Coefficients { kind, range }),
            ..ColorRepresentation::default()
        }
        .yuv_conversion(false);
        let (amd_explicit, vk_explicit) = render_yuv(
            &mut rig,
            DrmFourcc::Nv12,
            4,
            4,
            &flat_nv12_luma,
            &flat_nv12_chroma,
            false,
            Some(conv),
        );
        let cpu_explicit =
            bgra_from_rgb_f32(apply_rows(conv.rows, 126.0 / 255.0, 64.0 / 255.0, 192.0 / 255.0));
        assert_ne!(
            &amd_explicit[..4],
            &amd_nv12[..4],
            "{label} must differ from default BT.709 limited"
        );
        assert_pixels_close(&format!("{label} vs Vulkan"), &amd_explicit, &vk_explicit, 1);
        for px in amd_explicit.chunks_exact(4) {
            assert_pixels_close(&format!("{label} vs CPU"), px, &cpu_explicit, 1);
        }
    }

    // 4. 4x4 NV12 2x2 chroma checker verifying Type-0 chroma siting vs Vulkan & CPU.
    let chroma_quad = |cx: usize, cy: usize| -> (u8, u8) {
        match (cx, cy) {
            (0, 0) => (64, 128),
            (1, 0) => (192, 128),
            (0, 1) => (128, 64),
            _ => (128, 192),
        }
    };
    let mut checker_chroma = Vec::with_capacity(2 * 2 * 2);
    for cy in 0..2 {
        for cx in 0..2 {
            let (cb, cr) = chroma_quad(cx, cy);
            checker_chroma.push(cb);
            checker_chroma.push(cr);
        }
    }
    let (amd_checker, vk_checker) =
        render_yuv(&mut rig, DrmFourcc::Nv12, 4, 4, &flat_nv12_luma, &checker_chroma, false, None);
    assert_pixels_close("NV12 2x2 checker vs Vulkan", &amd_checker, &vk_checker, 2);
    for (x, y) in [(0, 0), (2, 0), (0, 3), (2, 3)] {
        let (cb, cr) = chroma_quad(x as usize / 2, y as usize / 2);
        let expected = bgra_from_rgb_f32(bt709_limited_rgb(
            126.0 / 255.0,
            f32::from(cb) / 255.0,
            f32::from(cr) / 255.0,
            false,
        ));
        assert_pixels_close(
            &format!("NV12 checker Type-0 siting ({x},{y})"),
            pixel(&amd_checker, 4, x, y),
            &expected,
            2,
        );
    }

    // 5. Disjoint 2-BO NV12 (disjoint = true) matches shared-BO NV12 (disjoint = false) pixel-for-pixel (tol == 0).
    let disjoint_dmabuf = make_test_linear_yuv_dmabuf(
        rig.drm.as_raw_fd(),
        DrmFourcc::Nv12,
        4,
        4,
        &flat_nv12_luma,
        &checker_chroma,
        true,
    )
    .expect("make_test_linear_yuv_dmabuf disjoint");
    let amd_disjoint_tex = rig
        .amdgpu
        .import_dmabuf(&disjoint_dmabuf)
        .expect("amdgpu import disjoint NV12");
    let amd_disjoint = paint_offscreen(
        &mut rig.amdgpu,
        vec![color_tex_element(amd_disjoint_tex, 4, 4, None, 0, None)],
        4,
        4,
        OutputPresentationTransform::FlipY,
        None,
    );
    assert_pixels_close("NV12 disjoint vs shared (AmdGpu)", &amd_disjoint, &amd_checker, 0);
    if let Ok(vk_disjoint_tex) = rig.vulkan.import_dmabuf(&disjoint_dmabuf) {
        let vk_disjoint = paint_offscreen(
            &mut rig.vulkan,
            vec![color_tex_element(vk_disjoint_tex, 4, 4, None, 0, None)],
            4,
            4,
            OutputPresentationTransform::FlipY,
            None,
        );
        assert_pixels_close("NV12 disjoint vs shared (Vulkan)", &amd_disjoint, &vk_disjoint, 2);
    }

    // 6. Masked NV12 quad with TextureMask::RoundedClip exercises build_color_texture_ps's
    // has_mask == true + post-discard u, v interpolation path on live silicon.
    let mut masked_luma = Vec::with_capacity(8 * 8);
    for y in 0..8usize {
        for x in 0..8usize {
            masked_luma.push((40 + x * 20 + y * 10) as u8);
        }
    }
    let mut masked_chroma = Vec::with_capacity(4 * 4 * 2);
    for cy in 0..4usize {
        for cx in 0..4usize {
            let (cb, cr) = chroma_quad(cx / 2, cy / 2);
            masked_chroma.push(cb);
            masked_chroma.push(cr);
        }
    }
    let masked_dmabuf = make_test_linear_yuv_dmabuf(
        rig.drm.as_raw_fd(),
        DrmFourcc::Nv12,
        8,
        8,
        &masked_luma,
        &masked_chroma,
        false,
    )
    .expect("make_test_linear_yuv_dmabuf masked");
    let amd_masked_tex = rig
        .amdgpu
        .import_dmabuf(&masked_dmabuf)
        .expect("amdgpu import masked NV12");
    let vk_masked_tex = rig
        .vulkan
        .import_dmabuf(&masked_dmabuf)
        .expect("vulkan import masked NV12");
    let masked_clip = RootSurfaceClip::new(
        RectI::new(0, 0, 8, 8).expect("masked clip"),
        4,
        RoundingPower::default(),
    );
    let masked_elem = |texture: Rc<dyn Texture>| FrameElement::Texture {
        phase: FramePhase::Content,
        element: TextureElement {
            source: TextureSource::Texture,
            texture,
            x: 0,
            y: 0,
            width: 8,
            height: 8,
            tex_transform: Mat3::identity(),
            damage: DamageRegion::from_rect(RectI::new(0, 0, 8, 8).expect("masked rect")),
            blend: true,
            alpha: u8::MAX,
            alpha_multiplier: u32::MAX,
            color: None,
            alpha_mode: 0,
            yuv: None,
            mask: TextureMask::RoundedClip { clip: masked_clip },
            explicit_sync: false,
        },
    };
    let clear = Some([0.1_f32, 0.2, 0.3, 1.0]);
    let amd_masked = paint_offscreen(
        &mut rig.amdgpu,
        vec![masked_elem(amd_masked_tex)],
        8,
        8,
        OutputPresentationTransform::FlipY,
        clear,
    );
    let vk_masked = paint_offscreen(
        &mut rig.vulkan,
        vec![masked_elem(vk_masked_tex)],
        8,
        8,
        OutputPresentationTransform::FlipY,
        clear,
    );
    assert_ne!(
        pixel(&amd_masked, 8, 0, 0),
        pixel(&amd_masked, 8, 4, 4),
        "RoundedClip corner must be discarded to clear color while center renders NV12"
    );
    assert_ne!(
        pixel(&amd_masked, 8, 2, 2),
        pixel(&amd_masked, 8, 5, 5),
        "post-discard u, v interpolation must sample distinct NV12 regions"
    );
    assert_pixels_close("NV12 RoundedClip vs Vulkan", &amd_masked, &vk_masked, 2);
}

#[test]
fn live_compare_vulkan_color_transforms_scrgb_pq_and_all_11_tfs() {
    let Some(mut rig) = open_test_rig() else {
        eprintln!(
            "skipping live_compare_vulkan_color_transforms_scrgb_pq_and_all_11_tfs: no Navi 31 node"
        );
        return;
    };

    let manager = ColorManager::new();
    let srgb = manager.srgb_gamma22();

    // 1. Abgr16161616f & Xbgr16161616f Windows scRGB -> sRGB Gamma22 with ICtCp tonemap (1.0, 2.0, 203/80).
    let scrgb_to_srgb =
        ColorTransform::between(&manager.windows_scrgb(), &srgb, RenderIntent::Perceptual)
            .transform()
            .expect("scrgb to srgb perceptual");
    assert!(scrgb_to_srgb.tonemap.is_some(), "scRGB -> sRGB perceptual must enable ICtCp tonemap");
    let scrgb_clipped =
        ColorTransform::between(&manager.windows_scrgb(), &srgb, RenderIntent::RelativeBpc)
            .transform()
            .expect("scrgb to srgb relative");
    let ct_tonemap = Rc::new(scrgb_to_srgb);

    let ref_white = 203.0_f32 / 80.0_f32;
    let scrgb_cases = [
        ("scRGB 1.0 ABGR", DrmFourcc::Abgr16161616f, 1.0_f32, 1.0_f32),
        ("scRGB 1.0 XBGR", DrmFourcc::Xbgr16161616f, 1.0_f32, 0.0_f32),
        ("scRGB 2.0 ABGR", DrmFourcc::Abgr16161616f, 2.0_f32, 1.0_f32),
        ("scRGB 203/80 ABGR", DrmFourcc::Abgr16161616f, ref_white, 1.0_f32),
    ];
    for (label, fourcc, val, alpha) in scrgb_cases {
        let q = f64::from(f16_to_f32(f16_bits(val)));
        let cpu = bgra_from_transform(&scrgb_to_srgb, [q, q, q], 255);
        let amd = paint_fp16_with_color(
            &mut rig.amdgpu,
            fourcc,
            [val, val, val],
            alpha,
            Some(Rc::clone(&ct_tonemap)),
            0,
        );
        let vk = paint_fp16_with_color(
            &mut rig.vulkan,
            fourcc,
            [val, val, val],
            alpha,
            Some(Rc::clone(&ct_tonemap)),
            0,
        );
        assert_eq!(amd[3], 255, "{label} alpha must be 255");
        assert_pixels_close(&format!("{label} vs Vulkan"), &amd, &vk, 1);
        assert_pixels_close(&format!("{label} vs CPU"), &amd, &cpu, 1);
    }
    let clipped_cpu = bgra_from_transform(&scrgb_clipped, [f64::from(ref_white); 3], 255);
    assert!(clipped_cpu[..3].iter().all(|&c| c >= 254), "relative scRGB 203/80 clips to white");
    let ct_clipped = Rc::new(scrgb_clipped);
    let amd_clipped = paint_fp16_with_color(
        &mut rig.amdgpu,
        DrmFourcc::Abgr16161616f,
        [ref_white; 3],
        1.0,
        Some(Rc::clone(&ct_clipped)),
        0,
    );
    let vk_clipped = paint_fp16_with_color(
        &mut rig.vulkan,
        DrmFourcc::Abgr16161616f,
        [ref_white; 3],
        1.0,
        Some(ct_clipped),
        0,
    );
    assert_pixels_close("scRGB 203/80 RelativeBpc vs Vulkan", &amd_clipped, &vk_clipped, 1);
    assert_pixels_close("scRGB 203/80 RelativeBpc vs CPU", &amd_clipped, &clipped_cpu, 1);

    // 2. sRGB -> Display P3 primaries matrix, PQ 203-nit -> sRGB, and scRGB -> sRGB (without tonemap).
    let display_p3 = manager.intern(ImageDescriptionParams {
        tf: TransferFunction::Gamma22,
        primaries: Primaries::DISPLAY_P3,
        named_primaries: Some(NamedPrimaries::DisplayP3),
        luminances: Luminances::SRGB,
        target_primaries: Primaries::DISPLAY_P3,
        target_luminances: (Luminances::SRGB.min, Luminances::SRGB.max),
        max_cll: None,
        max_fall: None,
    });
    let srgb_to_p3 = ColorTransform::between(&srgb, &display_p3, RenderIntent::Perceptual)
        .transform()
        .expect("srgb to p3");
    let p3_rgba = [220u8, 40, 90, 255];
    let p3_bgra = [p3_rgba[2], p3_rgba[1], p3_rgba[0], 255];
    let p3_cpu = bgra_from_transform(&srgb_to_p3, [220.0 / 255.0, 40.0 / 255.0, 90.0 / 255.0], 255);
    assert_ne!(p3_cpu[..3], p3_bgra[..3], "sRGB -> Display P3 must alter saturated red");
    let amd_p3_tex = shm_argb(&mut rig.amdgpu, &p3_bgra, 1, 1);
    let vk_p3_tex = shm_argb(&mut rig.vulkan, &p3_bgra, 1, 1);
    let ct_p3 = Rc::new(srgb_to_p3);
    let amd_p3 = paint_offscreen(
        &mut rig.amdgpu,
        vec![color_tex_element(amd_p3_tex, 1, 1, Some(Rc::clone(&ct_p3)), 0, None)],
        1,
        1,
        OutputPresentationTransform::FlipY,
        None,
    );
    let vk_p3 = paint_offscreen(
        &mut rig.vulkan,
        vec![color_tex_element(vk_p3_tex, 1, 1, Some(ct_p3), 0, None)],
        1,
        1,
        OutputPresentationTransform::FlipY,
        None,
    );
    assert_pixels_close("sRGB -> Display P3 vs Vulkan", &amd_p3, &vk_p3, 1);
    assert_pixels_close("sRGB -> Display P3 vs CPU", &amd_p3, &p3_cpu, 1);

    // PQ 203-nit -> sRGB
    let mut pq_params = ImageDescriptionParams::srgb_gamma22();
    pq_params.tf = TransferFunction::St2084Pq;
    pq_params.luminances = Luminances::ST2084_PQ;
    let pq_desc = manager.intern(pq_params);
    let pq_to_srgb = ColorTransform::between(&pq_desc, &srgb, RenderIntent::Perceptual)
        .transform()
        .expect("pq to srgb");
    let pq_203_byte = (TransferFunction::St2084Pq
        .encode(203.0 / 10_000.0)
        .clamp(0.0, 1.0)
        * 255.0)
        .round() as u8;
    let pq_bgra = [pq_203_byte, pq_203_byte, pq_203_byte, 255];
    let pq_cpu = bgra_from_transform(&pq_to_srgb, [f64::from(pq_203_byte) / 255.0; 3], 255);
    assert!(pq_cpu[..3].iter().all(|&c| c >= 254), "PQ 203 nit -> sRGB white, got {pq_cpu:?}");
    let amd_pq_tex = shm_argb(&mut rig.amdgpu, &pq_bgra, 1, 1);
    let vk_pq_tex = shm_argb(&mut rig.vulkan, &pq_bgra, 1, 1);
    let ct_pq = Rc::new(pq_to_srgb);
    let amd_pq = paint_offscreen(
        &mut rig.amdgpu,
        vec![color_tex_element(amd_pq_tex, 1, 1, Some(Rc::clone(&ct_pq)), 0, None)],
        1,
        1,
        OutputPresentationTransform::FlipY,
        None,
    );
    let vk_pq = paint_offscreen(
        &mut rig.vulkan,
        vec![color_tex_element(vk_pq_tex, 1, 1, Some(ct_pq), 0, None)],
        1,
        1,
        OutputPresentationTransform::FlipY,
        None,
    );
    assert_pixels_close("PQ 203-nit -> sRGB vs Vulkan", &amd_pq, &vk_pq, 1);
    assert_pixels_close("PQ 203-nit -> sRGB vs CPU", &amd_pq, &pq_cpu, 1);

    // scRGB (8-bit white) -> sRGB
    let scrgb_8_cpu = bgra_from_transform(&scrgb_to_srgb, [1.0, 1.0, 1.0], 255);
    let amd_white_tex = shm_argb(&mut rig.amdgpu, &[255, 255, 255, 255], 1, 1);
    let vk_white_tex = shm_argb(&mut rig.vulkan, &[255, 255, 255, 255], 1, 1);
    let amd_scrgb_8 = paint_offscreen(
        &mut rig.amdgpu,
        vec![color_tex_element(amd_white_tex, 1, 1, Some(Rc::clone(&ct_tonemap)), 0, None)],
        1,
        1,
        OutputPresentationTransform::FlipY,
        None,
    );
    let vk_scrgb_8 = paint_offscreen(
        &mut rig.vulkan,
        vec![color_tex_element(vk_white_tex, 1, 1, Some(ct_tonemap), 0, None)],
        1,
        1,
        OutputPresentationTransform::FlipY,
        None,
    );
    assert_pixels_close("scRGB 8-bit white -> sRGB vs Vulkan", &amd_scrgb_8, &vk_scrgb_8, 1);
    assert_pixels_close("scRGB 8-bit white -> sRGB vs CPU", &amd_scrgb_8, &scrgb_8_cpu, 1);

    // 3. Decode + encode sweep across all 11 admitted TransferFunctions.
    let decode_cases: [(&str, TransferFunction, [f32; 3]); 12] = [
        ("Bt1886 lb=0", TransferFunction::Bt1886 { lb_over_lw: 0.0 }, [0.2, 0.5, 0.8]),
        ("Bt1886 lb=0.05", TransferFunction::Bt1886 { lb_over_lw: 0.05 }, [0.2, 0.5, 0.8]),
        ("Gamma22", TransferFunction::Gamma22, [0.2, 0.5, 0.8]),
        ("Gamma28", TransferFunction::Gamma28, [0.2, 0.5, 0.8]),
        ("St240", TransferFunction::St240, [0.06, 0.4, 0.8]),
        ("Log100", TransferFunction::Log100, [0.0, 0.5, 0.8]),
        ("Log316", TransferFunction::Log316, [0.0, 0.5, 0.8]),
        ("St2084Pq", TransferFunction::St2084Pq, [0.55, 0.65, 0.75]),
        ("St428", TransferFunction::St428, [0.2, 0.4, 0.6]),
        ("CompoundPower24", TransferFunction::CompoundPower24, [0.02, 0.4, 0.8]),
        ("Power(1.8)", TransferFunction::Power(1.8), [0.2, 0.5, 0.8]),
        ("Power(2.2)", TransferFunction::Power(2.2), [0.2, 0.5, 0.8]),
    ];
    for (label, tf, rgb) in decode_cases {
        let ct = ColorTransform::transfer(tf, TransferFunction::ExtLinear);
        let ct_rc = Rc::new(ct);
        let q = [
            f64::from(f16_to_f32(f16_bits(rgb[0]))),
            f64::from(f16_to_f32(f16_bits(rgb[1]))),
            f64::from(f16_to_f32(f16_bits(rgb[2]))),
        ];
        let cpu = bgra_from_transform(&ct, q, 255);
        let amd = paint_fp16_with_color(
            &mut rig.amdgpu,
            DrmFourcc::Abgr16161616f,
            rgb,
            1.0,
            Some(Rc::clone(&ct_rc)),
            0,
        );
        let vk = paint_fp16_with_color(
            &mut rig.vulkan,
            DrmFourcc::Abgr16161616f,
            rgb,
            1.0,
            Some(ct_rc),
            0,
        );
        assert_pixels_close(&format!("TF decode {label} -> ExtLinear vs Vulkan"), &amd, &vk, 2);
        assert_pixels_close(&format!("TF decode {label} -> ExtLinear vs CPU"), &amd, &cpu, 2);
    }

    let encode_cases: [(&str, TransferFunction, [f32; 3]); 12] = [
        ("Bt1886 lb=0", TransferFunction::Bt1886 { lb_over_lw: 0.0 }, [0.1, 0.4, 0.8]),
        ("Bt1886 lb=0.05", TransferFunction::Bt1886 { lb_over_lw: 0.05 }, [0.1, 0.4, 0.8]),
        ("Gamma22", TransferFunction::Gamma22, [0.1, 0.4, 0.8]),
        ("Gamma28", TransferFunction::Gamma28, [0.1, 0.4, 0.8]),
        ("St240", TransferFunction::St240, [0.015, 0.2, 0.7]),
        ("Log100", TransferFunction::Log100, [0.005, 0.05, 0.5]),
        ("Log316", TransferFunction::Log316, [0.002, 0.02, 0.5]),
        ("St2084Pq", TransferFunction::St2084Pq, [0.05, 0.25, 0.75]),
        ("St428", TransferFunction::St428, [0.1, 0.4, 0.8]),
        ("CompoundPower24", TransferFunction::CompoundPower24, [0.002, 0.2, 0.7]),
        ("Power(2.4)", TransferFunction::Power(2.4), [0.1, 0.4, 0.8]),
        ("Power(2.2)", TransferFunction::Power(2.2), [0.1, 0.4, 0.8]),
    ];
    for (label, tf, rgb) in encode_cases {
        let ct = ColorTransform::transfer(TransferFunction::ExtLinear, tf);
        let ct_rc = Rc::new(ct);
        let q = [
            f64::from(f16_to_f32(f16_bits(rgb[0]))),
            f64::from(f16_to_f32(f16_bits(rgb[1]))),
            f64::from(f16_to_f32(f16_bits(rgb[2]))),
        ];
        let cpu = bgra_from_transform(&ct, q, 255);
        let amd = paint_fp16_with_color(
            &mut rig.amdgpu,
            DrmFourcc::Abgr16161616f,
            rgb,
            1.0,
            Some(Rc::clone(&ct_rc)),
            0,
        );
        let vk = paint_fp16_with_color(
            &mut rig.vulkan,
            DrmFourcc::Abgr16161616f,
            rgb,
            1.0,
            Some(ct_rc),
            0,
        );
        assert_pixels_close(&format!("TF encode ExtLinear -> {label} vs Vulkan"), &amd, &vk, 2);
        assert_pixels_close(&format!("TF encode ExtLinear -> {label} vs CPU"), &amd, &cpu, 2);
    }
}

#[test]
fn live_compare_vulkan_alpha_modes() {
    let Some(mut rig) = open_test_rig() else {
        eprintln!("skipping live_compare_vulkan_alpha_modes: no Navi 31 node");
        return;
    };

    let paint_bgra =
        |rig: &mut TestRig, bgra: [u8; 4], color: Option<Rc<ColorTransform>>, alpha_mode: u32| {
            let amd_tex = shm_argb(&mut rig.amdgpu, &bgra, 1, 1);
            let vk_tex = shm_argb(&mut rig.vulkan, &bgra, 1, 1);
            let amd = paint_offscreen(
                &mut rig.amdgpu,
                vec![color_tex_element(amd_tex, 1, 1, color.clone(), alpha_mode, None)],
                1,
                1,
                OutputPresentationTransform::FlipY,
                None,
            );
            let vk = paint_offscreen(
                &mut rig.vulkan,
                vec![color_tex_element(vk_tex, 1, 1, color, alpha_mode, None)],
                1,
                1,
                OutputPresentationTransform::FlipY,
                None,
            );
            (amd, vk)
        };

    // 1. alpha_mode = 0 (premultiplied electrical): identity and Gamma22 -> Power(2.4).
    let premul = [40u8, 80, 128, 128];
    let (amd_0_id, vk_0_id) = paint_bgra(&mut rig, premul, None, 0);
    assert_pixels_close("alpha_mode=0 identity vs Vulkan", &amd_0_id, &vk_0_id, 1);
    assert_pixels_close("alpha_mode=0 identity vs CPU", &amd_0_id, &premul, 1);

    let g22_to_p24 =
        ColorTransform::transfer(TransferFunction::Gamma22, TransferFunction::Power(2.4));
    let a = f64::from(premul[3]) / 255.0;
    let mapped_0 = g22_to_p24.map_rgb([
        (f64::from(premul[2]) / 255.0) / a,
        (f64::from(premul[1]) / 255.0) / a,
        (f64::from(premul[0]) / 255.0) / a,
    ]);
    let cpu_0_ct = [
        (mapped_0[2].clamp(0.0, 1.0) * a * 255.0).round() as u8,
        (mapped_0[1].clamp(0.0, 1.0) * a * 255.0).round() as u8,
        (mapped_0[0].clamp(0.0, 1.0) * a * 255.0).round() as u8,
        premul[3],
    ];
    let ct_0 = Rc::new(g22_to_p24);
    let (amd_0_ct, vk_0_ct) = paint_bgra(&mut rig, premul, Some(ct_0), 0);
    assert_pixels_close("alpha_mode=0 Gamma22->Power(2.4) vs Vulkan", &amd_0_ct, &vk_0_ct, 1);
    assert_pixels_close("alpha_mode=0 Gamma22->Power(2.4) vs CPU", &amd_0_ct, &cpu_0_ct, 1);

    // 2. alpha_mode = 1 (premultiplied optical on Gamma22).
    let optical = [0u8, 0, 200, 128];
    let encoded_r = 200.0_f64 / 255.0;
    let opt_alpha = 128.0_f64 / 255.0;
    let linear_r = encoded_r.powf(2.2) / opt_alpha;
    let expected_opt_r = (linear_r.powf(1.0 / 2.2) * opt_alpha * 255.0).round() as u8;
    assert!(
        (expected_opt_r as i32 - 200).abs() > 2,
        "optical premul must differ from electrical premul"
    );
    let cpu_1 = [0u8, 0, expected_opt_r, 128];
    let (amd_1, vk_1) = paint_bgra(&mut rig, optical, None, 1);
    assert_pixels_close("alpha_mode=1 optical vs Vulkan", &amd_1, &vk_1, 1);
    assert_pixels_close("alpha_mode=1 optical vs CPU", &amd_1, &cpu_1, 1);

    // 3. alpha_mode = 2 (straight alpha): Gamma22 -> Gamma22 and Power(1.8) -> Power(2.4).
    let straight = [64u8, 180, 255, 128];
    let straight_a = f64::from(straight[3]) / 255.0;
    let cpu_2_g22 = [
        (f64::from(straight[0]) * straight_a).round() as u8,
        (f64::from(straight[1]) * straight_a).round() as u8,
        (f64::from(straight[2]) * straight_a).round() as u8,
        straight[3],
    ];
    let (amd_2_g22, vk_2_g22) = paint_bgra(&mut rig, straight, None, 2);
    assert_pixels_close("alpha_mode=2 Gamma22->Gamma22 vs Vulkan", &amd_2_g22, &vk_2_g22, 1);
    assert_pixels_close("alpha_mode=2 Gamma22->Gamma22 vs CPU", &amd_2_g22, &cpu_2_g22, 1);

    let p18_to_p24 =
        ColorTransform::transfer(TransferFunction::Power(1.8), TransferFunction::Power(2.4));
    let mapped_2 = p18_to_p24.map_rgb([
        f64::from(straight[2]) / 255.0,
        f64::from(straight[1]) / 255.0,
        f64::from(straight[0]) / 255.0,
    ]);
    let cpu_2_pow = [
        (mapped_2[2].clamp(0.0, 1.0) * straight_a * 255.0).round() as u8,
        (mapped_2[1].clamp(0.0, 1.0) * straight_a * 255.0).round() as u8,
        (mapped_2[0].clamp(0.0, 1.0) * straight_a * 255.0).round() as u8,
        straight[3],
    ];
    let (amd_2_pow, vk_2_pow) = paint_bgra(&mut rig, straight, Some(Rc::new(p18_to_p24)), 2);
    assert_pixels_close("alpha_mode=2 Power(1.8)->Power(2.4) vs Vulkan", &amd_2_pow, &vk_2_pow, 2);
    assert_pixels_close("alpha_mode=2 Power(1.8)->Power(2.4) vs CPU", &amd_2_pow, &cpu_2_pow, 2);
}

#[test]
fn live_compare_vulkan_linear_blend_hdr_and_effects() {
    let Some(mut rig) = open_test_rig() else {
        eprintln!("skipping live_compare_vulkan_linear_blend_hdr_and_effects: no Navi 31 node");
        return;
    };

    // 1. St2084Pq linear_blend full-frame opaque bottom + translucent top under FlipY and Normal.
    let pq = TransferFunction::St2084Pq;
    let alpha = 128.0 / 255.0;
    let quant = |value: f64| (value.clamp(0.0, 1.0) * 255.0).round() as u8;
    let sample = |byte: u8| f64::from(byte) / 255.0;
    let bottom = quant(pq.encode(0.25));
    let top_red = quant(pq.encode(0.9) * alpha);
    let top_green = quant(pq.encode(0.05) * alpha);
    let decode_premul = |byte: u8| pq.decode(sample(byte) / alpha);
    let blend_linear = |top: u8| {
        quant(pq.encode(decode_premul(top) * alpha + pq.decode(sample(bottom)) * (1.0 - alpha)))
    };
    let blend_encoded = |top: u8| quant(sample(top) + sample(bottom) * (1.0 - alpha));
    let expected_linear =
        [blend_linear(top_green), blend_linear(top_green), blend_linear(top_red), 255];
    let expected_encoded =
        [blend_encoded(top_green), blend_encoded(top_green), blend_encoded(top_red), 255];
    assert!(
        expected_linear[..3]
            .iter()
            .zip(expected_encoded[..3].iter())
            .any(|(l, r)| l.abs_diff(*r) > 1),
        "PQ linear blend must differ from encoded-space blend: {expected_linear:?} vs {expected_encoded:?}"
    );

    let bottom_px = [bottom, bottom, bottom, 255];
    let top_px = [top_green, top_green, top_red, 128];

    let full_scene = |renderer: &mut dyn Renderer,
                      layers: &[([u8; 4], bool)],
                      presentation: OutputPresentationTransform,
                      linear_blend: Option<TransferFunction>| {
        let mut elems = Vec::with_capacity(layers.len());
        for (px, blend) in layers {
            let tex = shm_argb(renderer, px, 1, 1);
            elems.push(tex_element(tex, 0, 0, 1, 1, *blend, u8::MAX, u32::MAX, Mat3::identity()));
        }
        paint_offscreen_linear_blend(renderer, elems, 1, 1, presentation, None, linear_blend)
    };

    for (pres_label, presentation) in [
        ("FlipY", OutputPresentationTransform::FlipY),
        ("Normal", OutputPresentationTransform::Normal),
    ] {
        let amd_lin = full_scene(
            &mut rig.amdgpu,
            &[(bottom_px, false), (top_px, true)],
            presentation,
            Some(pq),
        );
        let vk_lin = full_scene(
            &mut rig.vulkan,
            &[(bottom_px, false), (top_px, true)],
            presentation,
            Some(pq),
        );
        assert_pixels_close(
            &format!("PQ linear_blend {pres_label} vs Vulkan"),
            &amd_lin,
            &vk_lin,
            1,
        );
        assert_pixels_close(
            &format!("PQ linear_blend {pres_label} vs CPU"),
            &amd_lin,
            &expected_linear,
            1,
        );

        let amd_enc =
            full_scene(&mut rig.amdgpu, &[(bottom_px, false), (top_px, true)], presentation, None);
        let vk_enc =
            full_scene(&mut rig.vulkan, &[(bottom_px, false), (top_px, true)], presentation, None);
        assert_pixels_close(&format!("PQ encoded {pres_label} vs Vulkan"), &amd_enc, &vk_enc, 1);
        assert_pixels_close(
            &format!("PQ encoded {pres_label} vs CPU"),
            &amd_enc,
            &expected_encoded,
            1,
        );
        assert_ne!(
            &amd_lin[..3],
            &amd_enc[..3],
            "PQ linear_blend {pres_label} must differ from linear_blend = None"
        );

        // Single opaque layer elides the intermediate cleanly.
        let amd_elided = full_scene(&mut rig.amdgpu, &[(bottom_px, false)], presentation, Some(pq));
        let amd_direct = full_scene(&mut rig.amdgpu, &[(bottom_px, false)], presentation, None);
        assert_eq!(amd_elided, amd_direct, "opaque layer {pres_label} must elide intermediate");
        assert_eq!(amd_elided, bottom_px, "opaque layer {pres_label} must preserve exact pixel");
    }

    // 2. Spatially asymmetric top/bottom half placement under Normal & FlipY.
    // Scene: full 4x4 opaque bottom_px + top-half (0,0,4,2) translucent top_px.
    // Under Normal, y=0..2 maps to framebuffer rows y=2..4 (readback rows 2..4),
    // and direct bottom half y=2..4 maps to framebuffer rows y=0..2 (readback rows 0..2).
    // (Verified against CPU math per D5; Vulkan's prepare_blend_copy double-flips Normal.)
    let asym_scene = |renderer: &mut dyn Renderer| {
        let bot_bytes = solid(bottom_px, 4, 4);
        let top_bytes = solid(top_px, 4, 2);
        let bot_tex = shm_argb(renderer, &bot_bytes, 4, 4);
        let top_tex = shm_argb(renderer, &top_bytes, 4, 2);
        vec![
            tex_element(bot_tex, 0, 0, 4, 4, false, u8::MAX, u32::MAX, Mat3::identity()),
            tex_element(top_tex, 0, 0, 4, 2, true, u8::MAX, u32::MAX, Mat3::identity()),
        ]
    };
    let amd_asym_elems = asym_scene(&mut rig.amdgpu);
    let amd_asym_normal = paint_offscreen_linear_blend(
        &mut rig.amdgpu,
        amd_asym_elems.clone(),
        4,
        4,
        OutputPresentationTransform::Normal,
        None,
        Some(pq),
    );
    for y in 0..2 {
        for x in 0..4 {
            assert_eq!(
                pixel(&amd_asym_normal, 4, x, y),
                &bottom_px,
                "asymmetric Normal direct row {y} col {x} must be opaque bottom"
            );
        }
    }
    for y in 2..4 {
        for x in 0..4 {
            assert_pixels_close(
                &format!("asymmetric Normal blend row {y} col {x} vs CPU"),
                pixel(&amd_asym_normal, 4, x, y),
                &expected_linear,
                1,
            );
        }
    }
    let amd_asym_flipy = paint_offscreen_linear_blend(
        &mut rig.amdgpu,
        amd_asym_elems,
        4,
        4,
        OutputPresentationTransform::FlipY,
        None,
        Some(pq),
    );
    let vk_asym_elems = asym_scene(&mut rig.vulkan);
    let vk_asym_flipy = paint_offscreen_linear_blend(
        &mut rig.vulkan,
        vk_asym_elems,
        4,
        4,
        OutputPresentationTransform::FlipY,
        None,
        Some(pq),
    );
    assert_pixels_close("asymmetric FlipY vs Vulkan", &amd_asym_flipy, &vk_asym_flipy, 1);

    // 3. WindowBorder, WindowShadow, DimOverlay with linear_blend = Some(Gamma22) vs VulkanRenderer.
    let green_8x8 = solid([0, 255, 0, 255], 8, 8);
    let amd_bg_8x8 = shm_argb(&mut rig.amdgpu, &green_8x8, 8, 8);
    let vk_bg_8x8 = shm_argb(&mut rig.vulkan, &green_8x8, 8, 8);
    let g22 = Some(TransferFunction::Gamma22);

    // 3a. DimOverlay over opaque green (check linear dim value & non-double-rendered margin).
    let dim_clip = RootSurfaceClip::new(
        RectI::new(2, 2, 4, 4).expect("dim clip"),
        0,
        RoundingPower::default(),
    );
    let dim_scene = |tex| {
        vec![
            simple_element(tex, 0, 0, 8, 8),
            FrameElement::Effect {
                phase: FramePhase::OverWindow,
                element: EffectElement::DimOverlay { clip: dim_clip, alpha: 128 },
            },
        ]
    };
    let amd_dim_lb = paint_offscreen_linear_blend(
        &mut rig.amdgpu,
        dim_scene(Rc::clone(&amd_bg_8x8)),
        8,
        8,
        OutputPresentationTransform::FlipY,
        None,
        g22,
    );
    let vk_dim_lb = paint_offscreen_linear_blend(
        &mut rig.vulkan,
        dim_scene(Rc::clone(&vk_bg_8x8)),
        8,
        8,
        OutputPresentationTransform::FlipY,
        None,
        g22,
    );
    let expected_dim_g = (((1.0 - 128.0_f64 / 255.0).powf(1.0 / 2.2)) * 255.0).round() as u8;
    assert_eq!(pixel(&amd_dim_lb, 8, 0, 0), &[0, 255, 0, 255], "uncovered dim margin");
    assert_pixels_close(
        "DimOverlay Gamma22 linear_blend center vs CPU",
        pixel(&amd_dim_lb, 8, 4, 4),
        &[0, expected_dim_g, 0, 255],
        2,
    );
    assert_pixels_close("DimOverlay Gamma22 linear_blend vs Vulkan", &amd_dim_lb, &vk_dim_lb, 2);

    // 3b. WindowBorder with translucent gradient over green (decoded effect colors + no double render).
    let border_ring = RoundedRing {
        outer: RootSurfaceClip::new(
            RectI::new(1, 1, 6, 6).expect("border outer"),
            1,
            RoundingPower::default(),
        ),
        inner: RootSurfaceClip::new(
            RectI::new(2, 2, 4, 4).expect("border inner"),
            0,
            RoundingPower::default(),
        ),
    };
    let border_scene = |tex| {
        vec![
            simple_element(tex, 0, 0, 8, 8),
            FrameElement::Effect {
                phase: FramePhase::OverWindow,
                element: EffectElement::WindowBorder {
                    ring: border_ring,
                    gradient: BorderGradient {
                        start_color: RgbaColor::new(220, 80, 40, 180).into(),
                        end_color: RgbaColor::new(40, 120, 220, 180).into(),
                        angle_degrees: 45,
                    },
                    alpha: 200,
                },
            },
        ]
    };
    let amd_border_lb = paint_offscreen_linear_blend(
        &mut rig.amdgpu,
        border_scene(Rc::clone(&amd_bg_8x8)),
        8,
        8,
        OutputPresentationTransform::FlipY,
        None,
        g22,
    );
    let vk_border_lb = paint_offscreen_linear_blend(
        &mut rig.vulkan,
        border_scene(Rc::clone(&vk_bg_8x8)),
        8,
        8,
        OutputPresentationTransform::FlipY,
        None,
        g22,
    );
    assert_eq!(pixel(&amd_border_lb, 8, 0, 0), &[0, 255, 0, 255], "uncovered border margin");
    assert_eq!(pixel(&amd_border_lb, 8, 4, 4), &[0, 255, 0, 255], "border inner hole");
    assert_pixels_close(
        "WindowBorder Gamma22 linear_blend vs Vulkan",
        &amd_border_lb,
        &vk_border_lb,
        2,
    );

    // 3c. WindowShadow over green (decoded shadow color + damage clipping).
    let shadow_scene = |tex| {
        vec![
            simple_element(tex, 0, 0, 8, 8),
            FrameElement::Effect {
                phase: FramePhase::UnderWindow,
                element: EffectElement::WindowShadow {
                    clip: RootSurfaceClip::new(
                        RectI::new(2, 2, 4, 4).expect("shadow clip"),
                        1,
                        RoundingPower::default(),
                    ),
                    style: ShadowVisualStyle {
                        radius: 2,
                        offset_x: 0,
                        offset_y: 0,
                        color: RgbaColor::new(160, 40, 200, 200).into(),
                        power: ShadowPower::default(),
                    },
                    alpha: 200,
                },
            },
        ]
    };
    let amd_shadow_lb = paint_offscreen_linear_blend(
        &mut rig.amdgpu,
        shadow_scene(Rc::clone(&amd_bg_8x8)),
        8,
        8,
        OutputPresentationTransform::FlipY,
        None,
        g22,
    );
    let vk_shadow_lb = paint_offscreen_linear_blend(
        &mut rig.vulkan,
        shadow_scene(Rc::clone(&vk_bg_8x8)),
        8,
        8,
        OutputPresentationTransform::FlipY,
        None,
        g22,
    );
    assert_eq!(pixel(&amd_shadow_lb, 8, 4, 4), &[0, 255, 0, 255], "shadow cutout remains green");
    assert_pixels_close(
        "WindowShadow Gamma22 linear_blend vs Vulkan",
        &amd_shadow_lb,
        &vk_shadow_lb,
        2,
    );

    // 3d. WindowBlurBackdrop inside Gamma22 linear_blend (format-aware FP16 blur pass).
    let mut split_8x4 = Vec::with_capacity(8 * 4 * 4);
    for y in 0..4 {
        for _x in 0..8 {
            if y < 2 {
                split_8x4.extend_from_slice(&[0, 255, 0, 255]);
            } else {
                split_8x4.extend_from_slice(&[255, 0, 0, 255]);
            }
        }
    }
    let amd_split = shm_argb(&mut rig.amdgpu, &split_8x4, 8, 4);
    let blur_scene = vec![
        simple_element(amd_split, 0, 0, 8, 4),
        FrameElement::Effect {
            phase: FramePhase::UnderWindow,
            element: EffectElement::WindowBlurBackdrop {
                ring: hard_ring(
                    RectI::new(0, 0, 8, 4).expect("blur outer"),
                    RectI::new(3, 1, 2, 2).expect("blur inner"),
                ),
                style: BlurVisualStyle { radius: 2, passes: 1 },
                alpha: u8::MAX,
            },
        },
    ];
    let amd_blur_lb = paint_offscreen_linear_blend(
        &mut rig.amdgpu,
        blur_scene,
        8,
        4,
        OutputPresentationTransform::FlipY,
        None,
        g22,
    );
    let blurred_top = pixel(&amd_blur_lb, 8, 2, 1);
    let blurred_bot = pixel(&amd_blur_lb, 8, 2, 2);
    let unblurred_hole = pixel(&amd_blur_lb, 8, 4, 1);
    assert_eq!(unblurred_hole, &[0, 255, 0, 255], "blur inner hole stays unblurred green");
    assert!(
        blurred_top[0] > 20 && blurred_top[1] > 100 && blurred_bot[0] > 100 && blurred_bot[1] > 20,
        "FP16 Gamma22 blur must blend green and blue smoothly across split: top={blurred_top:?} bot={blurred_bot:?}"
    );
    assert_eq!(blurred_top[3], 255);
    assert_eq!(blurred_bot[3], 255);

    // 4. Back-to-back ExplicitInFence + target-resize linear_blend exercises ensure_blend_target
    // reallocation while a prior PendingFrame retains the old Rc<GpuBo>.
    let make_resize_elems = |renderer: &mut dyn Renderer, w: i32, h: i32| {
        let bot = shm_argb(renderer, &solid(bottom_px, w, h), w, h);
        let top = shm_argb(renderer, &solid(top_px, w, h), w, h);
        vec![
            tex_element(bot, 0, 0, w, h, false, u8::MAX, u32::MAX, Mat3::identity()),
            tex_element(top, 0, 0, w, h, true, u8::MAX, u32::MAX, Mat3::identity()),
        ]
    };
    let mut target_64 = rig
        .amdgpu
        .create_offscreen_target(64, 64)
        .expect("offscreen target 64x64");
    let recipe_64 = OutputFrameRecipe { elements: make_resize_elems(&mut rig.amdgpu, 64, 64) };
    let damage_64 = DamageRegion::from_rect(RectI::new(0, 0, 64, 64).expect("damage 64x64"));
    let comp_64 = rig
        .amdgpu
        .render(
            &mut *target_64,
            RenderFrame {
                recipe: &recipe_64,
                damage: &damage_64,
                preserve_contents: false,
                presentation_transform: OutputPresentationTransform::FlipY,
                sync_mode: RenderSyncMode::ExplicitInFence,
                blur_reference: None,
                clear_color: None,
                linear_blend: Some(pq),
                supersample: None,
                supersample_damage: None,
            },
        )
        .expect("render 64x64 linear_blend ExplicitInFence");
    assert!(!comp_64.used_blocking_fallback);
    let fence_64 = comp_64.in_fence_fd.expect("64x64 explicit sync file");

    let mut target_96 = rig
        .amdgpu
        .create_offscreen_target(96, 64)
        .expect("offscreen target 96x64");
    let recipe_96 = OutputFrameRecipe { elements: make_resize_elems(&mut rig.amdgpu, 96, 64) };
    let damage_96 = DamageRegion::from_rect(RectI::new(0, 0, 96, 64).expect("damage 96x64"));
    let comp_96 = rig
        .amdgpu
        .render(
            &mut *target_96,
            RenderFrame {
                recipe: &recipe_96,
                damage: &damage_96,
                preserve_contents: false,
                presentation_transform: OutputPresentationTransform::FlipY,
                sync_mode: RenderSyncMode::BlockingFinishFallback,
                blur_reference: None,
                clear_color: None,
                linear_blend: Some(pq),
                supersample: None,
                supersample_damage: None,
            },
        )
        .expect("render 96x64 linear_blend BlockingFinishFallback");
    assert!(comp_96.used_blocking_fallback);

    rig.amdgpu
        .wait_fence(fence_64)
        .expect("wait for 64x64 linear_blend explicit fence");
    let out_64 = read_target(&mut rig.amdgpu, &*target_64, 64, 64);
    for px in out_64.chunks_exact(4) {
        assert_pixels_close("linear_blend 64x64 ExplicitInFence", px, &expected_linear, 1);
    }
    let out_96 = read_target(&mut rig.amdgpu, &*target_96, 96, 64);
    for px in out_96.chunks_exact(4) {
        assert_pixels_close("linear_blend 96x64 resized target", px, &expected_linear, 1);
    }
}

fn rich_tiled_pattern_rgba(width: i32, height: i32) -> Vec<u8> {
    let mut rgba = Vec::with_capacity((width * height * 4) as usize);
    let half_w = (width / 2).max(1);
    let half_h = (height / 2).max(1);
    for y in 0..height {
        for x in 0..width {
            let px = match (x < half_w, y < half_h) {
                (true, true) => {
                    let r = ((x * 255) / half_w) as u8;
                    let g = ((y * 255) / half_h) as u8;
                    let b = (((x + y) * 255) / (half_w + half_h)) as u8;
                    [r, g, b, 255]
                }
                (false, true) => {
                    let band = ((x / 16) + (y / 16)) % 4;
                    match band {
                        0 => [24, 180, 235, 255],
                        1 => [235, 195, 30, 255],
                        2 => [45, 210, 95, 255],
                        _ => [200, 60, 190, 255],
                    }
                }
                (true, false) => {
                    if ((x / 2) + (y / 2)) % 2 == 0 {
                        [245, 30, 60, 255]
                    } else {
                        [20, 220, 240, 255]
                    }
                }
                (false, false) => {
                    if (x + y) % 2 == 0 {
                        [250, 210, 20, 255]
                    } else {
                        [40, 50, 230, 255]
                    }
                }
            };
            rgba.extend_from_slice(&px);
        }
    }
    rgba
}

fn build_tiled_client_scene(
    renderer: &mut dyn Renderer,
    width: i32,
    height: i32,
) -> Vec<FrameElement> {
    let pat_w = width - 16;
    let pat_h = height - 16;
    let pat_rgba = rich_tiled_pattern_rgba(pat_w, pat_h);
    let pat_tex = renderer
        .upload_rgba(&pat_rgba, pat_w, pat_h)
        .expect("upload tiled pattern rgba");
    let border_ring = RoundedRing {
        outer: RootSurfaceClip::new(
            RectI::new(16, 16, width - 32, height - 32).expect("client border outer"),
            12,
            RoundingPower::default(),
        ),
        inner: RootSurfaceClip::new(
            RectI::new(26, 26, width - 52, height - 52).expect("client border inner"),
            6,
            RoundingPower::default(),
        ),
    };
    vec![
        simple_element(pat_tex, 8, 8, pat_w, pat_h),
        FrameElement::Effect {
            phase: FramePhase::OverWindow,
            element: EffectElement::WindowBorder {
                ring: border_ring,
                gradient: BorderGradient {
                    start_color: RgbaColor::new(255, 190, 40, 235).into(),
                    end_color: RgbaColor::new(40, 175, 255, 235).into(),
                    angle_degrees: 35,
                },
                alpha: 240,
            },
        },
    ]
}

fn build_tiled_scanout_scene(
    renderer: &mut dyn Renderer,
    width: i32,
    height: i32,
    blur_outer: RectI,
) -> Vec<FrameElement> {
    let bg_w = width - 16;
    let bg_h = height - 16;
    let bg_rgba = rich_tiled_pattern_rgba(bg_w, bg_h);
    let bg_tex = renderer
        .upload_rgba(&bg_rgba, bg_w, bg_h)
        .expect("upload scanout backdrop rgba");

    let fg_w = 32;
    let fg_h = 84;
    let mut fg_rgba = Vec::with_capacity((fg_w * fg_h * 4) as usize);
    for y in 0..fg_h {
        for x in 0..fg_w {
            let r = ((x * 255) / fg_w) as u8;
            let g = ((y * 255) / fg_h) as u8;
            let b = 210_u8;
            let a = 220_u8;
            let premul = |c: u8| ((u16::from(c) * u16::from(a) + 127) / 255) as u8;
            fg_rgba.extend_from_slice(&[premul(r), premul(g), premul(b), a]);
        }
    }
    let fg_tex = renderer
        .upload_rgba(&fg_rgba, fg_w, fg_h)
        .expect("upload scanout foreground rgba");

    let blur_inner = RectI::new(
        blur_outer.x + 22,
        blur_outer.y + 16,
        blur_outer.width - 44,
        blur_outer.height - 32,
    )
    .expect("blur inner");
    let blur_ring = RoundedRing {
        outer: RootSurfaceClip::new(blur_outer, 8, RoundingPower::default()),
        inner: RootSurfaceClip::new(blur_inner, 4, RoundingPower::default()),
    };
    let shadow_clip = RootSurfaceClip::new(
        RectI::new(blur_outer.x - 4, blur_outer.y - 4, blur_outer.width + 8, blur_outer.height + 8)
            .expect("shadow clip"),
        8,
        RoundingPower::default(),
    );
    let fg_border_ring = RoundedRing {
        outer: RootSurfaceClip::new(
            RectI::new(148, 18, 36, 92).expect("fg border outer"),
            5,
            RoundingPower::default(),
        ),
        inner: RootSurfaceClip::new(
            RectI::new(153, 23, 26, 82).expect("fg border inner"),
            2,
            RoundingPower::default(),
        ),
    };

    vec![
        simple_element(bg_tex, 8, 8, bg_w, bg_h),
        FrameElement::Effect {
            phase: FramePhase::UnderWindow,
            element: EffectElement::WindowShadow {
                clip: shadow_clip,
                style: ShadowVisualStyle {
                    radius: 6,
                    offset_x: 3,
                    offset_y: 3,
                    color: RgbaColor::new(15, 20, 45, 210).into(),
                    power: ShadowPower::default(),
                },
                alpha: 200,
            },
        },
        FrameElement::Effect {
            phase: FramePhase::UnderWindow,
            element: EffectElement::WindowBlurBackdrop {
                ring: blur_ring,
                style: BlurVisualStyle { radius: 4, passes: 2 },
                alpha: 210,
            },
        },
        tex_element(fg_tex, 150, 22, fg_w, fg_h, true, u8::MAX, u32::MAX, Mat3::identity()),
        FrameElement::Effect {
            phase: FramePhase::OverWindow,
            element: EffectElement::WindowBorder {
                ring: fg_border_ring,
                gradient: BorderGradient {
                    start_color: RgbaColor::new(255, 160, 30, 240).into(),
                    end_color: RgbaColor::new(40, 210, 255, 240).into(),
                    angle_degrees: 45,
                },
                alpha: u8::MAX,
            },
        },
    ]
}

fn assert_scanout_region_pixels_close(
    label: &str,
    amdgpu: &[u8],
    vulkan: &[u8],
    width: i32,
    height: i32,
    blur_outer: RectI,
    compare_alpha: bool,
) {
    assert_eq!(amdgpu.len(), vulkan.len(), "{label}: buffer lengths differ");
    assert_eq!(amdgpu.len(), (width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            let in_blur = x >= blur_outer.x
                && x < blur_outer.x + blur_outer.width
                && y >= blur_outer.y
                && y < blur_outer.y + blur_outer.height;
            let tol = if in_blur { 3 } else { 1 };
            let amd_px = pixel(amdgpu, width, x, y);
            let vk_px = pixel(vulkan, width, x, y);
            if !compare_alpha {
                assert_eq!(
                    amd_px[3], 255,
                    "{label}: px ({x},{y}) expected A == 255, got {amd_px:?}"
                );
            }
            let channels = if compare_alpha { 4 } else { 3 };
            for ch in 0..channels {
                let delta = amd_px[ch].abs_diff(vk_px[ch]);
                assert!(
                    delta <= tol,
                    "{label}: px ({x},{y}) ch {ch} (in_blur={in_blur}): amdgpu={} vulkan={} delta={delta} > {tol}",
                    amd_px[ch],
                    vk_px[ch]
                );
            }
        }
    }
}

#[test]
fn live_compare_vulkan_tiled_and_dcc_client_sampling() {
    let Some(mut rig) = open_test_rig() else {
        eprintln!("skipping live_compare_vulkan_tiled_and_dcc_client_sampling: no Navi 31 node");
        return;
    };

    let dev = AmdGpuDevice::open_from_drm(rig.drm.as_raw_fd()).expect("open AmdGpuDevice");
    let info = dev.info();

    let dcc_pipe_align_128b = DecodedDccModifier {
        retile: false,
        pipe_aligned: true,
        independent_64b: false,
        independent_128b: true,
        max_compressed_block: AMD_FMT_MOD_DCC_BLOCK_128B,
    };
    let dcc_retile_128b = DecodedDccModifier {
        retile: true,
        pipe_aligned: true,
        independent_64b: false,
        independent_128b: true,
        max_compressed_block: AMD_FMT_MOD_DCC_BLOCK_128B,
    };
    let dcc_retile_64b = DecodedDccModifier {
        retile: true,
        pipe_aligned: true,
        independent_64b: true,
        independent_128b: true,
        max_compressed_block: AMD_FMT_MOD_DCC_BLOCK_64B,
    };

    struct ClientCase {
        name: &'static str,
        fourcc: DrmFourcc,
        width: u32,
        height: u32,
        flags: UseFlags,
        tile: AmdGfx11TileMode,
        dcc: Option<DecodedDccModifier>,
        has_alpha: bool,
    }

    let scanout = UseFlags::RENDERING | UseFlags::SCANOUT;
    let render_only = UseFlags::RENDERING;

    let cases = [
        ClientCase {
            name: "Xrgb8888 256K_R_X 300x200",
            fourcc: DrmFourcc::Xrgb8888,
            width: 300,
            height: 200,
            flags: scanout,
            tile: AmdGfx11TileMode::Sw256KbRX,
            dcc: None,
            has_alpha: false,
        },
        ClientCase {
            name: "Argb8888 64K_R_X 300x200",
            fourcc: DrmFourcc::Argb8888,
            width: 300,
            height: 200,
            flags: scanout,
            tile: AmdGfx11TileMode::Sw64KbRX,
            dcc: None,
            has_alpha: true,
        },
        ClientCase {
            name: "Argb8888 256K_R_X + DCC_PIPE_ALIGN 128B 256x256",
            fourcc: DrmFourcc::Argb8888,
            width: 256,
            height: 256,
            flags: render_only,
            tile: AmdGfx11TileMode::Sw256KbRX,
            dcc: Some(dcc_pipe_align_128b),
            has_alpha: true,
        },
        ClientCase {
            name: "Xrgb8888 256K_R_X + DCC_RETILE 128B 300x200",
            fourcc: DrmFourcc::Xrgb8888,
            width: 300,
            height: 200,
            flags: scanout,
            tile: AmdGfx11TileMode::Sw256KbRX,
            dcc: Some(dcc_retile_128b),
            has_alpha: false,
        },
        ClientCase {
            name: "Xrgb8888 256K_R_X + DCC_RETILE 64B 300x200",
            fourcc: DrmFourcc::Xrgb8888,
            width: 300,
            height: 200,
            flags: scanout,
            tile: AmdGfx11TileMode::Sw256KbRX,
            dcc: Some(dcc_retile_64b),
            has_alpha: false,
        },
        ClientCase {
            name: "Xrgb2101010 64K_R_X + DCC_RETILE 128B 256x256",
            fourcc: DrmFourcc::Xrgb2101010,
            width: 256,
            height: 256,
            flags: scanout,
            tile: AmdGfx11TileMode::Sw64KbRX,
            dcc: Some(dcc_retile_128b),
            has_alpha: false,
        },
        ClientCase {
            name: "Abgr16161616f 256K_R_X 128x128",
            fourcc: DrmFourcc::Abgr16161616f,
            width: 128,
            height: 128,
            flags: render_only,
            tile: AmdGfx11TileMode::Sw256KbRX,
            dcc: None,
            has_alpha: true,
        },
        ClientCase {
            name: "Abgr16161616f 64K_D 128x128",
            fourcc: DrmFourcc::Abgr16161616f,
            width: 128,
            height: 128,
            flags: render_only,
            tile: AmdGfx11TileMode::Sw64KbD,
            dcc: None,
            has_alpha: true,
        },
    ];

    for case in cases {
        let modifier = Modifier(encode_amd_gfx11_modifier(
            case.tile,
            case.dcc,
            info.pipe_xor_bits,
            info.packers,
        ));
        let gbm_bo = rig
            .gbm
            .try_create_bo_with_modifiers(
                case.width,
                case.height,
                case.fourcc,
                case.flags,
                &[modifier],
            )
            .unwrap_or_else(|| {
                panic!("GBM allocation failed for {} (mod={:#018x})", case.name, modifier.as_u64())
            });
        let dmabuf = gbm_bo
            .dmabuf()
            .unwrap_or_else(|| panic!("export dmabuf failed for {}", case.name));
        assert_eq!(dmabuf.modifier, modifier, "unexpected modifier for {}", case.name);

        let w = case.width as i32;
        let h = case.height as i32;
        let mut vk_write_target = rig
            .vulkan
            .import_output_target(&dmabuf)
            .unwrap_or_else(|e| panic!("vulkan import_output_target({}) failed: {e}", case.name));
        let write_recipe =
            OutputFrameRecipe { elements: build_tiled_client_scene(&mut rig.vulkan, w, h) };
        let full_damage = DamageRegion::from_rect(RectI::new(0, 0, w, h).expect("full damage"));
        let write_clear = if case.has_alpha { [0.08, 0.14, 0.22, 0.85] } else { OUTPUT_BACKGROUND };
        rig.vulkan
            .render(
                &mut *vk_write_target,
                RenderFrame {
                    recipe: &write_recipe,
                    damage: &full_damage,
                    preserve_contents: false,
                    presentation_transform: OutputPresentationTransform::FlipY,
                    sync_mode: RenderSyncMode::BlockingFinishFallback,
                    blur_reference: None,
                    clear_color: Some(write_clear),
                    linear_blend: None,
                    supersample: None,
                    supersample_damage: None,
                },
            )
            .unwrap_or_else(|e| panic!("vulkan render into {} failed: {e}", case.name));
        drop(vk_write_target);

        let amd_tex = rig
            .amdgpu
            .import_dmabuf(&dmabuf)
            .unwrap_or_else(|e| panic!("amdgpu import_dmabuf({}) failed: {e}", case.name));
        let vk_tex = rig
            .vulkan
            .import_dmabuf(&dmabuf)
            .unwrap_or_else(|e| panic!("vulkan import_dmabuf({}) failed: {e}", case.name));

        let comp_clear = Some([0.05, 0.08, 0.12, 1.0]);
        let amd_id = paint_offscreen(
            &mut rig.amdgpu,
            vec![tex_element(
                Rc::clone(&amd_tex),
                0,
                0,
                w,
                h,
                true,
                u8::MAX,
                u32::MAX,
                Mat3::identity(),
            )],
            w,
            h,
            OutputPresentationTransform::FlipY,
            comp_clear,
        );
        let vk_id = paint_offscreen(
            &mut rig.vulkan,
            vec![tex_element(
                Rc::clone(&vk_tex),
                0,
                0,
                w,
                h,
                true,
                u8::MAX,
                u32::MAX,
                Mat3::identity(),
            )],
            w,
            h,
            OutputPresentationTransform::FlipY,
            comp_clear,
        );
        assert_ne!(
            pixel(&amd_id, w, 2, 2),
            pixel(&amd_id, w, w / 4, h / 4),
            "{}: rendered client buffer must not be uniform",
            case.name
        );
        assert_ne!(
            pixel(&amd_id, w, (w * 3) / 4, h / 4),
            pixel(&amd_id, w, w / 4, (h * 3) / 4),
            "{}: quadrants must differ",
            case.name
        );
        assert_pixels_close(&format!("{} identity", case.name), &amd_id, &vk_id, 1);

        let crop_mat = surface_sample_transform(
            SizeI { width: w, height: h },
            BufferTransform::Normal,
            1,
            SurfaceViewport {
                src: Some(RectF {
                    x: 19.25,
                    y: 13.75,
                    width: (w as f32) * 0.55,
                    height: (h as f32) * 0.6,
                }),
                dst: None,
            },
        );
        let crop_w = 128;
        let crop_h = 96;
        let amd_crop = paint_offscreen(
            &mut rig.amdgpu,
            vec![tex_element(amd_tex, 0, 0, crop_w, crop_h, true, u8::MAX, u32::MAX, crop_mat)],
            crop_w,
            crop_h,
            OutputPresentationTransform::FlipY,
            Some([0.12, 0.07, 0.18, 1.0]),
        );
        let vk_crop = paint_offscreen(
            &mut rig.vulkan,
            vec![tex_element(vk_tex, 0, 0, crop_w, crop_h, true, u8::MAX, u32::MAX, crop_mat)],
            crop_w,
            crop_h,
            OutputPresentationTransform::FlipY,
            Some([0.12, 0.07, 0.18, 1.0]),
        );
        assert_pixels_close(&format!("{} fractional crop", case.name), &amd_crop, &vk_crop, 1);
    }
}

#[test]
fn live_compare_vulkan_tiled_scanout_targets_blur_and_readback() {
    let Some(mut rig) = open_test_rig() else {
        eprintln!(
            "skipping live_compare_vulkan_tiled_scanout_targets_blur_and_readback: no Navi 31 node"
        );
        return;
    };

    let dev = AmdGpuDevice::open_from_drm(rig.drm.as_raw_fd()).expect("open AmdGpuDevice");
    let info = dev.info();

    struct ScanoutCase {
        name: &'static str,
        fourcc: DrmFourcc,
        width: u32,
        height: u32,
        tile: AmdGfx11TileMode,
        compare_alpha: bool,
        run_gamma22_linear_blend: bool,
    }

    let cases = [
        ScanoutCase {
            name: "Xrgb8888 256K_R_X 300x200",
            fourcc: DrmFourcc::Xrgb8888,
            width: 300,
            height: 200,
            tile: AmdGfx11TileMode::Sw256KbRX,
            compare_alpha: true,
            run_gamma22_linear_blend: false,
        },
        ScanoutCase {
            name: "Xrgb2101010 256K_R_X 192x130",
            fourcc: DrmFourcc::Xrgb2101010,
            width: 192,
            height: 130,
            tile: AmdGfx11TileMode::Sw256KbRX,
            compare_alpha: false,
            run_gamma22_linear_blend: false,
        },
        ScanoutCase {
            name: "Argb8888 64K_R_X 300x200",
            fourcc: DrmFourcc::Argb8888,
            width: 300,
            height: 200,
            tile: AmdGfx11TileMode::Sw64KbRX,
            compare_alpha: true,
            run_gamma22_linear_blend: true,
        },
    ];

    for case in cases {
        let modifier =
            Modifier(encode_amd_gfx11_modifier(case.tile, None, info.pipe_xor_bits, info.packers));
        let bo = rig
            .gbm
            .try_create_bo_with_modifiers(
                case.width,
                case.height,
                case.fourcc,
                UseFlags::RENDERING | UseFlags::SCANOUT,
                &[modifier],
            )
            .unwrap_or_else(|| {
                panic!(
                    "GBM scanout allocation failed for {} (mod={:#018x})",
                    case.name,
                    modifier.as_u64()
                )
            });
        let dmabuf = bo
            .dmabuf()
            .unwrap_or_else(|| panic!("export scanout dmabuf failed for {}", case.name));
        assert_eq!(dmabuf.modifier, modifier, "unexpected scanout modifier for {}", case.name);

        let w = case.width as i32;
        let h = case.height as i32;
        let blur_outer = RectI::new(40, 30, 100, 70).expect("blur outer");

        let mut amd_target = rig
            .amdgpu
            .import_output_target(dmabuf)
            .unwrap_or_else(|e| panic!("amdgpu import_output_target({}) failed: {e}", case.name));
        let amd_recipe = OutputFrameRecipe {
            elements: build_tiled_scanout_scene(&mut rig.amdgpu, w, h, blur_outer),
        };
        let full_damage = DamageRegion::from_rect(RectI::new(0, 0, w, h).expect("full damage"));
        rig.amdgpu
            .render(
                &mut *amd_target,
                RenderFrame {
                    recipe: &amd_recipe,
                    damage: &full_damage,
                    preserve_contents: false,
                    presentation_transform: OutputPresentationTransform::FlipY,
                    sync_mode: RenderSyncMode::BlockingFinishFallback,
                    blur_reference: None,
                    clear_color: Some(OUTPUT_BACKGROUND),
                    linear_blend: None,
                    supersample: None,
                    supersample_damage: None,
                },
            )
            .unwrap_or_else(|e| panic!("amdgpu render({}) failed: {e}", case.name));
        let amd_read = read_target(&mut rig.amdgpu, &*amd_target, w, h);

        let vk_scene = build_tiled_scanout_scene(&mut rig.vulkan, w, h, blur_outer);
        let vk_read = paint_offscreen(
            &mut rig.vulkan,
            vk_scene,
            w,
            h,
            OutputPresentationTransform::FlipY,
            Some(OUTPUT_BACKGROUND),
        );

        assert_ne!(
            pixel(&amd_read, w, 2, 2),
            pixel(&amd_read, w, 165, 55),
            "{}: tiled scanout clear margin and foreground must differ",
            case.name
        );
        assert_scanout_region_pixels_close(
            &format!("{} readback vs Vulkan", case.name),
            &amd_read,
            &vk_read,
            w,
            h,
            blur_outer,
            case.compare_alpha,
        );

        // Cross-vendor hardware swizzle proof: import AmdGpuRenderer's finished tiled scanout
        // dma-buf into VulkanRenderer, sample it to an offscreen target, and compare.
        let vk_cross_tex = rig
            .vulkan
            .import_dmabuf(dmabuf)
            .unwrap_or_else(|e| panic!("vulkan cross-import({}) failed: {e}", case.name));
        let vk_cross_read = paint_offscreen(
            &mut rig.vulkan,
            vec![simple_element(vk_cross_tex, 0, 0, w, h)],
            w,
            h,
            OutputPresentationTransform::FlipY,
            None,
        );
        assert_pixels_close(
            &format!("{} Vulkan cross-import vs amdgpu readback", case.name),
            &amd_read,
            &vk_cross_read,
            1,
        );

        if case.run_gamma22_linear_blend {
            let make_lb_scene = |renderer: &mut dyn Renderer| {
                let base = renderer
                    .upload_rgba(&rich_tiled_pattern_rgba(w - 16, h - 16), w - 16, h - 16)
                    .expect("lb base");
                let mut overlay_bytes = Vec::with_capacity(80 * 60 * 4);
                for y in 0..60_i32 {
                    for x in 0..80_i32 {
                        let a = 150_u8;
                        let r = ((x * 255) / 80) as u8;
                        let g = ((y * 255) / 60) as u8;
                        let b = 220_u8;
                        let premul = |c: u8| ((u16::from(c) * u16::from(a) + 127) / 255) as u8;
                        overlay_bytes.extend_from_slice(&[premul(r), premul(g), premul(b), a]);
                    }
                }
                let overlay = renderer
                    .upload_rgba(&overlay_bytes, 80, 60)
                    .expect("lb overlay");
                let ring = RoundedRing {
                    outer: RootSurfaceClip::new(
                        RectI::new(30, 24, 100, 76).expect("lb border outer"),
                        6,
                        RoundingPower::default(),
                    ),
                    inner: RootSurfaceClip::new(
                        RectI::new(38, 32, 84, 60).expect("lb border inner"),
                        3,
                        RoundingPower::default(),
                    ),
                };
                vec![
                    simple_element(base, 8, 8, w - 16, h - 16),
                    tex_element(overlay, 40, 34, 80, 60, true, 210, u32::MAX, Mat3::identity()),
                    FrameElement::Effect {
                        phase: FramePhase::UnderWindow,
                        element: EffectElement::WindowShadow {
                            clip: RootSurfaceClip::new(
                                RectI::new(155, 40, 64, 56).expect("lb shadow"),
                                4,
                                RoundingPower::default(),
                            ),
                            style: ShadowVisualStyle {
                                radius: 6,
                                offset_x: 2,
                                offset_y: 2,
                                color: RgbaColor::new(140, 30, 190, 200).into(),
                                power: ShadowPower::default(),
                            },
                            alpha: 190,
                        },
                    },
                    FrameElement::Effect {
                        phase: FramePhase::OverWindow,
                        element: EffectElement::DimOverlay {
                            clip: RootSurfaceClip::new(
                                RectI::new(165, 48, 44, 40).expect("lb dim"),
                                2,
                                RoundingPower::default(),
                            ),
                            alpha: 120,
                        },
                    },
                    FrameElement::Effect {
                        phase: FramePhase::OverWindow,
                        element: EffectElement::WindowBorder {
                            ring,
                            gradient: BorderGradient {
                                start_color: RgbaColor::new(230, 80, 40, 200).into(),
                                end_color: RgbaColor::new(40, 140, 235, 200).into(),
                                angle_degrees: 30,
                            },
                            alpha: 200,
                        },
                    },
                ]
            };

            let amd_lb_recipe = OutputFrameRecipe { elements: make_lb_scene(&mut rig.amdgpu) };
            rig.amdgpu
                .render(
                    &mut *amd_target,
                    RenderFrame {
                        recipe: &amd_lb_recipe,
                        damage: &full_damage,
                        preserve_contents: false,
                        presentation_transform: OutputPresentationTransform::FlipY,
                        sync_mode: RenderSyncMode::BlockingFinishFallback,
                        blur_reference: None,
                        clear_color: Some(OUTPUT_BACKGROUND),
                        linear_blend: Some(TransferFunction::Gamma22),
                        supersample: None,
                        supersample_damage: None,
                    },
                )
                .unwrap_or_else(|e| {
                    panic!("{} linear_blend Gamma22 render failed: {e}", case.name)
                });
            let amd_lb_read = read_target(&mut rig.amdgpu, &*amd_target, w, h);
            let vk_lb_scene = make_lb_scene(&mut rig.vulkan);
            let vk_lb_read = paint_offscreen_linear_blend(
                &mut rig.vulkan,
                vk_lb_scene,
                w,
                h,
                OutputPresentationTransform::FlipY,
                Some(OUTPUT_BACKGROUND),
                Some(TransferFunction::Gamma22),
            );
            assert_pixels_close(
                &format!("{} linear_blend Gamma22 vs Vulkan", case.name),
                &amd_lb_read,
                &vk_lb_read,
                2,
            );
        }
    }
}

fn paint_offscreen_supersample(
    renderer: &mut dyn Renderer,
    elements: Vec<FrameElement>,
    dst_width: i32,
    dst_height: i32,
    clear_color: Option<[f32; 4]>,
    supersample: GpuSupersampleFrame,
) -> Vec<u8> {
    let mut target = renderer
        .create_offscreen_target(dst_width, dst_height)
        .expect("supersample offscreen target");
    let recipe = OutputFrameRecipe { elements };
    let damage = DamageRegion::from_rect(
        RectI::new(0, 0, supersample.render_width, supersample.render_height)
            .expect("supersample damage"),
    );
    renderer
        .render(
            &mut *target,
            RenderFrame {
                recipe: &recipe,
                damage: &damage,
                preserve_contents: false,
                presentation_transform: OutputPresentationTransform::FlipY,
                sync_mode: RenderSyncMode::BlockingFinishFallback,
                blur_reference: None,
                clear_color,
                linear_blend: None,
                supersample: Some(supersample),
                supersample_damage: None,
            },
        )
        .expect("render offscreen supersample");
    read_target(renderer, &*target, dst_width, dst_height)
}

#[test]
fn live_compare_vulkan_supersample_all_filters() {
    let Some(mut rig) = open_test_rig() else {
        eprintln!("skipping live_compare_vulkan_supersample_all_filters: no Navi 31 node");
        return;
    };

    let render_width = 512;
    let render_height = 288;
    let dst_width = 384;
    let dst_height = 216;
    let clear_color = Some([0.12, 0.18, 0.28, 1.0]);

    let make_scene = |renderer: &mut dyn Renderer| {
        let base_w = render_width - 32;
        let base_h = render_height - 32;
        let base_tex = renderer
            .upload_rgba(&rich_tiled_pattern_rgba(base_w, base_h), base_w, base_h)
            .expect("upload supersample base rgba");

        let ov_w = 128;
        let ov_h = 96;
        let mut ov_rgba = Vec::with_capacity((ov_w * ov_h * 4) as usize);
        for y in 0..ov_h {
            for x in 0..ov_w {
                let r = ((x * 255) / ov_w) as u8;
                let g = ((y * 255) / ov_h) as u8;
                let b = 215_u8;
                let a = 180_u8;
                let premul = |c: u8| ((u16::from(c) * u16::from(a) + 127) / 255) as u8;
                ov_rgba.extend_from_slice(&[premul(r), premul(g), premul(b), a]);
            }
        }
        let ov_tex = renderer
            .upload_rgba(&ov_rgba, ov_w, ov_h)
            .expect("upload supersample overlay rgba");

        let shadow_clip = RootSurfaceClip::new(
            RectI::new(180, 72, 160, 128).expect("supersample shadow clip"),
            14,
            RoundingPower::default(),
        );
        let border_ring = RoundedRing {
            outer: RootSurfaceClip::new(
                RectI::new(172, 64, 176, 144).expect("supersample border outer"),
                16,
                RoundingPower::default(),
            ),
            inner: RootSurfaceClip::new(
                RectI::new(184, 76, 152, 120).expect("supersample border inner"),
                10,
                RoundingPower::default(),
            ),
        };

        vec![
            simple_element(base_tex, 16, 16, base_w, base_h),
            FrameElement::Effect {
                phase: FramePhase::UnderWindow,
                element: EffectElement::WindowShadow {
                    clip: shadow_clip,
                    style: ShadowVisualStyle {
                        radius: 12,
                        offset_x: 6,
                        offset_y: 6,
                        color: RgbaColor::new(18, 24, 52, 210).into(),
                        power: ShadowPower::default(),
                    },
                    alpha: 210,
                },
            },
            tex_element(ov_tex, 196, 88, ov_w, ov_h, true, 220, u32::MAX, Mat3::identity()),
            FrameElement::Effect {
                phase: FramePhase::OverWindow,
                element: EffectElement::WindowBorder {
                    ring: border_ring,
                    gradient: BorderGradient {
                        start_color: RgbaColor::new(255, 175, 40, 240).into(),
                        end_color: RgbaColor::new(40, 200, 255, 240).into(),
                        angle_degrees: 40,
                    },
                    alpha: u8::MAX,
                },
            },
        ]
    };

    let amd_scene = make_scene(&mut rig.amdgpu);
    let vk_scene = make_scene(&mut rig.vulkan);

    let mut catmull_srgb = None;
    for filter in
        [SupersampleFilter::Catmull, SupersampleFilter::Lanczos2, SupersampleFilter::Mitchell]
    {
        let ss = GpuSupersampleFrame {
            render_width,
            render_height,
            filter,
            output_tf: TransferFunction::CompoundPower24,
        };
        let amd_pixels = paint_offscreen_supersample(
            &mut rig.amdgpu,
            amd_scene.clone(),
            dst_width,
            dst_height,
            clear_color,
            ss,
        );
        let vk_pixels = paint_offscreen_supersample(
            &mut rig.vulkan,
            vk_scene.clone(),
            dst_width,
            dst_height,
            clear_color,
            ss,
        );
        assert_ne!(
            pixel(&amd_pixels, dst_width, 2, 2),
            pixel(&amd_pixels, dst_width, dst_width / 2, dst_height / 2),
            "supersample {filter} output must not be uniform"
        );
        assert_pixels_close(
            &format!("supersample {filter} CompoundPower24 vs Vulkan"),
            &amd_pixels,
            &vk_pixels,
            2,
        );
        if matches!(filter, SupersampleFilter::Catmull) {
            catmull_srgb = Some(amd_pixels);
        }
    }

    let power_ss = GpuSupersampleFrame {
        render_width,
        render_height,
        filter: SupersampleFilter::Catmull,
        output_tf: TransferFunction::Power(2.4),
    };
    let amd_power = paint_offscreen_supersample(
        &mut rig.amdgpu,
        amd_scene,
        dst_width,
        dst_height,
        clear_color,
        power_ss,
    );
    let vk_power = paint_offscreen_supersample(
        &mut rig.vulkan,
        vk_scene,
        dst_width,
        dst_height,
        clear_color,
        power_ss,
    );
    assert_pixels_close("supersample catmull Power(2.4) vs Vulkan", &amd_power, &vk_power, 2);
    assert_ne!(
        catmull_srgb
            .as_deref()
            .expect("catmull CompoundPower24 pixels"),
        amd_power.as_slice(),
        "Power(2.4) output must differ from CompoundPower24 (verifies UBO offset 28)"
    );
}
