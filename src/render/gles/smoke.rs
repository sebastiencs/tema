use std::{
    fs::OpenOptions,
    os::fd::{AsFd, OwnedFd},
    path::PathBuf,
    rc::Rc,
};

use crate::{
    config::{RendererSelection, RoundingPower},
    drm::DrmFd,
    gbm::{GbmDevice, UseFlags},
    kms::DrmFourcc,
    region::{DamageRegion, RectI},
    render::{
        color_pipeline::ALPHA_STRAIGHT, create_renderer, gles::GlesRenderer, BlurVisualStyle,
        EffectElement, FrameElement, FramePhase, GraphicsApi, OutputFrameRecipe, RenderFrame,
        RenderSyncMode, Renderer, RendererError, RoundedRing, ShmImage, ShmTextureKey,
        ShmUploadDamage, Texture, TextureElement, TextureMask, TextureSource,
    },
    state::RootSurfaceClip,
    sync::AcquireSync,
    transform::{Mat3, OutputPresentationTransform},
};

struct Device {
    renderer: GlesRenderer,
    gbm: GbmDevice,
}

fn open_render_node() -> Option<OwnedFd> {
    let Ok(entries) = std::fs::read_dir("/dev/dri") else {
        return None;
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("renderD") || name.starts_with("card"))
        })
        .collect();
    paths.sort_by_key(|path| {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        (usize::from(!name.starts_with("renderD")), name.to_string())
    });
    paths.into_iter().find_map(|path| {
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .ok()
            .map(OwnedFd::from)
    })
}

fn device() -> Option<Device> {
    let fd = open_render_node()?;
    let drm = DrmFd::from_owned(fd);
    let gbm = GbmDevice::new(&drm).ok()?;
    let renderer = GlesRenderer::from_gbm(&gbm).ok()?;
    Some(Device { renderer, gbm })
}

fn writable_export(device: &Device, format: DrmFourcc) -> Option<crate::gbm::BufferObject> {
    let attempts = [
        UseFlags::WRITE | UseFlags::LINEAR | UseFlags::RENDERING,
        UseFlags::WRITE | UseFlags::LINEAR,
        UseFlags::CURSOR | UseFlags::WRITE | UseFlags::LINEAR,
    ];
    attempts
        .into_iter()
        .find_map(|flags| device.gbm.try_create_bo_with_size(2, 2, format, flags))
}

fn solid(color: [u8; 4], width: i32, height: i32) -> Vec<u8> {
    let mut bytes = Vec::with_capacity((width * height) as usize * 4);
    for _ in 0..width * height {
        bytes.extend_from_slice(&color);
    }
    bytes
}

fn texture_element(texture: Rc<dyn Texture>, width: i32, height: i32) -> FrameElement {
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
            color: None,
            alpha_mode: 0,
            yuv: None,
            mask: TextureMask::None,
            explicit_sync: false,
        },
    }
}

fn render_solid(
    renderer: &mut GlesRenderer,
    target: &mut dyn crate::render::RenderTarget,
    element: FrameElement,
    damage: RectI,
    preserve_contents: bool,
    sync_mode: RenderSyncMode,
    blur_reference: Option<(i32, i32)>,
) -> crate::render::RenderCompletion {
    let recipe = OutputFrameRecipe { elements: vec![element] };
    let damage_region = DamageRegion::from_rect(damage);
    renderer
        .render(
            target,
            RenderFrame {
                recipe: &recipe,
                damage: &damage_region,
                preserve_contents,
                presentation_transform: OutputPresentationTransform::FlipY,
                sync_mode,
                blur_reference,
                clear_color: None,
                linear_blend: None,
                supersample: None,
                supersample_damage: None,
            },
        )
        .expect("render")
}

fn pixel(bytes: &[u8], stride: usize, x: i32, y: i32) -> [u8; 4] {
    let start = y as usize * stride + x as usize * 4;
    bytes[start..start + 4].try_into().expect("pixel")
}

#[test]
fn shm_upload_renders_its_color() {
    let Some(mut device) = device() else {
        eprintln!("skipping GLES smoke: no DRM render node");
        return;
    };
    let bytes = solid([0, 255, 0, 255], 2, 2);
    let texture = device
        .renderer
        .import_shm(ShmImage {
            bytes: &bytes,
            width: 2,
            height: 2,
            stride: 8,
            fourcc: DrmFourcc::Argb8888,
        })
        .expect("shm import");
    let mut target = device
        .renderer
        .create_offscreen_target(2, 2)
        .expect("offscreen");
    render_solid(
        &mut device.renderer,
        &mut *target,
        texture_element(texture, 2, 2),
        RectI::new(0, 0, 2, 2).unwrap(),
        false,
        RenderSyncMode::BlockingFinishFallback,
        None,
    );
    let mut read = vec![0u8; 16];
    device
        .renderer
        .readback(&*target, RectI::new(0, 0, 2, 2).unwrap(), 8, &mut read)
        .expect("readback");
    assert_eq!(pixel(&read, 8, 0, 0), [0, 255, 0, 255]);
}

#[test]
fn dmabuf_import_is_cached_and_renders() {
    let Some(mut device) = device() else {
        eprintln!("skipping GLES smoke: no DRM render node");
        return;
    };
    let cached = device.gbm.create_bo_with_size(
        2,
        2,
        DrmFourcc::Argb8888,
        UseFlags::RENDERING | UseFlags::SCANOUT,
        &[],
    );
    let cached_dmabuf = cached.dmabuf().expect("exported dmabuf");
    let first = device
        .renderer
        .import_dmabuf(cached_dmabuf)
        .expect("dmabuf import");
    let second = device
        .renderer
        .import_dmabuf(cached_dmabuf)
        .expect("cached import");
    assert!(Rc::ptr_eq(&first, &second));
    let Some(bo) = writable_export(&device, DrmFourcc::Argb8888) else {
        eprintln!("skipping dma-buf pixel import: no CPU-writable exportable buffer");
        return;
    };
    let dmabuf = bo.dmabuf().expect("exported dmabuf");
    let stride = dmabuf.planes[0].stride as usize;
    let mut bytes = vec![0u8; stride * 2];
    for y in 0..2 {
        for x in 0..2 {
            bytes[y * stride + x * 4..y * stride + x * 4 + 4].copy_from_slice(&[0, 0, 255, 255]);
        }
    }
    bo.write(&bytes);
    let first = device
        .renderer
        .import_dmabuf(dmabuf)
        .expect("dmabuf import");
    let second = device
        .renderer
        .import_dmabuf(dmabuf)
        .expect("cached import");
    assert!(Rc::ptr_eq(&first, &second));
    let mut target = device
        .renderer
        .create_offscreen_target(2, 2)
        .expect("offscreen");
    render_solid(
        &mut device.renderer,
        &mut *target,
        texture_element(first, 2, 2),
        RectI::new(0, 0, 2, 2).unwrap(),
        false,
        RenderSyncMode::BlockingFinishFallback,
        None,
    );
    let mut read = vec![0u8; 16];
    device
        .renderer
        .readback(&*target, RectI::new(0, 0, 2, 2).unwrap(), 8, &mut read)
        .expect("readback");
    assert_eq!(pixel(&read, 8, 1, 1), [0, 0, 255, 255]);
}

#[test]
fn effects_darken_and_damage_keeps_untouched_pixels() {
    let Some(mut device) = device() else {
        eprintln!("skipping GLES smoke: no DRM render node");
        return;
    };
    let green = solid([0, 255, 0, 255], 4, 2);
    let texture = device
        .renderer
        .import_shm(ShmImage {
            bytes: &green,
            width: 4,
            height: 2,
            stride: 16,
            fourcc: DrmFourcc::Argb8888,
        })
        .expect("shm import");
    let rect = RectI::new(0, 0, 4, 2).unwrap();
    let clip = RootSurfaceClip::new(rect, 0, RoundingPower::DEFAULT);
    let recipe = OutputFrameRecipe {
        elements: vec![
            texture_element(texture, 4, 2),
            FrameElement::Effect {
                phase: FramePhase::Overlay,
                element: EffectElement::DimOverlay { clip, alpha: 128 },
            },
        ],
    };
    let mut target = device
        .renderer
        .create_offscreen_target(4, 2)
        .expect("offscreen");
    let damage = DamageRegion::from_rect(rect);
    device
        .renderer
        .render(
            &mut *target,
            RenderFrame {
                recipe: &recipe,
                damage: &damage,
                preserve_contents: false,
                presentation_transform: OutputPresentationTransform::FlipY,
                sync_mode: RenderSyncMode::BlockingFinishFallback,
                blur_reference: Some((8, 8)),
                clear_color: None,
                linear_blend: None,
                supersample: None,
                supersample_damage: None,
            },
        )
        .expect("effect render");
    let mut read = vec![0u8; 32];
    device
        .renderer
        .readback(&*target, rect, 16, &mut read)
        .expect("readback");
    assert!(pixel(&read, 16, 1, 0)[1] < 250, "dim overlay should darken green");

    let bo = device.gbm.create_bo_with_size(
        4,
        2,
        DrmFourcc::Xrgb8888,
        UseFlags::RENDERING | UseFlags::SCANOUT,
        &[],
    );
    let output = bo.dmabuf().expect("output dmabuf");
    let mut output_target = device
        .renderer
        .import_output_target(output)
        .expect("output target");
    let repaint = solid([0, 255, 0, 255], 4, 2);
    let painted = device
        .renderer
        .import_shm(ShmImage {
            bytes: &repaint,
            width: 4,
            height: 2,
            stride: 16,
            fourcc: DrmFourcc::Argb8888,
        })
        .expect("repaint import");
    render_solid(
        &mut device.renderer,
        &mut *output_target,
        texture_element(painted, 4, 2),
        rect,
        false,
        RenderSyncMode::BlockingFinishFallback,
        None,
    );
    let left = RectI::new(0, 0, 2, 2).unwrap();
    let empty = OutputFrameRecipe { elements: Vec::new() };
    let left_damage = DamageRegion::from_rect(left);
    device
        .renderer
        .render(
            &mut *output_target,
            RenderFrame {
                recipe: &empty,
                damage: &left_damage,
                preserve_contents: true,
                presentation_transform: OutputPresentationTransform::FlipY,
                sync_mode: RenderSyncMode::BlockingFinishFallback,
                blur_reference: None,
                clear_color: None,
                linear_blend: None,
                supersample: None,
                supersample_damage: None,
            },
        )
        .expect("damage clear");
    let mut preserved = vec![0u8; 32];
    device
        .renderer
        .readback(&*output_target, rect, 16, &mut preserved)
        .expect("damage readback");
    assert_eq!(pixel(&preserved, 16, 0, 0), [40, 40, 40, 255], "damaged pixels clear to #282828");
    assert_eq!(pixel(&preserved, 16, 3, 0), [0, 255, 0, 255]);
}

#[test]
fn explicit_sync_render_exports_a_fence_when_supported() {
    let Some(mut device) = device() else {
        eprintln!("skipping GLES smoke: no DRM render node");
        return;
    };
    let bo = device.gbm.create_bo_with_size(
        2,
        2,
        DrmFourcc::Xrgb8888,
        UseFlags::RENDERING | UseFlags::SCANOUT,
        &[],
    );
    let dmabuf = bo.dmabuf().expect("output dmabuf");
    let mut target = device
        .renderer
        .import_output_target(dmabuf)
        .expect("output target");
    let bytes = solid([255, 0, 0, 255], 2, 2);
    let texture = device
        .renderer
        .import_shm(ShmImage {
            bytes: &bytes,
            width: 2,
            height: 2,
            stride: 8,
            fourcc: DrmFourcc::Argb8888,
        })
        .expect("shm import");
    let sync_mode = if device.renderer.capabilities().explicit_sync {
        RenderSyncMode::ExplicitInFence
    } else {
        RenderSyncMode::BlockingFinishFallback
    };
    let completion = render_solid(
        &mut device.renderer,
        &mut *target,
        texture_element(texture, 2, 2),
        RectI::new(0, 0, 2, 2).unwrap(),
        false,
        sync_mode,
        None,
    );
    assert_eq!(completion.in_fence_fd.is_some(), !completion.used_blocking_fallback);
    if device.renderer.capabilities().explicit_sync {
        assert!(completion.in_fence_fd.is_some(), "explicit sync should export a render fence");
    }
}

#[test]
fn capture_reads_back_the_window_color() {
    let Some(mut device) = device() else {
        eprintln!("skipping GLES smoke: no DRM render node");
        return;
    };
    let bytes = solid([0, 255, 0, 255], 2, 2);
    let texture = device
        .renderer
        .import_shm(ShmImage {
            bytes: &bytes,
            width: 2,
            height: 2,
            stride: 8,
            fourcc: DrmFourcc::Argb8888,
        })
        .expect("shm import");
    let captured = device
        .renderer
        .capture_transparent(
            &[texture_element(texture, 2, 2)],
            2,
            2,
            (8, 8),
            OutputPresentationTransform::FlipY,
        )
        .expect("capture");
    let mut target = device
        .renderer
        .create_offscreen_target(2, 2)
        .expect("offscreen");
    render_solid(
        &mut device.renderer,
        &mut *target,
        texture_element(captured, 2, 2),
        RectI::new(0, 0, 2, 2).unwrap(),
        false,
        RenderSyncMode::BlockingFinishFallback,
        Some((8, 8)),
    );
    let mut read = vec![0u8; 16];
    device
        .renderer
        .readback(&*target, RectI::new(0, 0, 2, 2).unwrap(), 8, &mut read)
        .expect("readback");
    assert_eq!(pixel(&read, 8, 0, 1), [0, 255, 0, 255]);
}

#[test]
fn fullscreen_client_buffer_can_be_composited() {
    let Some(mut device) = device() else {
        eprintln!("skipping GLES smoke: no DRM render node");
        return;
    };
    let Some(bo) = writable_export(&device, DrmFourcc::Xrgb8888) else {
        eprintln!("skipping dma-buf composite: no CPU-writable exportable buffer");
        return;
    };
    let dmabuf = bo.dmabuf().expect("client dmabuf");
    let stride = dmabuf.planes[0].stride as usize;
    let mut bytes = vec![0u8; stride * 2];
    for y in 0..2 {
        for x in 0..2 {
            bytes[y * stride + x * 4..y * stride + x * 4 + 4].copy_from_slice(&[255, 128, 0, 255]);
        }
    }
    bo.write(&bytes);
    let texture = device.renderer.import_dmabuf(dmabuf).expect("import");
    let mut target = device
        .renderer
        .create_offscreen_target(2, 2)
        .expect("offscreen");
    render_solid(
        &mut device.renderer,
        &mut *target,
        texture_element(texture, 2, 2),
        RectI::new(0, 0, 2, 2).unwrap(),
        false,
        RenderSyncMode::BlockingFinishFallback,
        None,
    );
    let mut read = vec![0u8; 16];
    device
        .renderer
        .readback(&*target, RectI::new(0, 0, 2, 2).unwrap(), 8, &mut read)
        .expect("readback");
    assert_eq!(pixel(&read, 8, 0, 0), [255, 128, 0, 255]);
}

#[test]
fn factory_prefers_vulkan_and_falls_back_to_opengl_in_auto() {
    let Some(device) = device() else {
        eprintln!("skipping GLES smoke: no DRM render node");
        return;
    };
    let opengl = create_renderer(RendererSelection::OpenGl, &device.gbm).expect("opengl renderer");
    assert_eq!(opengl.api(), GraphicsApi::OpenGl);
    let vulkan_ok = match create_renderer(RendererSelection::Vulkan, &device.gbm) {
        Ok(vulkan) => {
            assert_eq!(vulkan.api(), GraphicsApi::Vulkan);
            assert!(vulkan.capabilities().explicit_sync);
            true
        }
        Err(error) => {
            assert!(
                !error.contains("not implemented"),
                "vulkan startup should name the missing capability: {error}"
            );
            false
        }
    };
    let auto = create_renderer(RendererSelection::Auto, &device.gbm).expect("auto renderer");
    let expected_auto = if vulkan_ok { GraphicsApi::Vulkan } else { GraphicsApi::OpenGl };
    assert_eq!(auto.api(), expected_auto);
}

fn linear_cursor_bo(gbm: &GbmDevice, size: u32) -> Option<crate::gbm::BufferObject> {
    let attempts = [Some(UseFlags::SCANOUT | UseFlags::RENDERING), Some(UseFlags::empty()), None];
    attempts
        .into_iter()
        .find_map(|flags| gbm.try_create_linear_cursor_bo(size, size, flags))
}

fn render_cursor_image(
    renderer: &mut dyn Renderer,
    target: &mut dyn crate::render::RenderTarget,
    texture: Rc<dyn Texture>,
    image_width: i32,
    image_height: i32,
    target_size: i32,
) {
    let image = RectI::new(0, 0, image_width, image_height).expect("image");
    let bounds = RectI::new(0, 0, target_size, target_size).expect("target");
    let recipe = OutputFrameRecipe {
        elements: vec![FrameElement::Texture {
            phase: FramePhase::Content,
            element: TextureElement {
                source: TextureSource::Texture,
                texture,
                x: 0,
                y: 0,
                width: image_width,
                height: image_height,
                tex_transform: Mat3::identity(),
                damage: DamageRegion::from_rect(image),
                blend: true,
                alpha: u8::MAX,
                alpha_multiplier: u32::MAX,
                color: None,
                alpha_mode: 0,
                yuv: None,
                mask: TextureMask::None,
                explicit_sync: false,
            },
        }],
    };
    let damage = DamageRegion::from_rect(bounds);
    renderer
        .render(
            target,
            RenderFrame {
                recipe: &recipe,
                damage: &damage,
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

#[test]
fn gles_cursor_target_keeps_top_left_and_clears_the_rest() {
    let Some(mut device) = device() else {
        eprintln!("skipping GLES cursor target: no DRM render node");
        return;
    };
    let Some(bo) = linear_cursor_bo(&device.gbm, 4) else {
        eprintln!("skipping GLES cursor target: no linear ARGB8888 scanout buffer");
        return;
    };
    let modifier = bo.modifier();
    if modifier != crate::drm::Modifier::LINEAR && modifier != crate::drm::Modifier::INVALID {
        eprintln!("skipping GLES cursor target: modifier {modifier:?} is not linear");
        return;
    }
    let Some(dmabuf) = bo.dmabuf() else {
        eprintln!("skipping GLES cursor target: buffer exported no dma-buf");
        return;
    };
    let mut target = match device.renderer.import_output_target(dmabuf) {
        Ok(target) => target,
        Err(error) => {
            eprintln!("skipping GLES cursor target: import failed: {error}");
            return;
        }
    };
    let rgba = [
        255, 0, 0, 255, 0, 255, 0, 255, //
        0, 0, 255, 255, 255, 255, 0, 255,
    ];
    let named = device
        .renderer
        .upload_rgba(&rgba, 2, 2)
        .expect("named cursor upload");
    render_cursor_image(&mut device.renderer, &mut *target, named, 2, 2, 4);
    let mut bytes = vec![0u8; 4 * 4 * 4];
    device
        .renderer
        .readback(&*target, RectI::new(0, 0, 4, 4).unwrap(), 16, &mut bytes)
        .expect("cursor readback");
    assert_eq!(pixel(&bytes, 16, 0, 0), [0, 0, 255, 255], "top-left stays red");
    assert_eq!(pixel(&bytes, 16, 0, 1), [255, 0, 0, 255], "second row stays blue");
    assert_eq!(pixel(&bytes, 16, 3, 3), [0, 0, 0, 0], "outside the cursor is transparent");

    let shm = [
        1, 2, 3, 255, 0, 0, 0, 0, //
        0, 0, 0, 0, 0, 0, 0, 0,
    ];
    let imported = device
        .renderer
        .import_shm(ShmImage {
            bytes: &shm,
            width: 2,
            height: 2,
            stride: 8,
            fourcc: DrmFourcc::Argb8888,
        })
        .expect("shm cursor import");
    render_cursor_image(&mut device.renderer, &mut *target, imported, 2, 2, 4);
    device
        .renderer
        .readback(&*target, RectI::new(0, 0, 4, 4).unwrap(), 16, &mut bytes)
        .expect("shm readback");
    assert_eq!(pixel(&bytes, 16, 0, 0), [1, 2, 3, 255]);
    assert_eq!(pixel(&bytes, 16, 0, 1), [0, 0, 0, 0]);

    let small = device
        .renderer
        .upload_rgba(&[255, 255, 255, 255], 1, 1)
        .expect("small cursor");
    render_cursor_image(&mut device.renderer, &mut *target, small, 1, 1, 4);
    device
        .renderer
        .readback(&*target, RectI::new(0, 0, 4, 4).unwrap(), 16, &mut bytes)
        .expect("small cursor readback");
    assert_eq!(pixel(&bytes, 16, 0, 0), [255, 255, 255, 255]);
    assert_eq!(pixel(&bytes, 16, 1, 0), [0, 0, 0, 0], "previous cursor row was cleared");
}

#[test]
fn surface_blur_covers_its_rects_and_leaves_the_gap() {
    let Some(mut device) = device() else {
        eprintln!("skipping GLES smoke: no DRM render node");
        return;
    };
    let width = 8;
    let height = 2;
    let mut bytes = Vec::with_capacity((width * height * 4) as usize);
    for _y in 0..height {
        for x in 0..width {
            let color = if x % 2 == 0 { [255, 0, 0, 255] } else { [0, 0, 255, 255] };
            bytes.extend_from_slice(&color);
        }
    }
    let texture = device
        .renderer
        .import_shm(ShmImage {
            bytes: &bytes,
            width,
            height,
            stride: (width * 4) as usize,
            fourcc: DrmFourcc::Argb8888,
        })
        .expect("shm import");
    let rect = RectI::new(0, 0, width, height).unwrap();
    let left = RectI::new(0, 0, 2, height).unwrap();
    let right = RectI::new(5, 0, 2, height).unwrap();
    let region = crate::render::BlurRegion {
        bounds: RectI::new(0, 0, 7, height).unwrap(),
        rects: Rc::from(vec![left, right]),
    };
    let sharp = OutputFrameRecipe {
        elements: vec![texture_element(Rc::clone(&texture), width, height)],
    };
    let blurred = OutputFrameRecipe {
        elements: vec![
            texture_element(texture, width, height),
            FrameElement::Effect {
                phase: FramePhase::UnderWindow,
                element: EffectElement::SurfaceBlurBackdrop {
                    region,
                    style: crate::render::BlurVisualStyle { radius: 2, passes: 1 },
                    alpha: u8::MAX,
                },
            },
        ],
    };
    let mut target = device
        .renderer
        .create_offscreen_target(width, height)
        .expect("offscreen");
    let damage = DamageRegion::from_rect(rect);
    let render = |renderer: &mut GlesRenderer,
                  target: &mut dyn crate::render::RenderTarget,
                  recipe: &OutputFrameRecipe| {
        renderer
            .render(
                target,
                RenderFrame {
                    recipe,
                    damage: &damage,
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
            .expect("render");
    };
    render(&mut device.renderer, &mut *target, &sharp);
    let stride = (width * 4) as usize;
    let mut original = vec![0u8; stride * height as usize];
    device
        .renderer
        .readback(&*target, rect, stride, &mut original)
        .expect("sharp readback");
    render(&mut device.renderer, &mut *target, &blurred);
    let mut painted = vec![0u8; original.len()];
    device
        .renderer
        .readback(&*target, rect, stride, &mut painted)
        .expect("blur readback");

    for x in [2, 3, 4, 7] {
        assert_eq!(
            pixel(&painted, stride, x, 0),
            pixel(&original, stride, x, 0),
            "pixel outside the blur rects changed at x={x}"
        );
    }
    let inside = pixel(&painted, stride, 0, 0);
    let was = pixel(&original, stride, 0, 0);
    assert_ne!(inside, was, "blur should mix the stripe under the first rect");
    assert!(inside[2] > 0, "blurred red stripe should pick up blue, got {inside:?}");
}

#[test]
#[ignore = "needs a GPU; the buffer a driver cannot render into varies"]
fn an_unrenderable_import_is_an_error_not_a_panic() {
    let Some(mut device) = device() else {
        eprintln!("skipping GLES smoke: no DRM render node");
        return;
    };
    let Some(bo) = device
        .gbm
        .try_create_bo_with_size(2, 2, DrmFourcc::Nv12, UseFlags::LINEAR)
    else {
        eprintln!("skipping: GBM cannot allocate NV12");
        return;
    };
    let Some(dmabuf) = bo.dmabuf() else {
        eprintln!("skipping: NV12 buffer has no dma-buf");
        return;
    };
    assert!(device.renderer.import_output_target(dmabuf).is_err());
}

#[test]
fn identity_texture_renders_after_variant_shader_in_same_batch() {
    let Some(mut device) = device() else {
        eprintln!("skipping GLES smoke: no DRM render node");
        return;
    };
    let variant_bytes = solid([255, 0, 0, 255], 2, 2);
    let identity_bytes = solid([0, 255, 0, 255], 2, 2);
    let variant_texture = device
        .renderer
        .import_shm(ShmImage {
            bytes: &variant_bytes,
            width: 2,
            height: 2,
            stride: 8,
            fourcc: DrmFourcc::Argb8888,
        })
        .expect("variant shm import");
    let identity_texture = device
        .renderer
        .import_shm(ShmImage {
            bytes: &identity_bytes,
            width: 2,
            height: 2,
            stride: 8,
            fourcc: DrmFourcc::Argb8888,
        })
        .expect("identity shm import");
    let left_rect = RectI::new(0, 0, 2, 2).unwrap();
    let right_rect = RectI::new(2, 0, 2, 2).unwrap();
    let full_rect = RectI::new(0, 0, 4, 2).unwrap();
    let recipe = OutputFrameRecipe {
        elements: vec![
            FrameElement::Texture {
                phase: FramePhase::Content,
                element: TextureElement {
                    source: TextureSource::Texture,
                    texture: variant_texture,
                    x: 0,
                    y: 0,
                    width: 2,
                    height: 2,
                    tex_transform: Mat3::identity(),
                    damage: DamageRegion::from_rect(left_rect),
                    blend: false,
                    alpha: u8::MAX,
                    alpha_multiplier: u32::MAX,
                    color: None,
                    alpha_mode: ALPHA_STRAIGHT,
                    yuv: None,
                    mask: TextureMask::None,
                    explicit_sync: false,
                },
            },
            FrameElement::Texture {
                phase: FramePhase::Content,
                element: TextureElement {
                    source: TextureSource::Texture,
                    texture: identity_texture,
                    x: 2,
                    y: 0,
                    width: 2,
                    height: 2,
                    tex_transform: Mat3::identity(),
                    damage: DamageRegion::from_rect(right_rect),
                    blend: false,
                    alpha: u8::MAX,
                    alpha_multiplier: u32::MAX,
                    color: None,
                    alpha_mode: 0,
                    yuv: None,
                    mask: TextureMask::None,
                    explicit_sync: false,
                },
            },
        ],
    };
    let mut target = device
        .renderer
        .create_offscreen_target(4, 2)
        .expect("offscreen");
    let damage = DamageRegion::from_rect(full_rect);
    device
        .renderer
        .render(
            &mut *target,
            RenderFrame {
                recipe: &recipe,
                damage: &damage,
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
        .expect("render");
    let stride = 16;
    let mut read = vec![0u8; stride * 2];
    device
        .renderer
        .readback(&*target, full_rect, stride, &mut read)
        .expect("readback");
    assert_eq!(pixel(&read, stride, 0, 0), [255, 0, 0, 255]);
    assert_eq!(pixel(&read, stride, 2, 0), [0, 255, 0, 255]);
    assert_eq!(pixel(&read, stride, 3, 1), [0, 255, 0, 255]);
}

#[test]
fn non_bpp_aligned_shm_stride_uploads_and_renders() {
    let Some(mut device) = device() else {
        eprintln!("skipping GLES smoke: no DRM render node");
        return;
    };
    let bytes: [u8; 28] = [
        10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 0xaa, 0xbb, 15, 25, 35, 255, 45, 55, 65,
        255, 75, 85, 95, 255, 0xcc, 0xdd,
    ];
    let texture = device
        .renderer
        .import_shm(ShmImage {
            bytes: &bytes,
            width: 3,
            height: 2,
            stride: 14,
            fourcc: DrmFourcc::Argb8888,
        })
        .expect("non-bpp-aligned SHM import");
    let rect = RectI::new(0, 0, 3, 2).unwrap();
    let mut target = device
        .renderer
        .create_offscreen_target(3, 2)
        .expect("offscreen");
    render_solid(
        &mut device.renderer,
        &mut *target,
        texture_element(texture, 3, 2),
        rect,
        false,
        RenderSyncMode::BlockingFinishFallback,
        None,
    );
    let mut pixels = [0_u8; 24];
    device
        .renderer
        .readback(&*target, rect, 12, &mut pixels)
        .expect("readback");
    assert_eq!(&pixels[0..12], &bytes[0..12]);
    assert_eq!(&pixels[12..24], &bytes[14..26]);
}

#[test]
fn normal_transform_blur_matches_flipped_flip_y_blur() {
    let Some(mut device) = device() else {
        eprintln!("skipping GLES smoke: no DRM render node");
        return;
    };
    let size = 12;
    let mut bytes = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let color = match (x < 6, y < 6) {
                (true, true) => [255, 0, 0, 255],
                (false, true) => [0, 255, 0, 255],
                (true, false) => [0, 0, 255, 255],
                (false, false) => [255, 255, 0, 255],
            };
            bytes.extend_from_slice(&color);
        }
    }
    let texture = device
        .renderer
        .import_shm(ShmImage {
            bytes: &bytes,
            width: size,
            height: size,
            stride: (size * 4) as usize,
            fourcc: DrmFourcc::Argb8888,
        })
        .expect("quadrant shm import");
    let rect = RectI::new(0, 0, size, size).unwrap();
    let ring = RoundedRing {
        outer: RootSurfaceClip::new(rect, 0, RoundingPower::default()),
        inner: RootSurfaceClip::new(RectI::new(5, 5, 2, 2).unwrap(), 0, RoundingPower::default()),
    };
    let recipe = OutputFrameRecipe {
        elements: vec![
            texture_element(texture, size, size),
            FrameElement::Effect {
                phase: FramePhase::UnderWindow,
                element: EffectElement::WindowBlurBackdrop {
                    ring,
                    style: BlurVisualStyle { radius: 2, passes: 1 },
                    alpha: u8::MAX,
                },
            },
        ],
    };
    let damage = DamageRegion::from_rect(rect);
    let stride = (size * 4) as usize;
    let mut render_with_transform = |transform: OutputPresentationTransform| {
        let mut target = device
            .renderer
            .create_offscreen_target(size, size)
            .expect("offscreen");
        device
            .renderer
            .render(
                &mut *target,
                RenderFrame {
                    recipe: &recipe,
                    damage: &damage,
                    preserve_contents: false,
                    presentation_transform: transform,
                    sync_mode: RenderSyncMode::BlockingFinishFallback,
                    blur_reference: None,
                    clear_color: None,
                    linear_blend: None,
                    supersample: None,
                    supersample_damage: None,
                },
            )
            .expect("render");
        let mut out = vec![0u8; stride * size as usize];
        device
            .renderer
            .readback(&*target, rect, stride, &mut out)
            .expect("readback");
        out
    };
    let flip_y = render_with_transform(OutputPresentationTransform::FlipY);
    let normal = render_with_transform(OutputPresentationTransform::Normal);

    // Sanity check: the boundary inside the blur ring is actually blurred.
    assert_ne!(pixel(&flip_y, stride, 4, 4), [255, 0, 0, 255]);
    assert_ne!(pixel(&flip_y, stride, 4, 7), [0, 0, 255, 255]);

    for y in 0..size {
        let flipped_y = size - 1 - y;
        for x in 0..size {
            let a = pixel(&normal, stride, x, y);
            let b = pixel(&flip_y, stride, x, flipped_y);
            for c in 0..4 {
                assert!(
                    a[c].abs_diff(b[c]) <= 2,
                    "Normal ({x}, {y})={a:?} != FlipY ({x}, {flipped_y})={b:?} at channel {c}"
                );
            }
        }
    }
}

#[test]
fn last_error_or_default_does_not_panic_on_success() {
    let Some(_device) = device() else {
        eprintln!("skipping GLES smoke: no DRM render node");
        return;
    };
    let _ = super::loader::EGL::last_error();
    assert!(matches!(
        super::loader::EGL::last_error_or_default(),
        khronos_types::egl::Error::BadParameter
    ));
}

#[test]
fn offscreen_target_respects_damage_preserve_contents_clear_color_and_sync() {
    let Some(mut device) = device() else {
        eprintln!("skipping GLES smoke: no DRM render node");
        return;
    };
    let mut target = device
        .renderer
        .create_offscreen_target(4, 4)
        .expect("offscreen");
    let full = RectI::new(0, 0, 4, 4).unwrap();
    let empty = OutputFrameRecipe { elements: Vec::new() };
    device
        .renderer
        .render(
            &mut *target,
            RenderFrame {
                recipe: &empty,
                damage: &DamageRegion::from_rect(full),
                preserve_contents: false,
                presentation_transform: OutputPresentationTransform::FlipY,
                sync_mode: RenderSyncMode::BlockingFinishFallback,
                clear_color: Some([1.0, 0.0, 0.0, 1.0]),
                blur_reference: None,
                linear_blend: None,
                supersample: None,
                supersample_damage: None,
            },
        )
        .expect("red clear render");

    let partial = RectI::new(0, 0, 2, 2).unwrap();
    let completion = device
        .renderer
        .render(
            &mut *target,
            RenderFrame {
                recipe: &empty,
                damage: &DamageRegion::from_rect(partial),
                preserve_contents: true,
                presentation_transform: OutputPresentationTransform::FlipY,
                sync_mode: RenderSyncMode::ExplicitInFence,
                clear_color: Some([0.0, 1.0, 0.0, 1.0]),
                blur_reference: None,
                linear_blend: None,
                supersample: None,
                supersample_damage: None,
            },
        )
        .expect("partial green clear render");
    assert_eq!(completion.in_fence_fd.is_some(), !completion.used_blocking_fallback);
    if device.renderer.capabilities().explicit_sync {
        assert!(completion.in_fence_fd.is_some());
    }

    let stride = 16;
    let mut pixels = vec![0u8; stride * 4];
    device
        .renderer
        .readback(&*target, full, stride, &mut pixels)
        .expect("readback");
    assert_eq!(pixel(&pixels, stride, 0, 0), [0, 255, 0, 255]);
    assert_eq!(pixel(&pixels, stride, 3, 3), [0, 0, 255, 255]);
}

#[test]
fn target_device_id_mismatch_is_rejected() {
    let (Some(mut device_a), Some(mut device_b)) = (device(), device()) else {
        eprintln!("skipping GLES smoke: no DRM render node");
        return;
    };
    let mut target_a = device_a
        .renderer
        .create_offscreen_target(2, 2)
        .expect("offscreen");
    let rect = RectI::new(0, 0, 2, 2).unwrap();
    let empty = OutputFrameRecipe { elements: Vec::new() };
    let damage = DamageRegion::from_rect(rect);
    let render_err = device_b
        .renderer
        .render(
            &mut *target_a,
            RenderFrame {
                recipe: &empty,
                damage: &damage,
                preserve_contents: false,
                presentation_transform: OutputPresentationTransform::FlipY,
                sync_mode: RenderSyncMode::BlockingFinishFallback,
                clear_color: None,
                blur_reference: None,
                linear_blend: None,
                supersample: None,
                supersample_damage: None,
            },
        )
        .unwrap_err();
    assert_eq!(render_err, RendererError::RenderFailed);

    let mut pixels = vec![0u8; 16];
    let readback_err = device_b
        .renderer
        .readback(&*target_a, rect, 8, &mut pixels)
        .unwrap_err();
    assert_eq!(readback_err, RendererError::ReadbackFailed);
}

#[test]
fn gles_device_lost_latch_rejects_subsequent_calls() {
    let Some(mut device) = device() else {
        eprintln!("skipping GLES smoke: no DRM render node");
        return;
    };
    device.renderer.context().handle().mark_lost("test loss");

    assert_eq!(
        device
            .renderer
            .upload_rgba(&[255, 0, 0, 255], 1, 1)
            .unwrap_err(),
        RendererError::DeviceLost
    );
    assert_eq!(
        device.renderer.create_offscreen_target(2, 2).unwrap_err(),
        RendererError::DeviceLost
    );
    let (read_fd, _write_fd) = nix::unistd::pipe().expect("pipe");
    assert_eq!(device.renderer.wait_fence(read_fd).unwrap_err(), RendererError::DeviceLost);
    assert_eq!(
        device
            .renderer
            .wait_acquire(&AcquireSync::None)
            .unwrap_err(),
        RendererError::DeviceLost
    );
}

#[test]
fn gl_texture_drop_after_context_drop_and_across_contexts_is_safe() {
    let (Some(mut device_a), Some(mut device_b)) = (device(), device()) else {
        eprintln!("skipping GLES smoke: no DRM render node");
        return;
    };
    let tex_a = device_a
        .renderer
        .upload_rgba(&[255, 0, 0, 255], 1, 1)
        .expect("upload_a");
    device_b.renderer.context().bind().expect("bind_b");
    drop(tex_a);

    let green = solid([0, 255, 0, 255], 2, 2);
    let tex_b = device_b
        .renderer
        .upload_rgba(&green, 2, 2)
        .expect("upload_b");
    let mut target_b = device_b
        .renderer
        .create_offscreen_target(2, 2)
        .expect("offscreen_b");
    let rect = RectI::new(0, 0, 2, 2).unwrap();
    render_solid(
        &mut device_b.renderer,
        &mut *target_b,
        texture_element(tex_b, 2, 2),
        rect,
        false,
        RenderSyncMode::BlockingFinishFallback,
        None,
    );
    let mut pixels = vec![0u8; 16];
    device_b
        .renderer
        .readback(&*target_b, rect, 8, &mut pixels)
        .expect("readback_b");
    assert_eq!(pixel(&pixels, 8, 0, 0), [0, 255, 0, 255]);

    drop(target_b);
    drop(device_b);
    drop(device_a);

    let Some(mut single) = device() else {
        return;
    };
    let tex = single
        .renderer
        .upload_rgba(&[255, 0, 0, 255], 1, 1)
        .expect("upload_single");
    drop(single);
    drop(tex);
}

#[test]
fn wait_on_native_fence_error_does_not_leak_fd() {
    let Some(device) = device() else {
        eprintln!("skipping GLES smoke: no DRM render node");
        return;
    };
    if !device.renderer.context().supports_native_wait_sync() {
        eprintln!("skipping wait_on_native_fence fd test: EGL_KHR_wait_sync unsupported");
        return;
    }
    device.renderer.context().bind().expect("bind");
    let (read_fd, _write_fd) = nix::unistd::pipe().expect("pipe");
    let Err((_, Some(returned_fd))) = device.renderer.context().wait_on_native_fence(read_fd)
    else {
        panic!("expected wait_on_native_fence to fail and return OwnedFd");
    };
    assert!(nix::fcntl::fcntl(returned_fd.as_fd(), nix::fcntl::FcntlArg::F_GETFD).is_ok());
}

#[test]
fn gles_shm_cached_partial_upload_updates_subrect_and_invalidates() {
    let Some(mut device) = device() else {
        eprintln!("skipping GLES smoke: no DRM render node");
        return;
    };
    let key = ShmTextureKey::next();
    let mut pixels = solid([0, 255, 0, 255], 4, 4);
    let tex1 = device
        .renderer
        .import_shm_cached(
            key,
            1,
            ShmImage {
                bytes: &pixels,
                width: 4,
                height: 4,
                stride: 16,
                fourcc: DrmFourcc::Argb8888,
            },
            ShmUploadDamage::Full,
        )
        .expect("initial cached shm upload");
    assert_eq!(device.renderer.cached_shm_revision(key), Some(1));

    let tex_none = device
        .renderer
        .import_shm_cached(
            key,
            1,
            ShmImage {
                bytes: &pixels,
                width: 4,
                height: 4,
                stride: 16,
                fourcc: DrmFourcc::Argb8888,
            },
            ShmUploadDamage::None,
        )
        .expect("no-op cached shm upload");
    assert!(Rc::ptr_eq(&tex1, &tex_none));

    // Mutate both (0, 0) (outside damage) and (1, 1)..(3, 3) (inside damage) in CPU memory:
    // partial upload must update (1, 1)..(3, 3) to red while keeping GPU (0, 0) green.
    pixels[0..4].copy_from_slice(&[0, 0, 255, 255]);
    for y in 1..3 {
        for x in 1..3 {
            let off = y * 16 + x * 4;
            pixels[off..off + 4].copy_from_slice(&[255, 0, 0, 255]);
        }
    }
    let damage_rects = [RectI::new(1, 1, 2, 2).unwrap()];
    let tex2 = device
        .renderer
        .import_shm_cached(
            key,
            2,
            ShmImage {
                bytes: &pixels,
                width: 4,
                height: 4,
                stride: 16,
                fourcc: DrmFourcc::Argb8888,
            },
            ShmUploadDamage::Partial(&damage_rects),
        )
        .expect("partial cached shm upload");
    assert!(Rc::ptr_eq(&tex1, &tex2));
    assert_eq!(device.renderer.cached_shm_revision(key), Some(2));

    let mut target = device
        .renderer
        .create_offscreen_target(4, 4)
        .expect("offscreen");
    let full = RectI::new(0, 0, 4, 4).unwrap();
    render_solid(
        &mut device.renderer,
        &mut *target,
        texture_element(Rc::clone(&tex2), 4, 4),
        full,
        false,
        RenderSyncMode::BlockingFinishFallback,
        None,
    );
    let mut read = vec![0u8; 64];
    device
        .renderer
        .readback(&*target, full, 16, &mut read)
        .expect("readback");
    assert_eq!(pixel(&read, 16, 0, 0), [0, 255, 0, 255]);
    assert_eq!(pixel(&read, 16, 1, 1), [255, 0, 0, 255]);
    assert_eq!(pixel(&read, 16, 2, 2), [255, 0, 0, 255]);
    assert_eq!(pixel(&read, 16, 3, 3), [0, 255, 0, 255]);

    device.renderer.invalidate_shm(key);
    assert_eq!(device.renderer.cached_shm_revision(key), None);
    let tex3 = device
        .renderer
        .import_shm_cached(
            key,
            3,
            ShmImage {
                bytes: &pixels,
                width: 4,
                height: 4,
                stride: 16,
                fourcc: DrmFourcc::Argb8888,
            },
            ShmUploadDamage::Full,
        )
        .expect("re-upload after invalidate_shm");
    assert!(!Rc::ptr_eq(&tex1, &tex3));
    assert_eq!(device.renderer.cached_shm_revision(key), Some(3));

    let bo = device.gbm.create_bo_with_size(
        2,
        2,
        DrmFourcc::Argb8888,
        UseFlags::RENDERING | UseFlags::SCANOUT,
        &[],
    );
    let dmabuf = bo.dmabuf().expect("exported dmabuf");
    let d1 = device
        .renderer
        .import_dmabuf(dmabuf)
        .expect("first dmabuf import");
    let d2 = device
        .renderer
        .import_dmabuf(dmabuf)
        .expect("cached dmabuf import");
    assert!(Rc::ptr_eq(&d1, &d2));
    device.renderer.invalidate_dmabuf(dmabuf.id);
    let d3 = device
        .renderer
        .import_dmabuf(dmabuf)
        .expect("re-import after invalidate_dmabuf");
    assert!(!Rc::ptr_eq(&d1, &d3));
}

#[test]
fn gles_blur_pool_reuses_scratch_targets_and_renders_identically() {
    let Some(mut device) = device() else {
        eprintln!("skipping GLES smoke: no DRM render node");
        return;
    };
    let width = 8;
    let height = 4;
    let mut bytes = Vec::with_capacity((width * height * 4) as usize);
    for _y in 0..height {
        for x in 0..width {
            let color = if x % 2 == 0 { [255, 0, 0, 255] } else { [0, 0, 255, 255] };
            bytes.extend_from_slice(&color);
        }
    }
    let texture = device
        .renderer
        .import_shm(ShmImage {
            bytes: &bytes,
            width,
            height,
            stride: (width * 4) as usize,
            fourcc: DrmFourcc::Argb8888,
        })
        .expect("shm import");
    let rect = RectI::new(0, 0, width, height).unwrap();
    let blur_rect = RectI::new(1, 0, 6, height).unwrap();
    let region = crate::render::BlurRegion { bounds: blur_rect, rects: Rc::from(vec![blur_rect]) };
    let recipe = OutputFrameRecipe {
        elements: vec![
            texture_element(texture, width, height),
            FrameElement::Effect {
                phase: FramePhase::UnderWindow,
                element: EffectElement::SurfaceBlurBackdrop {
                    region,
                    style: BlurVisualStyle { radius: 2, passes: 1 },
                    alpha: u8::MAX,
                },
            },
        ],
    };
    let mut target = device
        .renderer
        .create_offscreen_target(width, height)
        .expect("offscreen");
    let damage = DamageRegion::from_rect(rect);
    let mut render_and_read = |renderer: &mut GlesRenderer| -> Vec<u8> {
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
                    clear_color: None,
                    linear_blend: None,
                    supersample: None,
                    supersample_damage: None,
                },
            )
            .expect("blur render");
        let stride = (width * 4) as usize;
        let mut pixels = vec![0u8; stride * height as usize];
        renderer
            .readback(&*target, rect, stride, &mut pixels)
            .expect("blur readback");
        pixels
    };

    assert_eq!(
        device
            .renderer
            .context()
            .programs
            .blur_targets
            .borrow()
            .len(),
        0
    );
    let first_pixels = render_and_read(&mut device.renderer);
    assert_eq!(
        device
            .renderer
            .context()
            .programs
            .blur_targets
            .borrow()
            .len(),
        1
    );
    let second_pixels = render_and_read(&mut device.renderer);
    assert_eq!(
        device
            .renderer
            .context()
            .programs
            .blur_targets
            .borrow()
            .len(),
        1
    );
    assert_eq!(first_pixels, second_pixels);

    device.renderer.context().programs.clear_blur_targets();
    assert_eq!(
        device
            .renderer
            .context()
            .programs
            .blur_targets
            .borrow()
            .len(),
        0
    );
}

#[test]
fn gles_three_buffer_swapchain_round_robin_partial_damage_matches_full_render() {
    let Some(mut device) = device() else {
        eprintln!("skipping GLES smoke: no DRM render node");
        return;
    };
    let size = 64;
    let full_rect = RectI::new(0, 0, size, size).unwrap();
    let full_damage = DamageRegion::from_rect(full_rect);
    let import_solid = |renderer: &mut GlesRenderer, color: [u8; 4], w: i32, h: i32| {
        let bytes = solid(color, w, h);
        renderer
            .import_shm(ShmImage {
                bytes: &bytes,
                width: w,
                height: h,
                stride: w as usize * 4,
                fourcc: DrmFourcc::Argb8888,
            })
            .expect("shm import")
    };
    let placed_element = |texture: Rc<dyn Texture>, rect: RectI| FrameElement::Texture {
        phase: FramePhase::Content,
        element: TextureElement {
            source: TextureSource::Texture,
            texture,
            x: rect.x,
            y: rect.y,
            width: rect.width,
            height: rect.height,
            tex_transform: Mat3::identity(),
            damage: DamageRegion::from_rect(rect),
            blend: false,
            alpha: u8::MAX,
            alpha_multiplier: u32::MAX,
            color: None,
            alpha_mode: 0,
            yuv: None,
            mask: TextureMask::None,
            explicit_sync: false,
        },
    };

    let bg_tex = import_solid(&mut device.renderer, [32, 48, 64, 255], size, size);
    let red_tex = import_solid(&mut device.renderer, [0, 0, 255, 255], 16, 16);
    let green_tex = import_solid(&mut device.renderer, [0, 255, 0, 255], 16, 16);
    let blue_tex = import_solid(&mut device.renderer, [255, 0, 0, 255], 16, 16);
    let yellow_tex = import_solid(&mut device.renderer, [0, 255, 255, 255], 16, 16);

    let red_rect = RectI::new(4, 4, 16, 16).unwrap();
    let green_rect = RectI::new(28, 4, 16, 16).unwrap();
    let blue_rect = RectI::new(4, 28, 16, 16).unwrap();
    let yellow_rect = RectI::new(28, 28, 16, 16).unwrap();

    let mut target_a = device
        .renderer
        .create_offscreen_target(size, size)
        .expect("target A");
    let mut target_b = device
        .renderer
        .create_offscreen_target(size, size)
        .expect("target B");
    let mut target_c = device
        .renderer
        .create_offscreen_target(size, size)
        .expect("target C");

    let warm_recipe = OutputFrameRecipe {
        elements: vec![placed_element(Rc::clone(&bg_tex), full_rect)],
    };
    for target in [&mut *target_a, &mut *target_b, &mut *target_c] {
        device
            .renderer
            .render(
                target,
                RenderFrame {
                    recipe: &warm_recipe,
                    damage: &full_damage,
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
            .expect("warm render");
    }

    let render_partial = |renderer: &mut GlesRenderer,
                          target: &mut dyn crate::render::RenderTarget,
                          elements: Vec<FrameElement>,
                          damage: &DamageRegion| {
        let recipe = OutputFrameRecipe { elements };
        renderer
            .render(
                target,
                RenderFrame {
                    recipe: &recipe,
                    damage,
                    preserve_contents: true,
                    presentation_transform: OutputPresentationTransform::FlipY,
                    sync_mode: RenderSyncMode::BlockingFinishFallback,
                    blur_reference: None,
                    clear_color: None,
                    linear_blend: None,
                    supersample: None,
                    supersample_damage: None,
                },
            )
            .expect("partial render");
    };

    // Frame 1 (A): red rect with damage (4, 4, 16, 16).
    let d1 = DamageRegion::from_rect(red_rect);
    render_partial(
        &mut device.renderer,
        &mut *target_a,
        vec![
            placed_element(Rc::clone(&bg_tex), full_rect),
            placed_element(Rc::clone(&red_tex), red_rect),
        ],
        &d1,
    );

    // Frame 2 (B): red + green with unioned age=2 damage (red U green).
    let mut d2 = DamageRegion::from_rect(red_rect);
    d2.add_rect(green_rect);
    render_partial(
        &mut device.renderer,
        &mut *target_b,
        vec![
            placed_element(Rc::clone(&bg_tex), full_rect),
            placed_element(Rc::clone(&red_tex), red_rect),
            placed_element(Rc::clone(&green_tex), green_rect),
        ],
        &d2,
    );

    // Frame 3 (C): red + green + blue with unioned age=3 damage (red U green U blue).
    let mut d3 = d2.clone();
    d3.add_rect(blue_rect);
    render_partial(
        &mut device.renderer,
        &mut *target_c,
        vec![
            placed_element(Rc::clone(&bg_tex), full_rect),
            placed_element(Rc::clone(&red_tex), red_rect),
            placed_element(Rc::clone(&green_tex), green_rect),
            placed_element(Rc::clone(&blue_tex), blue_rect),
        ],
        &d3,
    );

    // Frame 4 (A): all 4 rects with age=3 damage (green U blue U yellow; red preserved in A).
    let mut d4 = DamageRegion::from_rect(green_rect);
    d4.add_rect(blue_rect);
    d4.add_rect(yellow_rect);
    let final_elements = vec![
        placed_element(bg_tex, full_rect),
        placed_element(red_tex, red_rect),
        placed_element(green_tex, green_rect),
        placed_element(blue_tex, blue_rect),
        placed_element(yellow_tex, yellow_rect),
    ];
    render_partial(&mut device.renderer, &mut *target_a, final_elements.clone(), &d4);

    let stride = size as usize * 4;
    let mut actual = vec![0u8; stride * size as usize];
    device
        .renderer
        .readback(&*target_a, full_rect, stride, &mut actual)
        .expect("readback target A");

    let mut target_full = device
        .renderer
        .create_offscreen_target(size, size)
        .expect("target full");
    let full_recipe = OutputFrameRecipe { elements: final_elements };
    device
        .renderer
        .render(
            &mut *target_full,
            RenderFrame {
                recipe: &full_recipe,
                damage: &full_damage,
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
        .expect("full render");
    let mut expected = vec![0u8; stride * size as usize];
    device
        .renderer
        .readback(&*target_full, full_rect, stride, &mut expected)
        .expect("readback full target");

    assert_eq!(actual, expected);
}
