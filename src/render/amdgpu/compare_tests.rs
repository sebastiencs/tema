//! Live Navi 31 conformance and `VulkanRenderer` pixel-comparison tests for `AmdGpuRenderer`.

use std::{
    os::fd::{AsFd, AsRawFd, OwnedFd},
    ptr,
    rc::Rc,
    time::Duration,
};

use drm::{buffer::DrmFourcc, control::Device as DrmControlDevice};

use crate::{
    config::{RgbaColor, RoundingPower, ShadowPower},
    dmabuf::{
        export_sync_file, DmaBuf, DmaBufId, DmaBufPlane, DMA_BUF_SYNC_READ, DMA_BUF_SYNC_WRITE,
    },
    drm::{node::open_matching_render_node, DrmFd, Modifier},
    gbm::{BufferObject, GbmDevice, UseFlags},
    region::{DamageRegion, RectI},
    render::{
        inert_texture, vulkan::VulkanRenderer, BlurRegion, BlurVisualStyle, BorderGradient,
        EffectElement, FrameElement, FramePhase, OffscreenTarget, OutputFrameRecipe,
        RenderCompletion, RenderFrame, RenderSyncMode, RenderTarget, Renderer, RendererError,
        RoundedRing, ShadowVisualStyle, ShmImage, Texture, TextureElement, TextureMask,
        TextureSource, OUTPUT_BACKGROUND,
    },
    state::RootSurfaceClip,
    sync::{AcquireSync, SyncTimeline},
    transform::{
        surface_sample_transform, BufferTransform, Mat3, OutputPresentationTransform, RectF, SizeI,
        SurfaceViewport,
    },
};

use super::{
    device::AmdGpuDevice,
    ioctl::{
        amdgpu_cs, amdgpu_ctx_alloc, amdgpu_ctx_free, amdgpu_info_hw_ip, syncobj_import_sync_file,
        AmdGpuCsChunk, AmdGpuCsChunkIb, AmdGpuCsChunkSem, AMDGPU_CHUNK_ID_IB,
        AMDGPU_CHUNK_ID_SYNCOBJ_OUT,
    },
    memory::{BoDomain, GpuBo},
    open_test_navi31,
    pm4::{pkt3_header, GFX11_NOP_EMPTY},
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

    // 1. DmaBufId weak cache: Rc::ptr_eq while alive, fresh import after drop.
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
    assert!(weak.upgrade().is_none(), "weak cache must drop texture after last Rc drops");
    let third = rig
        .amdgpu
        .import_dmabuf(cache_dmabuf)
        .expect("fresh import after drop");
    assert!(weak.upgrade().is_none(), "re-import must allocate a fresh texture");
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
    let imported = rig.drm.create_syncobj(false).expect("binary syncobj");
    syncobj_import_sync_file(
        rig.drm.as_fd().as_raw_fd(),
        u32::from(imported),
        blocked.fd().as_raw_fd(),
    )
    .expect("import sync file into syncobj");
    let timeline_handle = rig.drm.create_syncobj(false).expect("timeline syncobj");
    rig.drm
        .syncobj_timeline_transfer(imported, timeline_handle, 0, 1)
        .expect("transfer fence onto timeline point");
    rig.drm.destroy_syncobj(imported).ok();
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
                start_color: RgbaColor::new(255, 255, 255, 255),
                end_color: RgbaColor::new(255, 255, 255, 255),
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
                start_color: RgbaColor::new(255, 255, 255, 255),
                end_color: RgbaColor::new(255, 255, 255, 255),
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
                    start_color: RgbaColor::new(255, 40, 20, 255),
                    end_color: RgbaColor::new(20, 120, 255, 255),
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
                color: RgbaColor::new(0, 0, 0, 255),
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
                color: RgbaColor::new(0, 0, 0, 255),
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
                color: RgbaColor::new(10, 20, 40, 220),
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
    for (label, presentation) in [
        ("WindowBlurBackdrop 2-pass blur_ref FlipY", OutputPresentationTransform::FlipY),
        ("WindowBlurBackdrop 2-pass blur_ref Normal", OutputPresentationTransform::Normal),
    ] {
        let amd_2pass = paint_offscreen_with_blur_ref(
            &mut rig.amdgpu,
            scene_2pass(Rc::clone(&amd_pat)),
            12,
            12,
            presentation,
            None,
            Some((10, 10)),
        );
        let vk_2pass = paint_offscreen_with_blur_ref(
            &mut rig.vulkan,
            scene_2pass(Rc::clone(&vk_pat)),
            12,
            12,
            presentation,
            None,
            Some((10, 10)),
        );
        assert_pixels_close(label, &amd_2pass, &vk_2pass, 3);
    }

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
                        start_color: RgbaColor::new(255, 180, 40, 255),
                        end_color: RgbaColor::new(40, 160, 255, 255),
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
