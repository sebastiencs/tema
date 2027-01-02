use std::{os::fd::OwnedFd, rc::Rc};

use crate::{
    color::{ColorRepresentation, ColorTransform},
    dmabuf::DmaBuf,
    kms::{AtomicCommitFlags, AtomicReq, DrmFourcc, FbId, ModeRect},
    region::RectI,
    sync::{AcquireSync, BufferReleaseToken},
};

use super::{
    color_pipeline::{stage_color_pipeline, PlannedColorPipeline},
    kms_submit::{
        buffer_damage_to_mode_rects, stage_plane_commit, PlaneCommit, PrimaryPlaneGeometry,
        PrimaryPlaneProps,
    },
    render_planner::effect_damage_bounds,
    resolve_plane_scanout_format, scene_item_requires_non_color_compositing, CursorPlaneCandidate,
    Drm, DrmFrameBuffer, FormatKind, Plane, RecordedFrameElement, ResolvedScanoutFormat, SceneItem,
    SurfaceKey,
};

#[derive(Debug)]
pub(super) struct PlannedOverlay {
    pub(super) item_index: usize,
    pub(super) surface_key: SurfaceKey,
    pub(super) plane_props: PrimaryPlaneProps,
    pub(super) geometry: PrimaryPlaneGeometry,
    pub(super) framebuffer: Rc<DrmFrameBuffer>,
    /// Owned/shared sync file fd (`AcquireSync::SyncFile` clones its `Rc<OwnedFd>`;
    /// `TimelinePoint::export_sync_file` wraps the exported `OwnedFd` in `Rc::new`).
    /// No lifetime tie to `items`!
    pub(super) acquire_fence: Option<Rc<OwnedFd>>,
    /// Cloned from `items[item_index].release_token` so `items` retains all tokens
    /// intact if `submit_render_buffer` fails and enters the fallback path.
    pub(super) release_token: Option<BufferReleaseToken>,
    pub(super) color_encoding: Option<u64>,
    pub(super) color_range: Option<u64>,
    pub(super) color_pipeline: Option<PlannedColorPipeline>,
    pub(super) damage_rects: Vec<ModeRect>,
    pub(super) pixel_blend_mode: Option<u64>,
    pub(super) fourcc: DrmFourcc,
}

pub(super) fn rect_contains_rect(outer: RectI, inner: RectI) -> bool {
    !outer.is_empty()
        && !inner.is_empty()
        && inner.x >= outer.x
        && inner.y >= outer.y
        && inner.x2() <= outer.x2()
        && inner.y2() <= outer.y2()
}

fn effect_overlaps_rect(element: &crate::render::EffectElement, bounds: RectI) -> bool {
    match element {
        crate::render::EffectElement::WindowBorder { ring, .. } => {
            if !ring.outer.outer_rect.intersects(bounds) {
                return false;
            }
            !(ring.inner.corner_radius == 0 && rect_contains_rect(ring.inner.outer_rect, bounds))
        }
        other => effect_damage_bounds(other).is_some_and(|rect| rect.intersects(bounds)),
    }
}

/// Pure eligibility filter (unit-testable without KMS fd): returns indices into `items`
/// (in front-to-back priority order) that are topmost unoccluded, have an `overlay_buffer`,
/// require no compositor color/mask/alpha compositing, and fit within `output_bounds`
/// with positive width/height.
pub(super) fn select_overlay_candidate_indices(
    items: &[SceneItem],
    frame_elements: &[RecordedFrameElement],
    output_bounds: RectI,
    inhibit_overlays: bool,
) -> Vec<usize> {
    if inhibit_overlays {
        return Vec::new();
    }
    let mut candidates = Vec::new();
    for item_index in (0..items.len()).rev() {
        let item = &items[item_index];
        if item.overlay_buffer.is_none() || scene_item_requires_non_color_compositing(item) {
            continue;
        }
        let bounds = item.state.bounds;
        if !rect_contains_rect(output_bounds, bounds) {
            continue;
        }
        let Some(pos) = frame_elements.iter().position(|element| {
            matches!(element, RecordedFrameElement::Texture { item_index: idx, .. } if *idx == item_index)
        }) else {
            continue;
        };
        let occluded = frame_elements[pos + 1..]
            .iter()
            .any(|element| match element {
                RecordedFrameElement::Texture { item_index: other, .. } => items
                    .get(*other)
                    .is_some_and(|other_item| other_item.state.bounds.intersects(bounds)),
                RecordedFrameElement::Effect { element, .. } => {
                    effect_overlaps_rect(element, bounds)
                }
            });
        if !occluded {
            candidates.push(item_index);
        }
    }
    candidates
}

pub(super) fn plane_supports_overlay(
    plane: &Plane,
    dmabuf: &DmaBuf,
    rep: ColorRepresentation,
    is_fully_opaque: bool,
) -> Option<(ResolvedScanoutFormat, (Option<u64>, Option<u64>))> {
    let resolved = resolve_plane_scanout_format(plane, dmabuf, is_fully_opaque)?;
    let yuv = match dmabuf.format.kind {
        FormatKind::Yuv { .. } => {
            let (encoding, range) = plane.yuv.resolve(rep)?;
            (Some(encoding), Some(range))
        }
        FormatKind::Rgb8 | FormatKind::Rgb10 | FormatKind::Fp16 => (None, None),
    };
    Some((resolved, yuv))
}

pub(super) fn resolve_overlay_color_pipeline(
    plane: &Plane,
    color: Option<&ColorTransform>,
) -> Option<Option<PlannedColorPipeline>> {
    match color {
        Some(transform) => plane.color_pipelines.match_transform(transform).map(Some),
        None => Some(None),
    }
}

/// Pure plane-matching + `TEST_ONLY` allocation loop:
/// For each candidate index (up to available claimed overlay planes), matches a
/// free overlay plane supporting the DMABUF format+modifier (and YUV props if YUV),
/// imports the FB via `get_or_create_scanout_fb`, resolves its acquire fence by
/// matching `&item.sync.acquire` directly (`SyncFile(fd)` -> `Some(Rc::clone(fd))`,
/// `TimelinePoint(pt)` -> `pt.export_sync_file().ok().map(Rc::new)`, dropping the
/// candidate if `export_sync_file` fails), builds `PrimaryPlaneGeometry` with
/// `crtc_x/y/w/h` from `item.state.bounds` and `src_x=0, src_y=0,
/// src_width=(dmabuf.width as u64) << 16, src_height=(dmabuf.height as u64) << 16`,
/// builds a `TEST_ONLY` `AtomicReq` (with `in_fence_fd: None` on primary, overlays,
/// and cursor so live FDs are not touched during probing) containing primary plane +
/// accepted overlays + candidate + detached unused overlays + cursor, and accepts the
/// candidate iff `atomic_commit(AtomicCommitFlags::TEST_ONLY, 0)` returns `Ok(())`.
pub(super) fn allocate_overlay_planes(
    drm: &mut Drm,
    drm_crtc_id: u32,
    items: &[SceneItem],
    frame_elements: &[RecordedFrameElement],
    output_bounds: RectI,
    inhibit_overlays: bool,
    primary_fb: FbId,
    primary_geometry: PrimaryPlaneGeometry,
    cursor: Option<&CursorPlaneCandidate>,
) -> Vec<PlannedOverlay> {
    if inhibit_overlays {
        return Vec::new();
    }
    let Some((crtc, primary_props, overlay_planes)) = drm.output(drm_crtc_id).map(|output| {
        let crtc = output.in_use.crtc.handle;
        let primary_props = output.in_use.primary_plane().0.commit_props();
        let borrowed_cursor_handle = output
            .in_use
            .borrowed_cursor_overlay_plane()
            .map(|p| p.handle);
        let overlays: Vec<Plane> = output
            .in_use
            .overlay_planes()
            .filter(|plane| Some(plane.handle) != borrowed_cursor_handle)
            .cloned()
            .collect();
        (crtc, primary_props, overlays)
    }) else {
        return Vec::new();
    };
    if overlay_planes.is_empty() {
        return Vec::new();
    }

    let candidate_indices =
        select_overlay_candidate_indices(items, frame_elements, output_bounds, inhibit_overlays);
    if candidate_indices.is_empty() {
        return Vec::new();
    }

    let mut used_planes = vec![false; overlay_planes.len()];
    let mut accepted: Vec<PlannedOverlay> = Vec::new();

    for item_index in candidate_indices {
        if accepted.len() == overlay_planes.len() {
            break;
        }
        let item = &items[item_index];
        let Some(surface_key) = item.state.surface_key else {
            continue;
        };
        let Some(content) = item.overlay_buffer.as_ref() else {
            continue;
        };
        let Some(dmabuf) = content.dmabuf() else {
            continue;
        };
        if dmabuf.width <= 0 || dmabuf.height <= 0 {
            continue;
        }

        let Some((plane_idx, plane, resolved, (color_encoding, color_range), color_pipeline)) =
            overlay_planes.iter().enumerate().find_map(|(idx, plane)| {
                if used_planes[idx] {
                    return None;
                }
                let (resolved, yuv_props) = plane_supports_overlay(
                    plane,
                    dmabuf,
                    item.state.representation,
                    item.fully_opaque_buffer,
                )?;
                let color_pipeline = resolve_overlay_color_pipeline(plane, item.color.as_deref())?;
                Some((idx, plane, resolved, yuv_props, color_pipeline))
            })
        else {
            continue;
        };

        let acquire_fence = match &item.sync.acquire {
            AcquireSync::None => None,
            AcquireSync::SyncFile(fd) => Some(Rc::clone(fd)),
            AcquireSync::TimelinePoint { .. } => match item.sync.acquire.export_sync_file() {
                Ok(fd) => Some(Rc::new(fd)),
                Err(_) => continue,
            },
        };

        let Ok(framebuffer) = drm.get_or_create_scanout_fb(dmabuf, resolved.fourcc, content) else {
            continue;
        };

        let geometry = PrimaryPlaneGeometry {
            crtc_x: item.state.bounds.x as u64,
            crtc_y: item.state.bounds.y as u64,
            crtc_width: item.state.bounds.width as u64,
            crtc_height: item.state.bounds.height as u64,
            src_x: 0,
            src_y: 0,
            src_width: (dmabuf.width as u64) << 16,
            src_height: (dmabuf.height as u64) << 16,
        };
        let candidate_props = plane.commit_props();

        let mut req = AtomicReq::new();
        let mut color_blob_guards = Vec::new();
        stage_plane_commit(
            &mut req,
            &PlaneCommit::Attach {
                props: primary_props,
                crtc: Some(crtc),
                fb: Some(primary_fb),
                geometry: Some(primary_geometry),
                in_fence_fd: None,
                damage_clips: Some(0),
                hotspot: None,
                color_encoding: None,
                color_range: None,
                pixel_blend_mode: primary_props.pixel_blend_mode_premultiplied,
            },
        );
        match stage_color_pipeline(
            &drm.fd,
            &mut req,
            primary_props.handle,
            primary_props.color_pipeline,
            None,
        ) {
            Ok(guards) => color_blob_guards.extend(guards),
            Err(_) => continue,
        }
        let mut stage_failed = false;
        for overlay in &accepted {
            stage_plane_commit(
                &mut req,
                &PlaneCommit::Attach {
                    props: overlay.plane_props,
                    crtc: Some(crtc),
                    fb: Some(overlay.framebuffer.id()),
                    geometry: Some(overlay.geometry),
                    in_fence_fd: None,
                    damage_clips: Some(0),
                    hotspot: None,
                    color_encoding: overlay.color_encoding,
                    color_range: overlay.color_range,
                    pixel_blend_mode: overlay.pixel_blend_mode,
                },
            );
            match stage_color_pipeline(
                &drm.fd,
                &mut req,
                overlay.plane_props.handle,
                overlay.plane_props.color_pipeline,
                overlay.color_pipeline.as_ref(),
            ) {
                Ok(guards) => color_blob_guards.extend(guards),
                Err(_) => {
                    stage_failed = true;
                    break;
                }
            }
        }
        if stage_failed {
            continue;
        }
        stage_plane_commit(
            &mut req,
            &PlaneCommit::Attach {
                props: candidate_props,
                crtc: Some(crtc),
                fb: Some(framebuffer.id()),
                geometry: Some(geometry),
                in_fence_fd: None,
                damage_clips: Some(0),
                hotspot: None,
                color_encoding,
                color_range,
                pixel_blend_mode: resolved.pixel_blend_mode,
            },
        );
        match stage_color_pipeline(
            &drm.fd,
            &mut req,
            candidate_props.handle,
            candidate_props.color_pipeline,
            color_pipeline.as_ref(),
        ) {
            Ok(guards) => color_blob_guards.extend(guards),
            Err(_) => continue,
        }
        for (idx, unused) in overlay_planes.iter().enumerate() {
            if !used_planes[idx] && idx != plane_idx {
                stage_plane_commit(
                    &mut req,
                    &PlaneCommit::Detach {
                        handle: unused.handle,
                        fb_id: unused.fb_id,
                        crtc_id: unused.crtc_id,
                    },
                );
            }
        }
        drm.append_cursor_plane_changes_for_test(drm_crtc_id, &mut req, cursor);

        let test_ok = drm
            .fd
            .kms()
            .atomic_commit(&req, AtomicCommitFlags::TEST_ONLY, 0)
            .is_ok();
        drop(color_blob_guards);
        if test_ok {
            used_planes[plane_idx] = true;
            let damage_rects = buffer_damage_to_mode_rects(
                item.buffer_damage.as_ref(),
                dmabuf.width as u32,
                dmabuf.height as u32,
            );
            accepted.push(PlannedOverlay {
                item_index,
                surface_key,
                plane_props: candidate_props,
                geometry,
                framebuffer,
                acquire_fence,
                release_token: item.release_token.clone(),
                color_encoding,
                color_range,
                color_pipeline,
                damage_rects,
                pixel_blend_mode: resolved.pixel_blend_mode,
                fourcc: resolved.fourcc,
            });
        }
    }

    accepted
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{BTreeSet, HashMap},
        os::fd::{FromRawFd, OwnedFd},
        rc::Rc,
    };

    use {
        super::{
            plane_supports_overlay, resolve_overlay_color_pipeline,
            select_overlay_candidate_indices,
        },
        crate::{
            buffer_content::BufferContent,
            clients::{ClientId, Resolved},
            color::{
                yuv::{CoefficientKind, Coefficients, VideoRange},
                ColorRepresentation, ColorTransform, TransferFunction,
            },
            dmabuf::{DmaBuf, DmaBufId, DmaBufPlane},
            drm::{
                color_pipeline::{ColorPipeline, ColoropKind, DrmColorop, PlaneColorPipelines},
                known_format, CrtcId, Geometry, Modifier, Plane, PlaneFormat, PlaneId, PlaneType,
                PropId, Property, RecordedFrameElement, SceneItem, SceneItemContentKey,
                SceneItemKey, SceneItemMask, SceneItemState, YuvPlaneProps,
            },
            kms::{ColoropId, DrmFourcc},
            protocol_generated::{WlBufferId, WlSurfaceId},
            region::{DamageRegion, RectI},
            render::{EffectElement, FramePhase},
            state::{ObjectId, RootSurfaceClip},
            transform,
        },
    };

    fn rect(x: i32, y: i32, width: i32, height: i32) -> RectI {
        RectI::new(x, y, width, height).unwrap()
    }

    fn dummy_dmabuf(fourcc: DrmFourcc, modifier: Modifier) -> DmaBuf {
        let (read_fd, _write_fd) = nix::unistd::pipe().expect("pipe");
        let fd: OwnedFd =
            unsafe { OwnedFd::from_raw_fd(std::os::fd::IntoRawFd::into_raw_fd(read_fd)) };
        DmaBuf {
            id: DmaBufId::next(),
            width: 100,
            height: 100,
            format: known_format(fourcc).expect("known format"),
            modifier,
            planes: Box::new([DmaBufPlane { offset: 0, stride: 400, fd }]),
            sampling_device: None,
        }
    }

    fn make_overlay_item(id: u32, bounds: RectI, fourcc: DrmFourcc) -> SceneItem {
        let surface_key = Resolved::new(
            ClientId::from_raw(1),
            WlSurfaceId::from(id),
            ObjectId::from(id as usize),
        );
        let buffer_id = Resolved::new(
            ClientId::from_raw(1),
            WlBufferId::from(id + 100),
            ObjectId::from((id + 100) as usize),
        );
        let content =
            BufferContent::new_dmabuf(dummy_dmabuf(fourcc, Modifier::LINEAR), false, false);
        SceneItem {
            state: SceneItemState {
                key: SceneItemKey::Surface(surface_key),
                surface_key: Some(surface_key),
                content_key: SceneItemContentKey::Buffer(buffer_id),
                bounds,
                tex_transform: transform::Mat3::identity(),
                alpha: u8::MAX,
                alpha_multiplier: u32::MAX,
                mask: SceneItemMask::None,
                color_description_id: 0,
                render_intent: crate::color::RenderIntent::Perceptual,
                representation: ColorRepresentation::default(),
                anr_dim: false,
            },
            mask: SceneItemMask::None,
            texture: crate::render::inert_texture(),
            damage: DamageRegion::from_rect(bounds),
            buffer_damage: None,
            sample_damage_padding: 0,
            state_has_alpha: false,
            alpha: u8::MAX,
            alpha_multiplier: u32::MAX,
            opaque_region: DamageRegion::from_rect(bounds),
            opaque: true,
            sync: crate::sync::SurfaceSyncState::default(),
            scanout_buffer: None,
            overlay_buffer: Some(content),
            color: None,
            scanout_candidate: false,
            underlay_candidate: false,
            underlay_buffer: None,
            fully_opaque_buffer: true,
            content_revision: 0,
            presentation_feedbacks: Vec::new(),
            release_token: None,
        }
    }

    fn dummy_plane(formats: HashMap<DrmFourcc, PlaneFormat>, yuv: YuvPlaneProps) -> Plane {
        let prop = |id: u32| PropId::new(id).unwrap();
        let geom_prop = |id: u32| Property { handle: prop(id), value: 0 };
        Plane {
            handle: PlaneId::new(300).unwrap(),
            kind: PlaneType::Overlay,
            crtc: Geometry {
                x: geom_prop(1),
                y: geom_prop(2),
                width: geom_prop(3),
                height: geom_prop(4),
            },
            src: Geometry {
                x: geom_prop(5),
                y: geom_prop(6),
                width: geom_prop(7),
                height: geom_prop(8),
            },
            formats,
            possible_crtcs: 1,
            crtc_handle: Some(CrtcId::new(40).unwrap()),
            fb_id: prop(9),
            crtc_id: prop(10),
            in_fence_fd: Some(prop(11)),
            fb_damage_clips: None,
            fb_handle: None,
            hotspot_x: None,
            hotspot_y: None,
            size_hints: Vec::new(),
            yuv,
            zpos: Some(2),
            color_pipelines: Default::default(),
            pixel_blend_mode: Default::default(),
        }
    }

    #[test]
    fn select_overlay_candidate_indices_promotes_unoccluded_opaque_and_yuv_and_skips_occluded_or_inhibited(
    ) {
        let output = rect(0, 0, 1920, 1080);

        // 0: opaque XRGB8888 occluded by item 1
        let item0_occluded = make_overlay_item(1, rect(10, 10, 200, 200), DrmFourcc::Xrgb8888);
        // 1: opaque XRGB8888 unoccluded (overlaps 0, does not overlap 2 or 3)
        let item1_top_opaque = make_overlay_item(2, rect(100, 100, 300, 300), DrmFourcc::Xrgb8888);
        // 2: NV12 YUV unoccluded
        let item2_top_yuv = make_overlay_item(3, rect(500, 100, 400, 300), DrmFourcc::Nv12);
        // 3: NV12 YUV occluded by a subsequent Effect (DimOverlay)
        let item3_effect_occluded =
            make_overlay_item(4, rect(1000, 100, 200, 200), DrmFourcc::Nv12);
        // 4: out-of-bounds item (extends past output_bounds)
        let item4_oob = make_overlay_item(5, rect(1800, 100, 200, 200), DrmFourcc::Xrgb8888);
        // 5: color-transformed surface with an overlay_buffer is eligible for hardware color pipeline matching
        let mut item5_color = make_overlay_item(6, rect(100, 600, 200, 200), DrmFourcc::Xrgb8888);
        let xform = ColorTransform::from_linear_matrix(
            TransferFunction::Gamma22,
            [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
        );
        item5_color.color = Some(Rc::new(xform));
        // 6: no overlay_buffer (e.g. alpha-blended ARGB8888)
        let mut item6_no_buf = make_overlay_item(7, rect(400, 600, 200, 200), DrmFourcc::Xrgb8888);
        item6_no_buf.overlay_buffer = None;
        // 7: non-color compositor compositing (translucent alpha)
        let mut item7_alpha = make_overlay_item(8, rect(700, 600, 200, 200), DrmFourcc::Xrgb8888);
        item7_alpha.alpha = 128;

        let items = vec![
            item0_occluded,
            item1_top_opaque,
            item2_top_yuv,
            item3_effect_occluded,
            item4_oob,
            item5_color,
            item6_no_buf,
            item7_alpha,
        ];
        let frame_elements = vec![
            RecordedFrameElement::Texture { phase: FramePhase::Content, item_index: 0 },
            RecordedFrameElement::Texture { phase: FramePhase::Content, item_index: 1 },
            RecordedFrameElement::Texture { phase: FramePhase::Content, item_index: 2 },
            RecordedFrameElement::Texture { phase: FramePhase::Content, item_index: 3 },
            RecordedFrameElement::Effect {
                phase: FramePhase::Overlay,
                element: EffectElement::DimOverlay {
                    clip: RootSurfaceClip::new(
                        rect(1050, 150, 50, 50),
                        0,
                        crate::config::RoundingPower::DEFAULT,
                    ),
                    alpha: 128,
                },
            },
            RecordedFrameElement::Texture { phase: FramePhase::Content, item_index: 4 },
            RecordedFrameElement::Texture { phase: FramePhase::Content, item_index: 5 },
            RecordedFrameElement::Texture { phase: FramePhase::Content, item_index: 6 },
            RecordedFrameElement::Texture { phase: FramePhase::Content, item_index: 7 },
        ];

        // Front-to-back priority order: item 5, item 2, then item 1 (item 7 skipped for alpha).
        assert_eq!(
            select_overlay_candidate_indices(&items, &frame_elements, output, false),
            vec![5, 2, 1]
        );
        // Inhibited returns empty.
        assert!(select_overlay_candidate_indices(&items, &frame_elements, output, true).is_empty());
    }

    #[test]
    fn color_transformed_surface_falls_back_to_gpu_when_plane_has_no_matching_pipeline() {
        let mut plane = dummy_plane(HashMap::new(), YuvPlaneProps::default());
        let xform = ColorTransform::from_linear_matrix(
            TransferFunction::Gamma22,
            [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
        );

        // Identity (None) requires no hardware pipeline.
        assert!(matches!(resolve_overlay_color_pipeline(&plane, None), Some(None)));

        // Plane without color pipelines rejects color-transformed overlay -> GPU shader fallback.
        assert!(resolve_overlay_color_pipeline(&plane, Some(&xform)).is_none());

        // Plane with a pipeline that lacks Gamma22 / Ctm3x4 also rejects -> GPU fallback.
        let prop = |id: u32| PropId::new(id).unwrap();
        let cid = |id: u32| ColoropId::new(id).unwrap();
        plane.color_pipelines = PlaneColorPipelines {
            prop: Some(prop(50)),
            pipelines: vec![ColorPipeline {
                head: cid(100),
                ops: vec![DrmColorop {
                    id: cid(100),
                    bypass_prop: None,
                    kind: ColoropKind::Multiplier { prop: prop(51) },
                }],
            }],
        };
        assert!(resolve_overlay_color_pipeline(&plane, Some(&xform)).is_none());

        // Plane with matching Gamma22 decode + Ctm3x4 + Gamma22 inverse succeeds.
        plane.color_pipelines.pipelines.push(ColorPipeline {
            head: cid(200),
            ops: vec![
                DrmColorop {
                    id: cid(200),
                    bypass_prop: Some(prop(60)),
                    kind: ColoropKind::Curve1d {
                        prop: prop(61),
                        srgb_eotf: None,
                        srgb_inv_eotf: None,
                        pq_125_eotf: None,
                        pq_125_inv_eotf: None,
                        gamma22: Some(0),
                        gamma22_inv: Some(1),
                    },
                },
                DrmColorop {
                    id: cid(201),
                    bypass_prop: Some(prop(62)),
                    kind: ColoropKind::Ctm3x4 { data_prop: prop(63) },
                },
                DrmColorop {
                    id: cid(202),
                    bypass_prop: Some(prop(64)),
                    kind: ColoropKind::Curve1d {
                        prop: prop(65),
                        srgb_eotf: None,
                        srgb_inv_eotf: None,
                        pq_125_eotf: None,
                        pq_125_inv_eotf: None,
                        gamma22: Some(0),
                        gamma22_inv: Some(1),
                    },
                },
            ],
        });
        assert!(matches!(resolve_overlay_color_pipeline(&plane, Some(&xform)), Some(Some(_))));
    }

    #[test]
    fn plane_supports_overlay_checks_format_modifier_and_yuv_props() {
        let prop = |id: u32| PropId::new(id).unwrap();
        let yuv_props = YuvPlaneProps {
            color_encoding: Some(prop(20)),
            encoding_bt601: Some(1),
            encoding_bt709: Some(2),
            encoding_bt2020: None,
            color_range: Some(prop(21)),
            range_limited: Some(4),
            range_full: Some(5),
        };
        let formats = HashMap::from([
            (
                DrmFourcc::Xrgb8888,
                PlaneFormat {
                    format: known_format(DrmFourcc::Xrgb8888).unwrap().clone(),
                    modifiers: BTreeSet::from([Modifier::LINEAR]),
                },
            ),
            (
                DrmFourcc::Nv12,
                PlaneFormat {
                    format: known_format(DrmFourcc::Nv12).unwrap().clone(),
                    modifiers: BTreeSet::from([Modifier::LINEAR]),
                },
            ),
        ]);
        let plane = dummy_plane(formats, yuv_props);

        // Matching RGB format + modifier succeeds with (None, None).
        let rgb_linear = dummy_dmabuf(DrmFourcc::Xrgb8888, Modifier::LINEAR);
        assert_eq!(
            plane_supports_overlay(&plane, &rgb_linear, ColorRepresentation::default(), true),
            Some((
                super::ResolvedScanoutFormat {
                    fourcc: DrmFourcc::Xrgb8888,
                    pixel_blend_mode: None,
                },
                (None, None),
            ))
        );

        // Mismatched modifier (without Modifier::INVALID wildcard) is rejected.
        let rgb_other_mod = dummy_dmabuf(DrmFourcc::Xrgb8888, Modifier(42));
        assert_eq!(
            plane_supports_overlay(&plane, &rgb_other_mod, ColorRepresentation::default(), true),
            None
        );

        // Missing format is rejected.
        let p010 = dummy_dmabuf(DrmFourcc::P010, Modifier::LINEAR);
        assert_eq!(
            plane_supports_overlay(&plane, &p010, ColorRepresentation::default(), true),
            None
        );

        // Matching YUV format resolves default BT.709 limited and explicit BT.601 full.
        let nv12 = dummy_dmabuf(DrmFourcc::Nv12, Modifier::LINEAR);
        assert_eq!(
            plane_supports_overlay(&plane, &nv12, ColorRepresentation::default(), true),
            Some((
                super::ResolvedScanoutFormat { fourcc: DrmFourcc::Nv12, pixel_blend_mode: None },
                (Some(2), Some(4)),
            ))
        );
        assert_eq!(
            plane_supports_overlay(
                &plane,
                &nv12,
                ColorRepresentation {
                    coefficients: Some(Coefficients {
                        kind: CoefficientKind::Bt601,
                        range: VideoRange::Full,
                    }),
                    ..Default::default()
                },
                true,
            ),
            Some((
                super::ResolvedScanoutFormat { fourcc: DrmFourcc::Nv12, pixel_blend_mode: None },
                (Some(1), Some(5)),
            ))
        );

        // YUV encoding missing from plane props (BT.2020) or Identity is rejected.
        assert_eq!(
            plane_supports_overlay(
                &plane,
                &nv12,
                ColorRepresentation {
                    coefficients: Some(Coefficients {
                        kind: CoefficientKind::Bt2020,
                        range: VideoRange::Limited,
                    }),
                    ..Default::default()
                },
                true,
            ),
            None
        );
        assert_eq!(
            plane_supports_overlay(
                &plane,
                &nv12,
                ColorRepresentation {
                    coefficients: Some(Coefficients {
                        kind: CoefficientKind::Identity,
                        range: VideoRange::Full,
                    }),
                    ..Default::default()
                },
                true,
            ),
            None
        );
    }

    #[test]
    fn unrounded_window_border_allows_interior_overlay_while_rounded_border_blocks() {
        let output = rect(0, 0, 1920, 1080);
        let item_bounds = rect(100, 100, 800, 600);
        let items = vec![make_overlay_item(1, item_bounds, DrmFourcc::Xrgb8888)];

        let make_border = |outer: RectI, inner: RectI, inner_radius: i32| {
            let color = crate::config::RgbaColor::new(255, 255, 255, 255);
            RecordedFrameElement::Effect {
                phase: FramePhase::Overlay,
                element: EffectElement::WindowBorder {
                    ring: crate::render::RoundedRing {
                        outer: RootSurfaceClip::new(
                            outer,
                            inner_radius,
                            crate::config::RoundingPower::DEFAULT,
                        ),
                        inner: RootSurfaceClip::new(
                            inner,
                            inner_radius,
                            crate::config::RoundingPower::DEFAULT,
                        ),
                    },
                    gradient: crate::render::BorderGradient {
                        start_color: color.into(),
                        end_color: color.into(),
                        angle_degrees: 0,
                    },
                    alpha: u8::MAX,
                },
            }
        };

        // Unrounded border surrounding the item interior allows overlay promotion.
        let unrounded_elements = vec![
            RecordedFrameElement::Texture { phase: FramePhase::Content, item_index: 0 },
            make_border(rect(96, 96, 808, 608), item_bounds, 0),
        ];
        assert_eq!(
            select_overlay_candidate_indices(&items, &unrounded_elements, output, false),
            vec![0]
        );

        // Unrounded border whose stroke overlaps the item still blocks promotion.
        let overlapping_elements = vec![
            RecordedFrameElement::Texture { phase: FramePhase::Content, item_index: 0 },
            make_border(rect(96, 96, 808, 608), rect(104, 100, 796, 600), 0),
        ];
        assert!(select_overlay_candidate_indices(&items, &overlapping_elements, output, false)
            .is_empty());

        // Rounded border (corner_radius > 0) blocks promotion even when inner_rect contains bounds.
        let rounded_elements = vec![
            RecordedFrameElement::Texture { phase: FramePhase::Content, item_index: 0 },
            make_border(rect(96, 96, 808, 608), item_bounds, 12),
        ];
        assert!(
            select_overlay_candidate_indices(&items, &rounded_elements, output, false).is_empty()
        );

        // Disjoint rounded border elsewhere on screen does not block promotion.
        let disjoint_elements = vec![
            RecordedFrameElement::Texture { phase: FramePhase::Content, item_index: 0 },
            make_border(rect(1000, 100, 200, 200), rect(1004, 104, 192, 192), 12),
        ];
        assert_eq!(
            select_overlay_candidate_indices(&items, &disjoint_elements, output, false),
            vec![0]
        );
    }

    #[test]
    fn opaque_argb8888_surface_promotes_via_blend_mode_none_or_linear_alias() {
        let output = rect(0, 0, 1920, 1080);
        let prop = |id: u32| PropId::new(id).unwrap();
        let compressed_mod = Modifier(0x0200_0000_0010_0001);

        let opaque_argb = make_overlay_item(1, rect(100, 100, 300, 300), DrmFourcc::Argb8888);
        let mut translucent_argb =
            make_overlay_item(2, rect(500, 100, 300, 300), DrmFourcc::Argb8888);
        translucent_argb.overlay_buffer = None;
        translucent_argb.fully_opaque_buffer = false;

        let items = vec![opaque_argb, translucent_argb];
        let frame_elements = vec![
            RecordedFrameElement::Texture { phase: FramePhase::Content, item_index: 0 },
            RecordedFrameElement::Texture { phase: FramePhase::Content, item_index: 1 },
        ];
        assert_eq!(
            select_overlay_candidate_indices(&items, &frame_elements, output, false),
            vec![0]
        );

        let argb_compressed = dummy_dmabuf(DrmFourcc::Argb8888, compressed_mod);
        let argb_linear = dummy_dmabuf(DrmFourcc::Argb8888, Modifier::LINEAR);

        // Tier 1 overlay plane: supports Argb8888 + pixel blend mode "None" & "Pre-multiplied".
        let mut tier1_plane = dummy_plane(
            HashMap::from([(
                DrmFourcc::Argb8888,
                PlaneFormat {
                    format: known_format(DrmFourcc::Argb8888).unwrap().clone(),
                    modifiers: BTreeSet::from([Modifier::LINEAR, compressed_mod]),
                },
            )]),
            YuvPlaneProps::default(),
        );
        tier1_plane.pixel_blend_mode = super::super::PixelBlendModeProps {
            prop: Some(prop(20)),
            premultiplied: Some(1),
            none: Some(0),
        };
        assert_eq!(
            plane_supports_overlay(
                &tier1_plane,
                &argb_compressed,
                ColorRepresentation::default(),
                true
            ),
            Some((
                super::ResolvedScanoutFormat {
                    fourcc: DrmFourcc::Argb8888,
                    pixel_blend_mode: Some(0),
                },
                (None, None),
            ))
        );
        assert_eq!(
            plane_supports_overlay(
                &tier1_plane,
                &argb_compressed,
                ColorRepresentation::default(),
                false,
            ),
            None
        );

        // Tier 2 overlay plane: no "None" blend mode, Xrgb8888 supports LINEAR + compressed_mod.
        // Only LINEAR promotes via Xrgb8888 alias (restoring "Pre-multiplied"); compressed rejects.
        let mut tier2_plane = dummy_plane(
            HashMap::from([(
                DrmFourcc::Xrgb8888,
                PlaneFormat {
                    format: known_format(DrmFourcc::Xrgb8888).unwrap().clone(),
                    modifiers: BTreeSet::from([Modifier::LINEAR, compressed_mod]),
                },
            )]),
            YuvPlaneProps::default(),
        );
        tier2_plane.pixel_blend_mode = super::super::PixelBlendModeProps {
            prop: Some(prop(20)),
            premultiplied: Some(1),
            none: None,
        };
        assert_eq!(
            plane_supports_overlay(
                &tier2_plane,
                &argb_linear,
                ColorRepresentation::default(),
                true
            ),
            Some((
                super::ResolvedScanoutFormat {
                    fourcc: DrmFourcc::Xrgb8888,
                    pixel_blend_mode: Some(1),
                },
                (None, None),
            ))
        );
        assert_eq!(
            plane_supports_overlay(
                &tier2_plane,
                &argb_compressed,
                ColorRepresentation::default(),
                true
            ),
            None
        );
    }
}
