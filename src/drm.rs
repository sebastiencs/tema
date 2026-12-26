use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    mem::ManuallyDrop,
    os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd},
    rc::Rc,
    time::{Duration, Instant},
};

use crate::{
    color::{ColorTransform, ColorTransformResult, ImageDescription, RenderIntent},
    cursor::{CursorImage, CursorImageContentKey, CursorSourceRef},
    dmabuf::DmaBuf,
    gbm::{BufferObject, GbmDevice, UseFlags},
    io_uring::{
        model::IoUringAction,
        ring::{PollCompleted, ReadWriteCompleted, RingId},
    },
    kms::{
        parse_event, AtomicCommitFlags, AtomicReq, BlobId, ClientCap, ColorCtm, ColorLut,
        ConnectorId, ConnectorState, CrtcId, DriverCap, DriverInfo, DrmEvent, DrmFourcc, EncoderId,
        FbCmd2Flags, FbId, FbParams, FormatModifierBlobHeader, FormatModifierEntry, GemHandle,
        KmsObject, Mode, ModeTypeFlags, PlaneId, PlaneType, PropId, PropertyInfo,
        PropertyValueType, ResourceHandles,
    },
    object::Object,
    region::{DamageRegion, RectI},
    render::{
        create_renderer, BlurRegion, BlurVisualStyle, BorderGradient, EffectColor, EffectElement,
        FrameElement, FramePhase, OutputFrameRecipe, RenderCompletion, RenderFrame, RenderTarget,
        Renderer, RendererCapabilities, RootSurfaceVisualState, RoundedRing, ShadowVisualStyle,
        ShmImage, Texture, TextureElement, TextureMask, TextureSource, WindowClip,
    },
    runner::{
        isolate_session_fault, Dispatcher, Model, ModelAction, ModelInstanceId, Phase, SessionFault,
    },
    scene::{ComposedEntry, CompositionTier, OutputCompositionView},
    state::{
        drm_mode_is_supported, BackendOutputRef, ColorTransformMatrix, DrmId, ObjectId,
        OutputBackend, OutputId, OutputMode, RootSurfaceClip, State, WorkspaceId,
    },
    sync::BufferReleaseToken,
    transform::{self, OutputPresentationTransform},
    visual_animation::{FrozenClosingBlur, RetainedClosingSnapshot, WorkspaceMotion},
    wayland_objects::{
        wl_buffer::CursorShmBuffer,
        wl_surface::{
            Role, StackEntry, SurfacePresentationFeedback, SurfaceRenderState, WlSurface,
        },
    },
    ENABLE_DAMAGE,
};

use crate::{
    clients::{ClientAction, ClientId, ClientManagerAction, Resolved},
    protocol_generated::{
        WlBufferId, WlCallbackId, WlSurfaceId, WpPresentationFeedbackId, XdgPopupId, XdgSurfaceId,
    },
    scheduler::{
        complete_frame_for_timeline, discard_frame_for_timeline, frame_clock::ClockDecision,
        output_scheduler_id, FrameCompletionOutcome, OutputScheduler, OutputSchedulerAction,
        PresentationSubsystem, RenderAttemptOutcome, RequestFrameReason,
    },
    seats::SeatId,
};

mod color_pipeline;
pub(crate) mod edid_cta;
mod kms_submit;
use kms_submit::*;
pub(crate) mod lease;
pub(crate) mod node;
mod output_pipeline;
mod overlay_alloc;
mod render_planner;

/// How a format is stored.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum FormatKind {
    Rgb8,
    Rgb10,
    Fp16,
    Yuv { planes: u8, sub_x: u8, sub_y: u8, bits: u8 },
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct Format {
    pub name: &'static str,
    pub drm: DrmFourcc,
    /// `wl_shm` format code. `None` is a dmabuf-only format.
    pub wayland_shm_id: Option<u32>,
    pub kind: FormatKind,
    pub has_alpha: bool,
    /// Bytes per pixel of a packed format, or of the luma plane for YUV.
    pub bpp: u32,
    pub external_only_guess: bool,
}

pub static ARGB8888: &Format = &Format {
    name: "argb8888",
    drm: DrmFourcc::Argb8888,
    wayland_shm_id: Some(crate::protocol_generated::wl_shm::Format::Argb8888 as u32),
    kind: FormatKind::Rgb8,
    has_alpha: true,
    bpp: 4,
    external_only_guess: false,
};

pub static XRGB8888: &Format = &Format {
    name: "xrgb8888",
    drm: DrmFourcc::Xrgb8888,
    wayland_shm_id: Some(crate::protocol_generated::wl_shm::Format::Xrgb8888 as u32),
    kind: FormatKind::Rgb8,
    has_alpha: false,
    bpp: 4,
    external_only_guess: false,
};

pub static ARGB2101010: &Format = &Format {
    name: "argb2101010",
    drm: DrmFourcc::Argb2101010,
    wayland_shm_id: Some(crate::protocol_generated::wl_shm::Format::Argb2101010 as u32),
    kind: FormatKind::Rgb10,
    has_alpha: true,
    bpp: 4,
    external_only_guess: false,
};

pub static XRGB2101010: &Format = &Format {
    name: "xrgb2101010",
    drm: DrmFourcc::Xrgb2101010,
    wayland_shm_id: Some(crate::protocol_generated::wl_shm::Format::Xrgb2101010 as u32),
    kind: FormatKind::Rgb10,
    has_alpha: false,
    bpp: 4,
    external_only_guess: false,
};

pub static ABGR2101010: &Format = &Format {
    name: "abgr2101010",
    drm: DrmFourcc::Abgr2101010,
    wayland_shm_id: Some(crate::protocol_generated::wl_shm::Format::Abgr2101010 as u32),
    kind: FormatKind::Rgb10,
    has_alpha: true,
    bpp: 4,
    external_only_guess: false,
};

pub static XBGR2101010: &Format = &Format {
    name: "xbgr2101010",
    drm: DrmFourcc::Xbgr2101010,
    wayland_shm_id: Some(crate::protocol_generated::wl_shm::Format::Xbgr2101010 as u32),
    kind: FormatKind::Rgb10,
    has_alpha: false,
    bpp: 4,
    external_only_guess: false,
};

pub static ABGR16161616F: &Format = &Format {
    name: "abgr16161616f",
    drm: DrmFourcc::Abgr16161616f,
    wayland_shm_id: Some(crate::protocol_generated::wl_shm::Format::Abgr16161616f as u32),
    kind: FormatKind::Fp16,
    has_alpha: true,
    bpp: 8,
    external_only_guess: false,
};

pub static NV12: &Format = &Format {
    name: "nv12",
    drm: DrmFourcc::Nv12,
    wayland_shm_id: None,
    kind: FormatKind::Yuv { planes: 2, sub_x: 2, sub_y: 2, bits: 8 },
    has_alpha: false,
    bpp: 1,
    external_only_guess: false,
};

pub static P010: &Format = &Format {
    name: "p010",
    drm: DrmFourcc::P010,
    wayland_shm_id: None,
    kind: FormatKind::Yuv { planes: 2, sub_x: 2, sub_y: 2, bits: 10 },
    has_alpha: false,
    bpp: 2,
    external_only_guess: false,
};

pub static XBGR16161616F: &Format = &Format {
    name: "xbgr16161616f",
    drm: DrmFourcc::Xbgr16161616f,
    wayland_shm_id: Some(crate::protocol_generated::wl_shm::Format::Xbgr16161616f as u32),
    kind: FormatKind::Fp16,
    has_alpha: false,
    bpp: 8,
    external_only_guess: false,
};

/// Formats a client may submit through `wl_shm` or linux-dmabuf.
pub static CLIENT_FORMATS: &[&Format] = &[
    ARGB8888,
    XRGB8888,
    ARGB2101010,
    XRGB2101010,
    ABGR2101010,
    XBGR2101010,
    ABGR16161616F,
    XBGR16161616F,
    NV12,
    P010,
];

/// Formats tema renders into or scans out. The 8-bit pair stays first. A 10-bit buffer is
/// allocated only when [`preferred_scanout_fourcc`] asks for one.
pub static OUTPUT_FORMATS: &[&Format] = &[ARGB8888, XRGB8888, XRGB2101010, XBGR2101010];

/// SHM formats screencopy and image-copy capture can fill. A 10-bit scanout is converted
/// to these 8-bit pixels on readback.
pub fn shm_capture_formats() -> impl Iterator<Item = &'static Format> {
    OUTPUT_FORMATS
        .iter()
        .copied()
        .filter(|format| format.kind == FormatKind::Rgb8 && format.wayland_shm_id.is_some())
}

/// `XRGB2101010` first, then `XBGR2101010`, when 10-bit scanout is requested and `available`.
/// Otherwise `XRGB8888`.
pub(crate) fn preferred_scanout_fourcc(
    ten_bit: bool,
    available: impl Fn(DrmFourcc) -> bool,
) -> DrmFourcc {
    if ten_bit {
        for fourcc in [DrmFourcc::Xrgb2101010, DrmFourcc::Xbgr2101010] {
            if available(fourcc) {
                return fourcc;
            }
        }
    }
    DrmFourcc::Xrgb8888
}

pub(crate) fn is_ten_bit_scanout_fourcc(fourcc: DrmFourcc) -> bool {
    output_format(fourcc).is_some_and(|format| format.kind == FormatKind::Rgb10)
}

/// Startup tries the preferred format with HDR metadata only when `fourcc` is >=10-bit.
/// A failed 10-bit HDR attempt retries the same 10-bit format without metadata, then `XRGB8888`
/// without metadata. An 8-bit format never attempts HDR.
pub(crate) fn scanout_attempts(fourcc: DrmFourcc, hdr: bool) -> Vec<(DrmFourcc, bool)> {
    let allow_hdr = hdr && is_ten_bit_scanout_fourcc(fourcc);
    let mut attempts = vec![(fourcc, allow_hdr)];
    if allow_hdr {
        attempts.push((fourcc, false));
    }
    if fourcc != DrmFourcc::Xrgb8888 {
        attempts.push((DrmFourcc::Xrgb8888, false));
    }
    attempts.dedup();
    attempts
}

pub fn client_format(fourcc: DrmFourcc) -> Option<&'static Format> {
    CLIENT_FORMATS
        .iter()
        .copied()
        .find(|format| format.drm == fourcc)
}

pub fn output_format(fourcc: DrmFourcc) -> Option<&'static Format> {
    OUTPUT_FORMATS
        .iter()
        .copied()
        .find(|format| format.drm == fourcc)
}

/// A format this compositor can name, whether a client submits it or tema allocates it.
pub fn known_format(fourcc: DrmFourcc) -> Option<&'static Format> {
    client_format(fourcc).or_else(|| output_format(fourcc))
}

/// Single-channel DRM formats used to import each plane of a YUV buffer as `TEXTURE_2D`.
///
/// NV12 is `R8` plus `GR88` (byte 0 is Cb). P010 is `R16` plus `GR1616` (low 16 bits are Cb).
pub fn yuv_plane_fourccs(format: &Format) -> Option<(DrmFourcc, DrmFourcc)> {
    match format.drm {
        DrmFourcc::Nv12 => Some((DrmFourcc::R8, DrmFourcc::Gr88)),
        DrmFourcc::P010 => Some((DrmFourcc::R16, DrmFourcc::Gr1616)),
        _ => None,
    }
}

/// Fourccs the renderer should ask the driver about: client formats plus output formats.
pub fn renderer_query_fourccs() -> Vec<DrmFourcc> {
    let mut fourccs = Vec::new();
    for format in CLIENT_FORMATS.iter().chain(OUTPUT_FORMATS.iter()) {
        if !fourccs.contains(&format.drm) {
            fourccs.push(format.drm);
        }
    }
    fourccs
}

#[cfg(test)]
mod format_table_tests {
    use crate::kms::DrmFourcc;

    use super::{
        client_format, is_ten_bit_scanout_fourcc, known_format, output_format,
        preferred_scanout_fourcc, renderer_query_fourccs, scanout_attempts, shm_capture_formats,
        FormatKind, ARGB2101010, ARGB8888, CLIENT_FORMATS, OUTPUT_FORMATS, XRGB8888,
    };

    #[test]
    fn output_formats_stay_8888_and_clients_gain_wide_formats() {
        let client: Vec<_> = CLIENT_FORMATS.iter().map(|format| format.drm).collect();
        let output: Vec<_> = OUTPUT_FORMATS.iter().map(|format| format.drm).collect();
        assert_eq!(
            client,
            vec![
                DrmFourcc::Argb8888,
                DrmFourcc::Xrgb8888,
                DrmFourcc::Argb2101010,
                DrmFourcc::Xrgb2101010,
                DrmFourcc::Abgr2101010,
                DrmFourcc::Xbgr2101010,
                DrmFourcc::Abgr16161616f,
                DrmFourcc::Xbgr16161616f,
                DrmFourcc::Nv12,
                DrmFourcc::P010,
            ]
        );
        assert_eq!(
            output,
            vec![
                DrmFourcc::Argb8888,
                DrmFourcc::Xrgb8888,
                DrmFourcc::Xrgb2101010,
                DrmFourcc::Xbgr2101010,
            ]
        );
        assert!(CLIENT_FORMATS
            .iter()
            .filter(|format| matches!(format.kind, FormatKind::Rgb8 | FormatKind::Rgb10))
            .all(|format| format.bpp == 4));
        assert!(CLIENT_FORMATS
            .iter()
            .filter(|format| format.kind == FormatKind::Fp16)
            .all(|format| format.bpp == 8 && !format.external_only_guess));
        assert!(OUTPUT_FORMATS
            .iter()
            .take(2)
            .all(|format| format.kind == FormatKind::Rgb8));
        assert!(OUTPUT_FORMATS.iter().skip(2).all(|format| {
            format.kind == FormatKind::Rgb10 && format.bpp == 4 && !format.has_alpha
        }));
        assert_eq!(
            shm_capture_formats()
                .map(|format| format.drm)
                .collect::<Vec<_>>(),
            vec![DrmFourcc::Argb8888, DrmFourcc::Xrgb8888]
        );
        assert_eq!(ARGB8888.wayland_shm_id, Some(0));
        assert_eq!(XRGB8888.wayland_shm_id, Some(1));
        assert_eq!(
            ARGB2101010.wayland_shm_id,
            Some(crate::protocol_generated::wl_shm::Format::Argb2101010 as u32)
        );
        assert!(ARGB8888.has_alpha);
        assert!(!XRGB8888.has_alpha);
        assert!(!ARGB8888.external_only_guess);
        for format in CLIENT_FORMATS
            .iter()
            .filter(|format| format.kind == FormatKind::Rgb10)
        {
            assert_eq!(format.has_alpha, format.name.starts_with('a'));
            assert!(!format.external_only_guess);
            let offered = matches!(format.drm, DrmFourcc::Xrgb2101010 | DrmFourcc::Xbgr2101010);
            assert_eq!(output_format(format.drm).is_some(), offered);
        }
        assert_eq!(preferred_scanout_fourcc(false, |_| true), DrmFourcc::Xrgb8888);
        assert_eq!(preferred_scanout_fourcc(true, |_| true), DrmFourcc::Xrgb2101010);
        assert_eq!(
            preferred_scanout_fourcc(true, |fourcc| fourcc == DrmFourcc::Xbgr2101010),
            DrmFourcc::Xbgr2101010
        );
        assert_eq!(preferred_scanout_fourcc(true, |_| false), DrmFourcc::Xrgb8888);
        assert_eq!(renderer_query_fourccs(), client);
    }

    #[test]
    fn advertised_dmabuf_formats_stay_inside_the_client_list() {
        let reported =
            [DrmFourcc::Xrgb8888, DrmFourcc::Nv12, DrmFourcc::Argb8888, DrmFourcc::Abgr8888];
        let advertised: Vec<_> = reported
            .into_iter()
            .filter_map(client_format)
            .map(|format| format.drm)
            .collect();
        assert_eq!(advertised, vec![DrmFourcc::Xrgb8888, DrmFourcc::Nv12, DrmFourcc::Argb8888]);
        assert!(output_format(DrmFourcc::Nv12).is_none());
        assert!(client_format(DrmFourcc::Nv12).is_some_and(|format| {
            !format.has_alpha && format.wayland_shm_id.is_none() && format.bpp == 1
        }));
        assert!(client_format(DrmFourcc::P010).is_some_and(|format| format.bpp == 2));
        assert_eq!(
            known_format(DrmFourcc::Argb8888).map(|format| format.drm),
            Some(DrmFourcc::Argb8888)
        );
    }

    #[test]
    fn hdr_scanout_falls_back_without_repeating_an_eight_bit_request() {
        assert_eq!(
            scanout_attempts(DrmFourcc::Xrgb2101010, true),
            vec![
                (DrmFourcc::Xrgb2101010, true),
                (DrmFourcc::Xrgb2101010, false),
                (DrmFourcc::Xrgb8888, false),
            ]
        );
        assert_eq!(
            scanout_attempts(DrmFourcc::Xbgr2101010, true),
            vec![
                (DrmFourcc::Xbgr2101010, true),
                (DrmFourcc::Xbgr2101010, false),
                (DrmFourcc::Xrgb8888, false),
            ]
        );
        assert_eq!(scanout_attempts(DrmFourcc::Xrgb8888, true), vec![(DrmFourcc::Xrgb8888, false)]);
        assert_eq!(
            scanout_attempts(DrmFourcc::Xrgb8888, false),
            vec![(DrmFourcc::Xrgb8888, false)]
        );
    }

    #[test]
    fn is_ten_bit_scanout_fourcc_accepts_only_rgb10_outputs() {
        assert!(is_ten_bit_scanout_fourcc(DrmFourcc::Xrgb2101010));
        assert!(is_ten_bit_scanout_fourcc(DrmFourcc::Xbgr2101010));
        assert!(!is_ten_bit_scanout_fourcc(DrmFourcc::Xrgb8888));
        assert!(!is_ten_bit_scanout_fourcc(DrmFourcc::Argb8888));
        assert!(!is_ten_bit_scanout_fourcc(DrmFourcc::Nv12));
    }

    #[test]
    fn shm_event_order_keeps_8888_first_and_every_entry_is_a_client_format() {
        let shm: Vec<_> = crate::wayland_objects::wl_shm::SHM_FORMATS
            .iter()
            .map(|format| format.drm)
            .collect();
        assert_eq!(
            shm,
            vec![
                DrmFourcc::Xrgb8888,
                DrmFourcc::Argb8888,
                DrmFourcc::Xrgb2101010,
                DrmFourcc::Argb2101010,
                DrmFourcc::Xbgr2101010,
                DrmFourcc::Abgr2101010,
                DrmFourcc::Xbgr16161616f,
                DrmFourcc::Abgr16161616f,
            ]
        );
        assert_eq!(crate::wayland_objects::wl_shm::SHM_FORMATS[0].wayland_shm_id, Some(1));
        assert_eq!(crate::wayland_objects::wl_shm::SHM_FORMATS[1].wayland_shm_id, Some(0));
        assert!(crate::wayland_objects::wl_shm::SHM_FORMATS
            .iter()
            .all(|format| client_format(format.drm).is_some()));
    }

    fn build_in_formats_blob(
        version: u32,
        formats: &[u32],
        modifiers: &[(u64, u32, u64)],
    ) -> Vec<u8> {
        let header_len = std::mem::size_of::<crate::kms::FormatModifierBlobHeader>();
        let formats_offset = header_len;
        let modifiers_offset = formats_offset + formats.len() * 4;
        let total_len = modifiers_offset
            + modifiers.len() * std::mem::size_of::<crate::kms::FormatModifierEntry>();
        let mut blob = Vec::with_capacity(total_len);
        for field in [
            version,
            0,
            formats.len() as u32,
            formats_offset as u32,
            modifiers.len() as u32,
            modifiers_offset as u32,
        ] {
            blob.extend_from_slice(&field.to_ne_bytes());
        }
        for &format in formats {
            blob.extend_from_slice(&format.to_ne_bytes());
        }
        for &(formats_mask, offset, modifier) in modifiers {
            blob.extend_from_slice(&formats_mask.to_ne_bytes());
            blob.extend_from_slice(&offset.to_ne_bytes());
            blob.extend_from_slice(&0u32.to_ne_bytes());
            blob.extend_from_slice(&modifier.to_ne_bytes());
        }
        blob
    }

    #[test]
    fn parse_in_formats_blob_handles_unknown_fourcc_and_preserves_indices() {
        let blob =
            build_in_formats_blob(1, &[0xdead_beef, DrmFourcc::Xrgb8888 as u32], &[(0b11, 0, 42)]);
        let parsed = super::parse_in_formats_blob(&blob).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].format, DrmFourcc::Xrgb8888);
        assert_eq!(parsed[0].modifiers, [super::Modifier(42)].into_iter().collect());
    }

    #[test]
    fn parse_in_formats_blob_handles_bit_63_without_overflow_or_loop() {
        let mut formats = vec![DrmFourcc::Argb8888 as u32; 63];
        formats.push(DrmFourcc::Xrgb8888 as u32);
        let blob = build_in_formats_blob(1, &formats, &[(1u64 << 63, 0, 99)]);
        let parsed = super::parse_in_formats_blob(&blob).unwrap();
        assert_eq!(parsed.len(), 64);
        assert!(parsed[..63].iter().all(|f| f.modifiers.is_empty()));
        assert_eq!(parsed[63].format, DrmFourcc::Xrgb8888);
        assert_eq!(parsed[63].modifiers, [super::Modifier(99)].into_iter().collect());
    }

    #[test]
    fn parse_in_formats_blob_rejects_bad_version_and_out_of_bounds_offset() {
        let bad_version = build_in_formats_blob(2, &[DrmFourcc::Xrgb8888 as u32], &[]);
        assert_eq!(
            super::parse_in_formats_blob(&bad_version)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidData
        );

        let mut bad_formats_offset = build_in_formats_blob(1, &[DrmFourcc::Xrgb8888 as u32], &[]);
        bad_formats_offset[12..16].copy_from_slice(&u32::MAX.to_ne_bytes());
        assert_eq!(
            super::parse_in_formats_blob(&bad_formats_offset)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidData
        );

        let mut bad_modifiers_offset =
            build_in_formats_blob(1, &[DrmFourcc::Xrgb8888 as u32], &[(1, 0, 0)]);
        bad_modifiers_offset[20..24].copy_from_slice(&u32::MAX.to_ne_bytes());
        assert_eq!(
            super::parse_in_formats_blob(&bad_modifiers_offset)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidData
        );

        let mut overflow_count = build_in_formats_blob(1, &[DrmFourcc::Xrgb8888 as u32], &[]);
        overflow_count[8..12].copy_from_slice(&u32::MAX.to_ne_bytes());
        assert_eq!(
            super::parse_in_formats_blob(&overflow_count)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidData
        );

        let out_of_range_slot = build_in_formats_blob(
            1,
            &[DrmFourcc::Xrgb8888 as u32],
            &[(0b1, 100, 77), (1u64 << 63, u32::MAX, 88)],
        );
        let parsed = super::parse_in_formats_blob(&out_of_range_slot).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].format, DrmFourcc::Xrgb8888);
        assert!(parsed[0].modifiers.is_empty());
    }
}

fn probe_syncobj_eventfd_support(drm: &DrmFd) -> bool {
    let Ok(handle) = drm.kms().create_syncobj(false) else {
        return false;
    };
    let raw = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    if raw < 0 {
        let _ = drm.kms().destroy_syncobj(handle);
        return false;
    }
    let eventfd = unsafe { OwnedFd::from_raw_fd(raw) };
    let result = drm.kms().syncobj_eventfd(handle, 0, eventfd.as_fd(), 0);
    let _ = drm.kms().destroy_syncobj(handle);
    result.is_ok()
}

#[derive(Debug)]
struct DrmFrameBuffer {
    drm: DrmFd,
    handle: FbId,
}

impl DrmFrameBuffer {
    fn id(&self) -> FbId {
        self.handle
    }
}

impl Drop for DrmFrameBuffer {
    fn drop(&mut self) {
        if let Err(err) = self.drm.kms().destroy_framebuffer(self.handle) {
            log::error!("Could not destroy DRM framebuffer {:?}: {:?}", self.handle, err);
        }
    }
}

#[derive(Debug)]
pub struct DrmResources {
    planes: BTreeMap<PlaneId, Plane>,
    crtcs: BTreeMap<CrtcId, Crtc>,
    encoders: BTreeMap<EncoderId, Encoder>,
    connectors: BTreeMap<ConnectorId, Connector>,
    cursor_height: u64,
    cursor_width: u64,
    resources: ResourceHandles,
}

#[derive(Debug)]
pub struct Drm {
    fd: DrmFd,
    device: udev::Device,
    resources: DrmResources,
    pub outputs: BTreeMap<u32, DrmOutput>,
    /// 1x1 textures of single-pixel buffers. Declared before `renderer` so the
    /// textures drop first, while `Drm::drop` keeps the context current.
    single_pixel_textures: crate::render::single_pixel::SinglePixelTextures,
    /// Named-cursor textures of all seats, by (seat id, output scale in 1/120).
    /// The scale is in the key so two outputs of one GPU with different scales
    /// do not re-upload every frame.
    seat_cursor_textures:
        BTreeMap<(u32, u32), (crate::cursor::CursorImageContentKey, Rc<dyn Texture>)>,
    /// Client capture dma-bufs imported as render targets. Dropped before `renderer`.
    capture_targets: crate::capture_dmabuf::CaptureTargetCache,
    /// Cached client dma-buf KMS framebuffers for direct scanout.
    scanout_fb_cache: ScanoutFbCache,
    renderer: Box<dyn Renderer>,
    gbm: GbmDevice,
    driver: Driver,
    supports_syncobj_timeline: bool,
    supports_syncobj_eventfd: bool,
    supports_async_flip: bool,
    /// Bumped on each in-place restore. Flip events armed earlier are ignored.
    event_generation: u64,
    /// A modeset may have changed the primary plane's scanout formats.
    scanout_feedback_dirty: bool,
    /// The GPU renderer reported unrecoverable device loss.
    device_lost: bool,
    /// Set when `reset_outputs_for_vt_switch` clears CRTC state before `Seat.SwitchTo`
    /// and cleared on `PauseDevice`, `SwitchTo` error, or in-place restore. Prevents
    /// new KMS frame commits during the `SwitchTo` → `PauseDevice` window.
    vt_switch_pending: bool,
    leases: lease::DrmLeaseManager,
}

impl Drop for Drm {
    fn drop(&mut self) {
        self.revoke_all_leases();
        // Output buffers drop while the renderer and GBM device are still alive:
        // GPU target, then DRM framebuffer, then GBM BO. Field order then drops
        // the renderer before `gbm`, so EGL terminates before the render-node
        // GBM device and its file description. `fd` remains the only KMS
        // descriptor and is not the allocator descriptor.
        log::info!(
            "dropping DRM backend after the primary session device; allocator {} closes after the renderer",
            self.gbm.describe_node()
        );
        let owned_blobs: Vec<u64> = self
            .outputs
            .values()
            .flat_map(|output| {
                [
                    output.held_hdr_blob.map(|b| b.id),
                    output.color_state.gamma_blob_id,
                    output.color_state.ctm_blob_id,
                    output.in_use.crtc.owned_mode_blob_id,
                    output
                        .pending_modeset
                        .and_then(|pending| pending.crtc)
                        .map(|crtc| crtc.mode_blob_id),
                    output.staged_mode.as_ref().map(|mode| mode.mode_blob_id),
                    output.tested_mode.as_ref().map(|mode| mode.mode_blob_id),
                ]
                .into_iter()
                .flatten()
            })
            .collect();
        for blob_id in owned_blobs {
            self.fd.destroy_blob_u64(blob_id);
        }
        self.renderer.make_current();
        self.capture_targets.clear_blocking();
        self.outputs.clear();
        self.scanout_fb_cache.clear();
    }
}

#[derive(Debug)]
pub struct DrmOutput {
    pub in_use: ConnectorInUse,
    color_state: OutputColorState,
    presentation_transform: OutputPresentationTransform,
    render_sync_mode: RenderSyncMode,
    pipeline: output_pipeline::OutputPipeline,
    cursor_slots: [Option<CachedCursorPlaneSlot>; 2],
    cursor_plane_supported: bool,
    cursor_plane_state: CursorPlaneState,
    cursor_animation_delay_msec: Option<u32>,
    allow_in_fence_fd: bool,
    allow_fb_damage_clips: bool,
    /// Mode this compositor intends to program. Independent of the kernel MODE_ID blob.
    configured_mode: OutputMode,
    /// DRM mode this output programs (startup: the connector's preferred mode).
    drm_mode: Mode,
    /// Mode most recently committed to KMS (rollback target if a staged modeset fails).
    committed_configured_mode: OutputMode,
    /// DRM mode most recently committed to KMS.
    committed_drm_mode: Mode,
    /// Mode change waiting for the next frame start (or restore) to install it.
    staged_mode: Option<PreparedOutputMode>,
    /// Last mode a `test` prepared; reused by a later test or apply of the same mode.
    tested_mode: Option<PreparedOutputMode>,
    /// Last rejected `(mode, fourcc, (fb_w, fb_h))` `TEST_ONLY` probe for `hw-kms`
    /// supersampling, cleared when mode/fourcc/target changes or a probe succeeds.
    hw_kms_rejected_probe: Option<(Mode, DrmFourcc, (u32, u32))>,
    /// Render dimensions (`2x` logical) when `gpu-2pass` supersampling is active on a
    /// CRTC-sized scanout buffer; `None` for native or `hw-kms` scanout.
    gpu_supersample_size: Option<(i32, i32)>,
    /// Previous live mode preserved across re-staging until its replacement modeset commits or rolls back.
    retired_mode: Option<RetiredOutputMode>,
    /// Previous mode's scanout buffers kept alive while a `NONBLOCK` modeset flip is in flight.
    retiring_mode_buffers: Option<[RenderBuffer; 2]>,
    /// Plane state the next composited commit still has to apply. Startup records
    /// geometry here after a TEST_ONLY check; the first rendered frame commits it.
    pending_modeset: Option<PendingModeset>,
    /// Unset until a real commit succeeds. Startup only TEST_ONLY-commits geometry.
    committed_primary_geometry: Option<PrimaryPlaneGeometry>,
    /// Whether the currently committed primary plane uses a non-bypass `COLOR_PIPELINE`.
    committed_primary_color_pipeline: bool,
    /// `None` until a commit records it. `Some(Hidden)` is a committed cursor plane.
    committed_cursor: Option<RecordedCursor>,
    committed_vrr_enabled: Option<bool>,
    /// Render buffer or client buffer. Logged when it changes; not an async gate.
    committed_fb_kind: Option<CommittedFramebufferKind>,
    committed_overlay_planes: Vec<PlaneId>,
    last_overlay_surface_keys: Vec<SurfaceKey>,
    async_flip_rejections: u64,
    scanout_backoff: ScanoutRejectionBackoff,
    /// Programmed with the modeset when the scanout buffer is 10-bit.
    scanout_max_bpc: Option<ScanoutMaxBpc>,
    /// `max bpc` most recently committed to KMS (rollback target if a staged modeset fails).
    committed_scanout_max_bpc: Option<ScanoutMaxBpc>,
    /// PQ infoframe the output should be showing. `None` is SDR and sends no infoframe.
    desired_hdr: Option<[u8; 32]>,
    /// Last value a real commit applied. `None` means the properties have not been touched.
    programmed_hdr: Option<ProgrammedHdr>,
    /// Blob id and payload held for the last committed HDR infoframe. Reused only while bytes match.
    held_hdr_blob: Option<HeldHdrBlob>,
    /// KMS rejected HDR at startup or runtime, so a later refresh must not turn it back on until cleared.
    hdr_kms_rejected: bool,
    /// `content type` value the output should show. "No Data" by default.
    desired_content_type: u64,
    /// Last value a successful commit wrote. `None` means not written since this output
    /// was created or restored after a VT switch.
    programmed_content_type: Option<u64>,
    /// The driver refused `content type` (EINVAL that a retry without it fixed).
    content_type_rejected: bool,
    /// When a successful commit last wrote `content type` (rate limit).
    last_content_type_write: Option<Instant>,
    /// What KMS has: `false` after `power_off_output`, `true` again once a full
    /// CRTC restore is armed (KMS itself stays ACTIVE=0 until that first frame).
    crtc_powered: bool,
    /// A client disabled this output (wlr-output-management): the CRTC is fully off and
    /// VT resume leaves it alone.
    layout_disabled: bool,
    /// The connector was unplugged: the CRTC is off and `drop_unplugged_output` removes
    /// this entry once the output's models have stopped.
    unplugged: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HeldHdrBlob {
    id: u64,
    bytes: [u8; 32],
}

fn reusable_hdr_blob_id(held: Option<HeldHdrBlob>, desired: [u8; 32]) -> Option<u64> {
    held.and_then(|blob| (blob.bytes == desired).then_some(blob.id))
}

/// HDR KMS state after a successful commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProgrammedHdr {
    /// Colorspace `Default` and metadata blob 0. Not an SDR infoframe.
    Off,
    On([u8; 32]),
}

/// `None` when the connector already matches the desired HDR state.
/// When `programmed` is `None` (startup or post-VT-restore), `desired == None` returns
/// `Some(ProgrammedHdr::Off)` so SDR outputs normalize `Colorspace=Default` and `HDR_OUTPUT_METADATA=0`.
fn hdr_property_update(
    programmed: Option<ProgrammedHdr>,
    desired: Option<[u8; 32]>,
) -> Option<ProgrammedHdr> {
    match (programmed, desired) {
        (Some(ProgrammedHdr::Off), None) => None,
        (Some(ProgrammedHdr::On(current)), Some(wanted)) if current == wanted => None,
        (_, Some(wanted)) => Some(ProgrammedHdr::On(wanted)),
        (_, None) => Some(ProgrammedHdr::Off),
    }
}

/// `DRM_MODE_CONTENT_TYPE_NO_DATA`, the kernel default of the connector `content type`.
const DRM_CONTENT_TYPE_NO_DATA: u64 = 0;

/// Value to write to the connector `content type`, or `None` to leave it alone: a
/// connector never programmed that wants "No Data", or one already showing the value.
fn content_type_property_update(programmed: Option<u64>, desired: u64) -> Option<u64> {
    match programmed {
        None if desired == DRM_CONTENT_TYPE_NO_DATA => None,
        Some(current) if current == desired => None,
        _ => Some(desired),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HdrSetOutcome {
    /// Queued HDR state did not change.
    Unchanged,
    /// Queued HDR state changed (and any needed 10-bit scanout reallocation passed TEST_ONLY and was staged).
    Accepted,
    /// Transient permission failure (`EACCES`/`EPERM`, e.g. VT paused): stay SDR for now without
    /// latching `hdr_kms_rejected` so VT resume can re-probe cleanly.
    Deferred,
    /// HDR could not be enabled (no >=10-bit format, missing connector HDR props, allocation failed, or TEST_ONLY rejected).
    /// `hdr_kms_rejected` is now latched true and `desired_hdr` is `None`.
    Rejected,
}

#[derive(Debug)]
enum PrepareModeError {
    PermissionDenied(String),
    Other(String),
}

impl PrepareModeError {
    fn from_io(context: impl std::fmt::Display, error: std::io::Error) -> Self {
        let message = format!("{context}: {error}");
        if matches!(error.raw_os_error(), Some(libc::EACCES | libc::EPERM)) {
            Self::PermissionDenied(message)
        } else {
            Self::Other(message)
        }
    }

    fn into_string(self) -> String {
        match self {
            Self::PermissionDenied(msg) | Self::Other(msg) => msg,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RenderCommitAttempt {
    damage_clips: bool,
    in_fence: bool,
    content_type: bool,
    hdr: bool,
}

#[derive(Default, Debug, Clone, Copy)]
struct OptionalColorEinval {
    /// `(damage_clips, in_fence)` pairs where EINVAL occurred for each `(content_type, hdr)` combo.
    ct_with_hdr: Option<(bool, bool)>,
    ct_without_hdr: Option<(bool, bool)>,
    hdr_with_ct: Option<(bool, bool)>,
    hdr_without_ct: Option<(bool, bool)>,
}

impl OptionalColorEinval {
    fn record(
        &mut self,
        attempt: RenderCommitAttempt,
        content_type_written: bool,
        hdr_written: bool,
    ) {
        let plane = (attempt.damage_clips, attempt.in_fence);
        if content_type_written {
            if hdr_written {
                self.ct_with_hdr = Some(plane);
            } else {
                self.ct_without_hdr = Some(plane);
            }
        }
        if hdr_written {
            if content_type_written {
                self.hdr_with_ct = Some(plane);
            } else {
                self.hdr_without_ct = Some(plane);
            }
        }
    }

    fn content_type_rejected(self, attempt: RenderCommitAttempt) -> bool {
        if attempt.content_type {
            return false;
        }
        let plane = (attempt.damage_clips, attempt.in_fence);
        if attempt.hdr {
            self.ct_with_hdr == Some(plane)
        } else {
            self.ct_without_hdr == Some(plane)
        }
    }

    fn hdr_rejected(self, attempt: RenderCommitAttempt) -> bool {
        if attempt.hdr {
            return false;
        }
        let plane = (attempt.damage_clips, attempt.in_fence);
        if attempt.content_type {
            self.hdr_with_ct == Some(plane)
        } else {
            self.hdr_without_ct == Some(plane)
        }
    }
}

/// Commit attempts of a render-buffer frame, isolating `content type` and HDR
/// properties before dropping optional plane options (`FB_DAMAGE_CLIPS`, `IN_FENCE_FD`).
fn render_commit_attempts(
    want_damage_clips: bool,
    want_in_fence: bool,
    writes_content_type: bool,
    writes_hdr: bool,
) -> Vec<RenderCommitAttempt> {
    optional_plane_attempts(want_damage_clips, want_in_fence)
        .into_iter()
        .flat_map(|(damage_clips, in_fence)| {
            let combos: Vec<(bool, bool)> = match (writes_content_type, writes_hdr) {
                (false, false) => vec![(false, false)],
                (true, false) => vec![(true, false), (false, false)],
                (false, true) => vec![(false, true), (false, false)],
                (true, true) => vec![(true, true), (false, true), (true, false), (false, false)],
            };
            combos
                .into_iter()
                .map(move |(content_type, hdr)| RenderCommitAttempt {
                    damage_clips,
                    in_fence,
                    content_type,
                    hdr,
                })
        })
        .collect()
}

/// A landed EINVAL retry counts as a `content type` rejection only on a non-async
/// commit: async commits never write `content type`.
fn einval_counts_as_content_type_rejection(
    content_type_landed: bool,
    flags: AtomicCommitFlags,
) -> bool {
    content_type_landed && !flags.contains(AtomicCommitFlags::PAGE_FLIP_ASYNC)
}

/// Minimum time between two writes of `content type` on one output. Each write is a
/// modeset-capable commit.
const CONTENT_TYPE_WRITE_INTERVAL: Duration = Duration::from_secs(1);

/// When a pending `content type` write may happen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ContentTypeWrite {
    /// Nothing to write.
    Idle,
    /// Write on this frame's commit.
    Now,
    /// Rate-limited: write at this time.
    At(Instant),
}

fn content_type_write_plan(
    update: Option<u64>,
    last_write: Option<Instant>,
    now: Instant,
) -> ContentTypeWrite {
    if update.is_none() {
        return ContentTypeWrite::Idle;
    }
    match last_write.map(|at| at + CONTENT_TYPE_WRITE_INTERVAL) {
        Some(ready) if ready > now => ContentTypeWrite::At(ready),
        _ => ContentTypeWrite::Now,
    }
}

#[derive(Clone, Copy, Debug)]
struct ScanoutMaxBpc {
    connector: ConnectorId,
    property: PropId,
    bits: u64,
}

#[derive(Debug, Default)]
pub(crate) struct ReprobeOutcome {
    pub unplugged_crtcs: Vec<u32>,
    pub retrain_crtcs: Vec<u32>,
}

/// A tested mode change: buffers at the new size and its MODE_ID blob.
#[derive(Debug)]
pub(crate) struct PreparedOutputMode {
    drm_mode: Mode,
    configured_mode: OutputMode,
    buffers: [RenderBuffer; 2],
    mode_blob_id: u64,
    geometry: PrimaryPlaneGeometry,
    scanout_max_bpc: Option<ScanoutMaxBpc>,
}

#[derive(Debug)]
struct RetiredOutputMode {
    buffers: [RenderBuffer; 2],
    displayed_buffer_index: usize,
    drm_mode: Mode,
    configured_mode: OutputMode,
    geometry: Option<PrimaryPlaneGeometry>,
    scanout_max_bpc: Option<ScanoutMaxBpc>,
}

fn same_drm_mode(a: &Mode, b: &Mode) -> bool {
    a.size() == b.size()
        && a.clock() == b.clock()
        && a.hsync() == b.hsync()
        && a.vsync() == b.vsync()
        && a.hskew() == b.hskew()
        && a.vscan() == b.vscan()
        && a.flags() == b.flags()
}

/// Properties that still have to be applied on the next composited commit.
#[derive(Clone, Copy, Debug)]
struct PendingModeset {
    geometry: PrimaryPlaneGeometry,
    /// Set after a VT restore, and at startup on a CRTC that is not already lit for the
    /// connector. Otherwise startup leaves this empty and only programs the plane.
    crtc: Option<PendingCrtc>,
}

#[derive(Clone, Copy, Debug)]
struct PendingCrtc {
    mode_blob_id: u64,
}

#[derive(Clone, Debug, Default)]
struct CrtcColorProperties {
    gamma_lut: Option<PropId>,
    gamma_lut_size: u32,
    degamma_lut: Option<PropId>,
    ctm: Option<PropId>,
}

#[derive(Debug)]
struct PropertyBlobGuard {
    fd: DrmFd,
    id: Option<u64>,
}

impl PropertyBlobGuard {
    fn new(fd: DrmFd, id: u64) -> Self {
        Self { fd, id: Some(id) }
    }

    fn id(&self) -> Option<u64> {
        self.id
    }

    fn disarm(&mut self) -> Option<u64> {
        self.id.take()
    }
}

impl Drop for PropertyBlobGuard {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            self.fd.destroy_blob_u64(id);
        }
    }
}

#[derive(Debug, Default)]
struct OutputColorState {
    gamma_lut: Option<Vec<u16>>,
    ctm: Option<ColorTransformMatrix>,
    gamma_dirty: bool,
    degamma_dirty: bool,
    ctm_dirty: bool,
    gamma_blob_id: Option<u64>,
    ctm_blob_id: Option<u64>,
}

impl OutputColorState {
    fn arm_for_crtc_properties(&mut self, props: &CrtcColorProperties) {
        if props.gamma_lut.is_some() {
            self.gamma_dirty = true;
        }
        if props.degamma_lut.is_some() {
            self.degamma_dirty = true;
        }
        if props.ctm.is_some() {
            self.ctm_dirty = true;
        }
    }

    fn apply_committed_color_blobs(
        &mut self,
        new_gamma_blob: Option<u64>,
        new_ctm_blob: Option<u64>,
        degamma_applied: bool,
    ) -> (Option<u64>, Option<u64>) {
        let old_gamma = if self.gamma_dirty || new_gamma_blob.is_some() {
            self.gamma_dirty = false;
            std::mem::replace(&mut self.gamma_blob_id, new_gamma_blob)
        } else {
            None
        };
        if degamma_applied {
            self.degamma_dirty = false;
        }
        let old_ctm = if self.ctm_dirty || new_ctm_blob.is_some() {
            self.ctm_dirty = false;
            std::mem::replace(&mut self.ctm_blob_id, new_ctm_blob)
        } else {
            None
        };
        (old_gamma, old_ctm)
    }
}

#[derive(Debug, Default)]
struct PendingColorBlobs {
    gamma_blob: Option<PropertyBlobGuard>,
    ctm_blob: Option<PropertyBlobGuard>,
    degamma_applied: bool,
    /// Created for this commit. Destroyed automatically on drop if the commit fails.
    new_hdr_blob: Option<PropertyBlobGuard>,
    hdr_applied: Option<ProgrammedHdr>,
    /// The `content type` value this commit writes, if any.
    content_type_applied: Option<u64>,
}

fn rearm_output_color_and_vrr_for_restore(
    programmed_content_type: &mut Option<u64>,
    programmed_hdr: &mut Option<ProgrammedHdr>,
    committed_vrr_enabled: &mut Option<bool>,
    color_state: &mut OutputColorState,
    color_props: &CrtcColorProperties,
) {
    *programmed_content_type = None;
    *programmed_hdr = None;
    *committed_vrr_enabled = None;
    color_state.arm_for_crtc_properties(color_props);
}

type SurfaceKey = Resolved<WlSurfaceId>;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
enum SceneItemKey {
    Surface(SurfaceKey),
    Cursor,
    /// A cursor of a seat other than seat0: the seat id's `as_u32()` and the
    /// item's index among that seat's cursor items.
    SeatCursor(u32, u32),
    ClosingSnapshot(u64),
    LockBlank,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SceneItemContentKey {
    Buffer(Resolved<WlBufferId>),
    NamedCursor(CursorImageContentKey),
    ClosingSnapshot { id: u64, alpha: u8 },
    LockBlank { red: bool },
}

#[derive(Clone, Debug)]
struct SceneItemState {
    key: SceneItemKey,
    surface_key: Option<SurfaceKey>,
    content_key: SceneItemContentKey,
    bounds: RectI,
    tex_transform: transform::Mat3,
    alpha: u8,
    /// Raw `wp_alpha_modifier_surface_v1` factor. `u32::MAX` is 1.0.
    alpha_multiplier: u32,
    mask: SceneItemMask,
    /// Client image-description id. Output description changes already damage
    /// the whole output, so the destination id is not part of this key.
    /// Zero means the item is not a client surface.
    color_description_id: u64,
    render_intent: RenderIntent,
    representation: crate::color::ColorRepresentation,
    anr_dim: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SceneItemMask {
    None,
    RoundedClip { clip: RootSurfaceClip },
    RoundedClipUnderBorder { clip: RootSurfaceClip },
    CornerRoundedClip { clip: RootSurfaceClip },
    FrameRing { ring: RoundedRing },
}

#[derive(Debug)]
struct SceneItem {
    state: SceneItemState,
    mask: SceneItemMask,
    texture: Rc<dyn Texture>,
    damage: DamageRegion,
    sample_damage_padding: i32,
    state_has_alpha: bool,
    alpha: u8,
    /// Raw `wp_alpha_modifier_surface_v1` factor. `u32::MAX` is 1.0.
    alpha_multiplier: u32,
    opaque_region: DamageRegion,
    opaque: bool,
    sync: crate::sync::SurfaceSyncState,
    scanout_buffer: Option<Rc<crate::buffer_content::BufferContent>>,
    overlay_buffer: Option<Rc<crate::buffer_content::BufferContent>>,
    /// `None` keeps the identity shader, including an untagged surface on the
    /// default output. `Some` is the surface-to-output color transform.
    color: Option<Rc<ColorTransform>>,
    /// Geometric direct-scanout match. The buffer format may still be wrong.
    scanout_candidate: bool,
    pub(crate) content_revision: u64,
    presentation_feedbacks: Vec<SurfacePresentationFeedback>,
    release_token: Option<BufferReleaseToken>,
}

#[derive(Debug)]
struct ExternalScanoutFb {
    framebuffer: Rc<DrmFrameBuffer>,
    release_token: Option<BufferReleaseToken>,
}

#[cfg(test)]
impl ExternalScanoutFb {
    fn test_dummy(release_token: Option<BufferReleaseToken>) -> Self {
        let (read_fd, _write_fd) = nix::unistd::pipe().expect("pipe");
        let drm = DrmFd::from_owned(read_fd);
        let handle = FbId::new(1).expect("non-zero");
        Self {
            framebuffer: Rc::new(DrmFrameBuffer { drm, handle }),
            release_token,
        }
    }
}

/// Sole fullscreen candidate selected by the render planner before lazy KMS FB lookup.
#[derive(Debug)]
struct PendingDirectScanout {
    bounds: RectI,
    sync: crate::sync::SurfaceSyncState,
    buffer: Rc<crate::buffer_content::BufferContent>,
    release_token: Option<BufferReleaseToken>,
    color: Option<ColorTransform>,
}

#[derive(Debug)]
struct DirectScanoutCandidate {
    bounds: RectI,
    sync: crate::sync::SurfaceSyncState,
    framebuffer: Rc<DrmFrameBuffer>,
    release_token: Option<BufferReleaseToken>,
    color_pipeline: Option<color_pipeline::PlannedColorPipeline>,
}

/// Cursor scanout buffer. Drop deletes the GPU target, then the DRM framebuffer,
/// then the GBM BO, matching [`RenderBuffer`].
#[derive(Debug)]
struct CursorPlaneBuffer {
    target: Box<dyn RenderTarget>,
    framebuffer: DrmFrameBuffer,
    bo: crate::gbm::BufferObject,
}

#[derive(Debug)]
struct CursorPlaneCandidate {
    x: i32,
    y: i32,
    hotspot_x: i32,
    hotspot_y: i32,
    slot: usize,
    /// Render completion for this slot. It stays alive until the atomic commit
    /// returns, including optional-property retries.
    completion: RenderCompletion,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CursorPlaneContentKey {
    Named(CursorImageContentKey),
    Surface(CursorSurfaceContentKey),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct CursorSurfaceContentKey {
    surface: Resolved<WlSurfaceId>,
    buffer: Resolved<WlBufferId>,
    content_revision: u64,
    width: i32,
    height: i32,
    scale_v120: u32,
}

#[derive(Clone, Debug)]
enum CursorPlaneUploadSource {
    Named { image: CursorImage },
    SurfaceShm { buffer: CursorShmBuffer },
}

#[derive(Clone, Debug)]
struct CursorPlaneRequest {
    /// Image top-left and size in global logical pixels.
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    hotspot_x: i32,
    hotspot_y: i32,
    /// Plane position in output-local physical pixels, and the image size drawn into the plane.
    plane_x: i32,
    plane_y: i32,
    pixel_width: i32,
    pixel_height: i32,
    pixel_hotspot_x: i32,
    pixel_hotspot_y: i32,
    content_key: CursorPlaneContentKey,
    upload: CursorPlaneUploadSource,
    next_frame_in_msec: Option<u32>,
}

#[derive(Debug)]
struct CachedCursorPlaneSlot {
    content_key: Option<CursorPlaneContentKey>,
    buffer: CursorPlaneBuffer,
}

fn find_cursor_slot_index_for_key(
    slot_keys: [Option<CursorPlaneContentKey>; 2],
    key: CursorPlaneContentKey,
) -> Option<usize> {
    slot_keys
        .into_iter()
        .enumerate()
        .find_map(|(index, slot_key)| (slot_key == Some(key)).then_some(index))
}

fn select_cursor_upload_slot(
    displayed_slot: Option<usize>,
    available_slots: [bool; 2],
) -> Option<usize> {
    available_slots
        .into_iter()
        .enumerate()
        .find_map(|(index, available)| {
            (available && Some(index) != displayed_slot).then_some(index)
        })
        .or_else(|| {
            available_slots
                .into_iter()
                .enumerate()
                .find_map(|(index, available)| available.then_some(index))
        })
}

fn cursor_plane_commit_dimensions(fixed_cursor_size: (u32, u32)) -> (u64, u64, u64, u64) {
    let (width, height) = fixed_cursor_size;
    (width as u64, height as u64, (width as u64) << 16, (height as u64) << 16)
}

fn parse_plane_size_hints(blob: &[u8]) -> Vec<(u32, u32)> {
    blob.chunks_exact(4)
        .filter_map(|chunk| {
            let w = u32::from(u16::from_ne_bytes([chunk[0], chunk[1]]));
            let h = u32::from(u16::from_ne_bytes([chunk[2], chunk[3]]));
            (w > 0 && h > 0).then_some((w, h))
        })
        .collect()
}

/// Pick a cursor plane size from `SIZE_HINTS`, respecting `min_size` and preserving HiDPI
/// cursor headroom up to `driver_fallback` (e.g. 256×256 on AMD/Intel) when hinted.
///
/// Rules:
/// 1. Filter hints to `w >= min_size && h >= min_size`.
/// 2. If none qualify, fall back to `(driver_fallback.0.max(min_size), driver_fallback.1.max(min_size))`.
/// 3. Among qualifying hints, prefer the largest hint that fits within `driver_fallback`
///    (key `(u64::from(w) * u64::from(h), w, h)`), else the smallest qualifying hint by
///    `(u64::from(w) * u64::from(h), w, h)`.
fn select_cursor_plane_size(
    size_hints: &[(u32, u32)],
    driver_fallback: (u32, u32),
    min_size: u32,
) -> (u32, u32) {
    let area = |&(w, h): &(u32, u32)| (u64::from(w) * u64::from(h), w, h);
    let qualifying: Vec<(u32, u32)> = size_hints
        .iter()
        .copied()
        .filter(|&(w, h)| w >= min_size && h >= min_size)
        .collect();
    if qualifying.is_empty() {
        return (driver_fallback.0.max(min_size), driver_fallback.1.max(min_size));
    }
    if let Some(best_fit) = qualifying
        .iter()
        .copied()
        .filter(|&(w, h)| w <= driver_fallback.0 && h <= driver_fallback.1)
        .max_by_key(area)
    {
        return best_fit;
    }
    qualifying
        .into_iter()
        .min_by_key(area)
        .expect("qualifying hints is non-empty")
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CursorBufferAllocation {
    /// `gbm_bo_create_with_modifiers2([LINEAR], flags)` on the allocator fd.
    ExplicitLinear { flags: UseFlags },
    /// Plain `gbm_bo_create` with scanout, rendering, and linear usage.
    PlainLinear,
}

fn cursor_modifiers_contain(modifiers: &BTreeSet<Modifier>, expected: Modifier) -> bool {
    modifiers
        .iter()
        .any(|modifier| normalize_cursor_modifier(*modifier) == normalize_cursor_modifier(expected))
}

fn render_modifiers_contain(modifiers: &[u64], expected: Modifier) -> bool {
    modifiers.iter().any(|modifier| {
        normalize_cursor_modifier(Modifier(*modifier)) == normalize_cursor_modifier(expected)
    })
}

fn argb8888_render_modifiers(capabilities: &RendererCapabilities) -> &[u64] {
    capabilities
        .render_formats
        .iter()
        .find(|format| format.fourcc == DrmFourcc::Argb8888)
        .map(|format| format.modifiers.as_slice())
        .unwrap_or(&[])
}

/// Explicit attempts require LINEAR on both the cursor plane and the renderer's
/// ARGB8888 render formats. The plain attempt is also available when both accept
/// implicit modifiers, and its result may be `INVALID` only in that case.
fn cursor_buffer_allocations(
    plane_modifiers: &BTreeSet<Modifier>,
    render_modifiers: &[u64],
) -> Vec<CursorBufferAllocation> {
    let shared_linear = cursor_modifiers_contain(plane_modifiers, Modifier::LINEAR)
        && render_modifiers_contain(render_modifiers, Modifier::LINEAR);
    let shared_implicit = cursor_modifiers_contain(plane_modifiers, Modifier::INVALID)
        && render_modifiers_contain(render_modifiers, Modifier::INVALID);
    let mut allocations = Vec::new();
    if shared_linear {
        allocations.push(CursorBufferAllocation::ExplicitLinear {
            flags: UseFlags::SCANOUT | UseFlags::RENDERING,
        });
        allocations.push(CursorBufferAllocation::ExplicitLinear { flags: UseFlags::empty() });
    }
    if shared_linear || shared_implicit {
        allocations.push(CursorBufferAllocation::PlainLinear);
    }
    allocations
}

fn cursor_allocation_result_accepted(
    allocation: CursorBufferAllocation,
    bo_modifier: Modifier,
    allow_implicit: bool,
) -> bool {
    let bo_modifier = normalize_cursor_modifier(bo_modifier);
    if bo_modifier == Modifier::LINEAR {
        return true;
    }
    bo_modifier == Modifier::INVALID
        && allow_implicit
        && matches!(allocation, CursorBufferAllocation::PlainLinear)
}

fn expected_cursor_extent(extent: u32) -> Result<i32, String> {
    i32::try_from(extent)
        .map_err(|_| format!("cursor extent {extent} does not fit a render target"))
}

fn cursor_dmabuf_retained(
    expected_width: u32,
    expected_height: u32,
    dmabuf: &DmaBuf,
    allow_implicit: bool,
) -> Result<(), String> {
    let expected_width = expected_cursor_extent(expected_width)?;
    let expected_height = expected_cursor_extent(expected_height)?;
    if dmabuf.format.drm != DrmFourcc::Argb8888 {
        return Err(format!("cursor buffer format {:?} is not ARGB8888", dmabuf.format.drm));
    }
    if dmabuf.width != expected_width || dmabuf.height != expected_height {
        return Err(format!(
            "cursor buffer size {}x{} does not match {expected_width}x{expected_height}",
            dmabuf.width, dmabuf.height
        ));
    }
    let modifier = normalize_cursor_modifier(dmabuf.modifier);
    if modifier == Modifier::LINEAR || (modifier == Modifier::INVALID && allow_implicit) {
        return Ok(());
    }
    Err(format!("cursor buffer modifier {modifier:?} is not a retained linear target"))
}

fn cursor_target_size_retained(
    expected_width: u32,
    expected_height: u32,
    target_width: i32,
    target_height: i32,
) -> Result<(), String> {
    let expected_width = expected_cursor_extent(expected_width)?;
    let expected_height = expected_cursor_extent(expected_height)?;
    if target_width == expected_width && target_height == expected_height {
        Ok(())
    } else {
        Err(format!(
            "cursor render target size {target_width}x{target_height} does not match {expected_width}x{expected_height}"
        ))
    }
}

fn import_cursor_render_target(
    renderer: &mut dyn Renderer,
    dmabuf: &DmaBuf,
    expected: (u32, u32),
    allow_implicit: bool,
) -> Result<Box<dyn RenderTarget>, String> {
    cursor_dmabuf_retained(expected.0, expected.1, dmabuf, allow_implicit)?;
    let target = renderer
        .import_output_target(dmabuf)
        .map_err(|error| format!("renderer cursor target import failed: {error}"))?;
    cursor_target_size_retained(expected.0, expected.1, target.width(), target.height())?;
    Ok(target)
}

/// Both slots stay unused unless every import succeeded. A partial result drops
/// the targets it owns.
fn commit_cursor_slot_results<T>(results: [Result<T, String>; 2]) -> [Option<T>; 2] {
    match results {
        [Ok(first), Ok(second)] => [Some(first), Some(second)],
        _ => [None, None],
    }
}

/// Transparent pixels outside the cursor image. Output frames keep their own clear.
const CURSOR_CLEAR: [f32; 4] = [0.0, 0.0, 0.0, 0.0];

/// Logical y=0 is the first row of the KMS buffer. GLES `read_top_left` and Vulkan
/// readback both store that row first when the projection is `FlipY`.
fn cursor_plane_presentation() -> OutputPresentationTransform {
    OutputPresentationTransform::FlipY
}

fn cursor_buffer_row(logical_y: i32, target_height: i32) -> i32 {
    match cursor_plane_presentation() {
        OutputPresentationTransform::FlipY => logical_y,
        OutputPresentationTransform::Normal => target_height - logical_y - 1,
    }
}

fn cursor_upload_reuses_cached(
    cached: Option<CursorPlaneContentKey>,
    requested: CursorPlaneContentKey,
) -> bool {
    cached == Some(requested)
}

fn cursor_render_sync_mode(
    renderer_explicit_sync: bool,
    plane_accepts_in_fence: bool,
) -> RenderSyncMode {
    if renderer_explicit_sync && plane_accepts_in_fence {
        RenderSyncMode::ExplicitInFence
    } else {
        RenderSyncMode::BlockingFinishFallback
    }
}

/// Fence value for the cursor plane. A blocking completion has already finished,
/// so KMS may sample the buffer with no in-fence. An explicit completion must
/// keep its fd; `-1` would submit an unfinished buffer.
fn cursor_in_fence_value(completion: &RenderCompletion) -> i64 {
    completion
        .in_fence_fd
        .as_ref()
        .map(|fd| fd.as_raw_fd() as i64)
        .unwrap_or(-1)
}

fn optional_plane_attempts(want_damage_clips: bool, want_in_fence: bool) -> Vec<(bool, bool)> {
    let mut attempts = vec![(want_damage_clips, want_in_fence)];
    if want_damage_clips {
        attempts.push((false, want_in_fence));
    }
    if want_in_fence {
        attempts.push((want_damage_clips, false));
    }
    if want_damage_clips || want_in_fence {
        attempts.push((false, false));
    }
    attempts.sort_unstable();
    attempts.dedup();
    attempts.reverse();
    attempts
}

/// A commit that omits the render fence must CPU-wait it first. The cursor
/// plane still programs its own `IN_FENCE_FD` on that attempt, so its fence is
/// waited as well.
fn dropped_in_fence_wait(
    use_in_fence: bool,
    render_fence_present: bool,
    cursor_fence_present: bool,
) -> (bool, bool) {
    let wait_render = !use_in_fence && render_fence_present;
    (wait_render, wait_render && cursor_fence_present)
}

fn rejected_explicit_kms_sync(want_in_fence: bool, use_in_fence: bool) -> bool {
    want_in_fence && !use_in_fence
}

impl Plane {
    fn commit_props(&self) -> PrimaryPlaneProps {
        PrimaryPlaneProps {
            handle: self.handle,
            fb_id: self.fb_id,
            crtc_id: self.crtc_id,
            in_fence_fd: self.in_fence_fd,
            fb_damage_clips: self.fb_damage_clips,
            hotspot_x: self.hotspot_x,
            hotspot_y: self.hotspot_y,
            color_encoding: self.yuv.color_encoding,
            color_range: self.yuv.color_range,
            color_pipeline: self.color_pipelines.prop,
            geometry_props: [
                self.crtc.x.handle,
                self.crtc.y.handle,
                self.crtc.width.handle,
                self.crtc.height.handle,
                self.src.x.handle,
                self.src.y.handle,
                self.src.width.handle,
                self.src.height.handle,
            ],
        }
    }
}

fn primary_plane_supports_dmabuf(plane: &Plane, dmabuf: &crate::dmabuf::DmaBuf) -> bool {
    plane
        .formats
        .get(&dmabuf.format.drm)
        .is_some_and(|plane_format| {
            plane_format.modifiers.contains(&dmabuf.modifier)
                || plane_format.modifiers.contains(&Modifier::INVALID)
        })
}

/// Bounded LRU cache of imported KMS framebuffers keyed by client `DmaBufId`.
/// Entries hold a `Weak<BufferContent>` so dead buffers are pruned automatically,
/// while live scanout frames hold `Rc<DrmFrameBuffer>` clones so cache eviction
/// never issues `RMFB` on a framebuffer still being scanned out.
#[derive(Debug, Default)]
struct ScanoutFbCache {
    entries: Vec<CachedScanoutFb>,
}

#[derive(Debug)]
struct CachedScanoutFb {
    id: crate::dmabuf::DmaBufId,
    content: std::rc::Weak<crate::buffer_content::BufferContent>,
    framebuffer: Rc<DrmFrameBuffer>,
}

impl ScanoutFbCache {
    const MAX_ENTRIES: usize = 64;

    fn prune(&mut self) {
        self.entries
            .retain(|entry| entry.content.strong_count() > 0);
    }

    fn clear(&mut self) {
        self.entries.clear();
    }

    fn get_or_insert_with(
        &mut self,
        id: crate::dmabuf::DmaBufId,
        content: &Rc<crate::buffer_content::BufferContent>,
        create: impl FnOnce() -> std::io::Result<DrmFrameBuffer>,
    ) -> std::io::Result<Rc<DrmFrameBuffer>> {
        self.prune();
        if let Some(pos) = self.entries.iter().position(|entry| entry.id == id) {
            let entry = self.entries.remove(pos);
            let fb = Rc::clone(&entry.framebuffer);
            self.entries.push(entry);
            return Ok(fb);
        }
        let fb = Rc::new(create()?);
        if self.entries.len() >= Self::MAX_ENTRIES {
            self.entries.remove(0);
        }
        self.entries.push(CachedScanoutFb {
            id,
            content: Rc::downgrade(content),
            framebuffer: Rc::clone(&fb),
        });
        Ok(fb)
    }
}

/// Per-output exponential frame backoff for client dma-bufs rejected by direct scanout.
#[derive(Debug, Default)]
struct ScanoutRejectionBackoff {
    frame_counter: u64,
    entries: Vec<RejectedScanoutBuffer>,
}

#[derive(Debug)]
struct RejectedScanoutBuffer {
    id: crate::dmabuf::DmaBufId,
    content: std::rc::Weak<crate::buffer_content::BufferContent>,
    failures: u32,
    retry_after_frame: u64,
}

impl ScanoutRejectionBackoff {
    const MAX_ENTRIES: usize = 64;
    const BASE_BACKOFF_FRAMES: u64 = 4;
    const MAX_BACKOFF_FRAMES: u64 = 64;

    fn advance_frame(&mut self) {
        self.frame_counter = self.frame_counter.saturating_add(1);
        self.entries
            .retain(|entry| entry.content.strong_count() > 0);
    }

    fn is_backed_off(&self, id: crate::dmabuf::DmaBufId) -> bool {
        self.entries.iter().any(|entry| {
            entry.id == id
                && entry.content.strong_count() > 0
                && self.frame_counter < entry.retry_after_frame
        })
    }

    fn record_rejection(
        &mut self,
        id: crate::dmabuf::DmaBufId,
        content: &Rc<crate::buffer_content::BufferContent>,
    ) {
        self.entries
            .retain(|entry| entry.content.strong_count() > 0);
        if let Some(pos) = self.entries.iter().position(|entry| entry.id == id) {
            let mut entry = self.entries.remove(pos);
            entry.failures = entry.failures.saturating_add(1);
            let delay = Self::backoff_frames(entry.failures);
            entry.retry_after_frame = self.frame_counter.saturating_add(delay);
            self.entries.push(entry);
            return;
        }
        if self.entries.len() >= Self::MAX_ENTRIES {
            self.entries.remove(0);
        }
        let delay = Self::backoff_frames(1);
        self.entries.push(RejectedScanoutBuffer {
            id,
            content: Rc::downgrade(content),
            failures: 1,
            retry_after_frame: self.frame_counter.saturating_add(delay),
        });
    }

    fn record_success(&mut self, id: crate::dmabuf::DmaBufId) {
        self.entries.retain(|entry| entry.id != id);
    }

    fn clear(&mut self) {
        self.entries.clear();
    }

    fn backoff_frames(failures: u32) -> u64 {
        let shift = failures.saturating_sub(1).min(4);
        (Self::BASE_BACKOFF_FRAMES << shift).min(Self::MAX_BACKOFF_FRAMES)
    }
}

/// Errors that are transient (revoked master, pending flip) and must NOT trigger scanout rejection backoff.
fn is_transient_scanout_error(error: &std::io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::EACCES | libc::EPERM | libc::EBUSY))
}

fn direct_scanout_blocked(pending_modeset: bool, protected: bool) -> bool {
    pending_modeset || protected
}

fn scanout_sync_is_supported(
    acquire: &crate::sync::AcquireSync,
    primary_allows_in_fence_fd: bool,
) -> bool {
    acquire.is_none() || primary_allows_in_fence_fd
}

/// Startup on a CRTC that is already lit for the connector commits plane geometry only.
/// A VT restore, and startup on any other CRTC, also program the CRTC and connector.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PendingModesetScope {
    Plane,
    PlaneCrtcConnector,
}

fn pending_modeset_scope(has_crtc: bool) -> PendingModesetScope {
    if has_crtc {
        PendingModesetScope::PlaneCrtcConnector
    } else {
        PendingModesetScope::Plane
    }
}

/// Blob kept by an earlier pending restore and replaced before a frame committed it.
fn mode_blob_replaced(previous: Option<u64>, next: u64) -> Option<u64> {
    previous.filter(|blob| *blob != next)
}

/// Installed mode blob that the successful commit supersedes.
/// Only blobs created by this compositor are tracked.
fn retired_mode_blob(previous: Option<u64>, applied: u64) -> Option<u64> {
    previous.filter(|blob| *blob != applied)
}

fn is_transient_modeset_commit_error(error: &std::io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::EACCES | libc::EBUSY | libc::EAGAIN | libc::EINTR))
}

/// Update `retired_mode` when installing a newly staged mode.
/// If a prior live mode A is already retired (uncommitted intermediate mode B is being
/// replaced by mode C), preserve mode A in `retired_mode` and return intermediate buffers
/// `old_buffers` to drop. Otherwise retire mode A with `old_buffers` and return `None`.
fn select_retired_mode_on_install<B, M>(
    retired_mode: &mut Option<M>,
    old_buffers: B,
    make_retired: impl FnOnce(B) -> M,
) -> Option<B> {
    if retired_mode.is_some() {
        Some(old_buffers)
    } else {
        *retired_mode = Some(make_retired(old_buffers));
        None
    }
}

/// Decide whether a failed modeset commit may roll back to `retired_mode`.
/// Requires an active CRTC (never roll back an inactive/deactivated CRTC restore),
/// no newer `staged_mode` already queued, a committed geometry on the retired mode,
/// and a stored `retired_mode`.
fn take_retired_mode_for_rollback<M>(
    crtc_active: bool,
    has_staged_mode: bool,
    has_committed_geometry: bool,
    retired_mode: &mut Option<M>,
) -> Option<M> {
    if !crtc_active || has_staged_mode || !has_committed_geometry {
        return None;
    }
    retired_mode.take()
}

fn cursor_fences_for_attempts(completion: &RenderCompletion, attempts: usize) -> Vec<i64> {
    (0..attempts)
        .map(|_| cursor_in_fence_value(completion))
        .collect()
}

/// Draw a cursor image into the hardware cursor plane.
///
/// A surface whose `wp_alpha_modifier` factor is below `u32::MAX`, or whose image
/// description is not the output description, does not use this path.
/// `build_surface_cursor_plane_request` and `build_cursor_plane_request` decline the plane,
/// and the cursor is drawn as a software scene item so the texture shader applies the factor
/// or the color transform (named cursors are sRGB gamma 2.2).
fn cursor_plane_recipe(texture: Rc<dyn Texture>, width: i32, height: i32) -> OutputFrameRecipe {
    let damage = RectI::new(0, 0, width.max(0), height.max(0))
        .map(DamageRegion::from_rect)
        .unwrap_or_else(DamageRegion::new);
    OutputFrameRecipe {
        elements: vec![FrameElement::Texture {
            phase: FramePhase::Content,
            element: TextureElement {
                source: TextureSource::Texture,
                texture,
                x: 0,
                y: 0,
                width,
                height,
                tex_transform: transform::Mat3::identity(),
                damage,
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
    }
}

fn cursor_target_damage(width: u32, height: u32) -> Option<DamageRegion> {
    let width = i32::try_from(width).ok()?;
    let height = i32::try_from(height).ok()?;
    Some(DamageRegion::from_rect(RectI::new(0, 0, width, height)?))
}

/// `LINEAR` and `ZERO` are the same DRM linear modifier. Keep one spelling so a
/// plane that advertises either form matches a buffer that reports the other.
fn normalize_cursor_modifier(modifier: Modifier) -> Modifier {
    if modifier == Modifier::ZERO {
        Modifier::LINEAR
    } else {
        modifier
    }
}

fn cursor_plane_supports_requested_cursor(modifiers: &BTreeSet<Modifier>) -> bool {
    modifiers.iter().any(|modifier| {
        let modifier = normalize_cursor_modifier(*modifier);
        modifier == Modifier::LINEAR || modifier == Modifier::INVALID
    })
}

fn cursor_buffer_modifier_accepted(
    plane_modifiers: &BTreeSet<Modifier>,
    bo_modifier: Modifier,
) -> bool {
    let bo_modifier = normalize_cursor_modifier(bo_modifier);
    if bo_modifier == Modifier::INVALID {
        return plane_modifiers.contains(&Modifier::INVALID);
    }
    plane_modifiers
        .iter()
        .any(|modifier| normalize_cursor_modifier(*modifier) == bo_modifier)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CursorPlaneState {
    Ready,
    Backoff { remaining_frames: u8, consecutive_failures: u8 },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CursorOutputVisibility {
    Hidden,
    PartiallyVisible,
    FullyVisible,
}

#[derive(Debug)]
struct FramePlan {
    items: Vec<SceneItem>,
    software_cursor_items: Vec<SceneItem>,
    frame_elements: Vec<RecordedFrameElement>,
    scene: Vec<SceneItemState>,
    in_frame_surfaces: Vec<SurfaceKey>,
    surface_revisions: Vec<(SurfaceKey, u64)>,
    presentation_feedbacks: Vec<SubmissionPresentationFeedback>,
    culled_presentation_feedbacks: Vec<SubmissionPresentationFeedback>,
    damage: DamageRegion,
    history_damage: DamageRegion,
    effects: Vec<RecordedEffectState>,
    direct_scanout: Option<PendingDirectScanout>,
    scanout_candidate: Option<Resolved<WlSurfaceId>>,
    cursor_plane: Option<CursorPlaneCandidate>,
    preserve_contents: bool,
    /// This frame is the lock blank and lock surfaces. Its page flip may satisfy the barrier.
    protected: bool,
    live_workspace_transition: bool,
}

/// Why the last successful submission was a vsync flip after tearing had been on.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TearingStopReason {
    Config,
    SessionLock,
    WorkspaceTransition,
    Hint,
    CompositedContent,
    Cursor,
    Geometry,
    VariableRefresh,
    Color,
    Modeset,
    Capability,
    Overlay,
    KernelRejection,
}

impl TearingStopReason {
    fn label(self) -> &'static str {
        match self {
            Self::Config => "config",
            Self::SessionLock => "session lock",
            Self::WorkspaceTransition => "workspace transition",
            Self::Hint => "hint",
            Self::CompositedContent => "composited content",
            Self::Cursor => "cursor",
            Self::Geometry => "geometry",
            Self::VariableRefresh => "variable refresh",
            Self::Color => "color",
            Self::Modeset => "modeset",
            Self::Capability => "capability",
            Self::Overlay => "overlay",
            Self::KernelRejection => "kernel rejection",
        }
    }
}

impl From<crate::state::TearingCandidateDenial> for TearingStopReason {
    fn from(denial: crate::state::TearingCandidateDenial) -> Self {
        match denial {
            crate::state::TearingCandidateDenial::Config => Self::Config,
            crate::state::TearingCandidateDenial::SessionLock => Self::SessionLock,
            crate::state::TearingCandidateDenial::WorkspaceTransition => Self::WorkspaceTransition,
            crate::state::TearingCandidateDenial::Hint => Self::Hint,
        }
    }
}

fn scene_blocks_tearing(
    state: &crate::state::State,
    candidate: SurfaceKey,
    scene: &[SceneItemState],
) -> bool {
    scene.iter().any(|item| match item.key {
        SceneItemKey::Cursor => false,
        SceneItemKey::SeatCursor(..) => true,
        SceneItemKey::ClosingSnapshot(_) | SceneItemKey::LockBlank => true,
        SceneItemKey::Surface(_) => {
            item.surface_key
                .and_then(|surface| state.root_surface_for_surface(surface))
                != Some(candidate)
        }
    })
}

fn elements_block_tearing(elements: &[RecordedFrameElement]) -> bool {
    elements
        .iter()
        .any(|element| matches!(element, RecordedFrameElement::Effect { .. }))
}

fn frame_tearing_decision(
    state: &crate::state::State,
    output_id: crate::state::OutputId,
    scene: &[SceneItemState],
    elements: &[RecordedFrameElement],
    protected: bool,
    capture_pending: bool,
) -> Result<SurfaceKey, TearingStopReason> {
    let candidate = state
        .classify_tearing_candidate(output_id)
        .map_err(TearingStopReason::from)?;
    if protected
        || capture_pending
        || elements_block_tearing(elements)
        || scene_blocks_tearing(state, candidate, scene)
    {
        return Err(TearingStopReason::CompositedContent);
    }
    Ok(candidate)
}

fn sync_stop_reason(
    policy: Result<SurfaceKey, TearingStopReason>,
    block: Option<AsyncFlipBlock>,
) -> TearingStopReason {
    if let Err(reason) = policy {
        return reason;
    }
    match block {
        Some(AsyncFlipBlock::Cursor) => TearingStopReason::Cursor,
        Some(AsyncFlipBlock::Geometry) => TearingStopReason::Geometry,
        Some(AsyncFlipBlock::VariableRefresh) => TearingStopReason::VariableRefresh,
        Some(AsyncFlipBlock::Color) => TearingStopReason::Color,
        Some(AsyncFlipBlock::Modeset) => TearingStopReason::Modeset,
        Some(AsyncFlipBlock::Capability) => TearingStopReason::Capability,
        Some(AsyncFlipBlock::Overlay) => TearingStopReason::Overlay,
        None => TearingStopReason::KernelRejection,
    }
}

fn note_tearing_submission(
    output: &mut crate::state::Output,
    submitted_async: bool,
    reason: TearingStopReason,
) {
    if output.tearing_active == submitted_async {
        return;
    }
    output.tearing_active = submitted_async;
    if submitted_async {
        log::debug!("output {}: tearing on", output.name);
    } else {
        log::debug!("output {}: tearing off ({})", output.name, reason.label());
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum RecordedFrameElement {
    Texture { phase: FramePhase, item_index: usize },
    Effect { phase: FramePhase, element: EffectElement },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RecordedEffectState {
    pub(crate) phase: crate::render::FramePhase,
    pub(crate) after_texture_count: usize,
    pub(crate) element: crate::render::EffectElement,
}

#[derive(Debug)]
struct OutputRenderPlan {
    output_id: Option<OutputId>,
    global_bounds: RectI,
    local_origin: (i32, i32),
    cursor_animation_delay_msec: Option<u32>,
    captured_frame_callbacks: Vec<(SurfaceKey, Vec<Resolved<WlCallbackId>>)>,
    frame: FramePlan,
}

#[derive(Debug)]
pub(crate) struct OutputSubmission {
    id: u64,
    output_id: Option<OutputId>,
    scene: Vec<SceneItemState>,
    in_frame_surfaces: Vec<SurfaceKey>,
    surface_revisions: Vec<(SurfaceKey, u64)>,
    presentation_feedbacks: Vec<SubmissionPresentationFeedback>,
    zero_copy: bool,
    effects: Vec<RecordedEffectState>,
    scene_build_duration: Duration,
    render_submit_duration: Duration,
    pub commit_duration: Duration,
    submitted_at: Instant,
    /// Queuing this frame is not presentation. The flip completion is.
    protected: bool,
    /// This commit used `DRM_MODE_PAGE_FLIP_ASYNC`. A rejected attempt stays false.
    async_flip: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct SubmissionPresentationFeedback {
    pub(crate) feedback: Resolved<WpPresentationFeedbackId>,
    pub(crate) version: u32,
    pub(crate) surface: Option<SurfaceKey>,
}

#[derive(Debug)]
enum SubmittedFrame {
    Composited {
        buffer_index: usize,
        damage: DamageRegion,
        submission: OutputSubmission,
        damage_blob: Option<u64>,
        cursor_slot: Option<usize>,
        release_tokens: Vec<BufferReleaseToken>,
        overlay_fbs: Vec<ExternalScanoutFb>,
    },
    DirectScanout {
        submission: OutputSubmission,
        scanout: ExternalScanoutFb,
        cursor_slot: Option<usize>,
        cursor_release_tokens: Vec<BufferReleaseToken>,
    },
}

#[derive(Debug)]
struct CompletedSubmission {
    submission: OutputSubmission,
    damage_blob: Option<u64>,
}

#[derive(Debug)]
struct SubmittedFrameRegistration {
    in_frame_surfaces: Vec<SurfaceKey>,
    submission_id: u64,
    output_id: Option<OutputId>,
    zero_copy: bool,
    presentation_feedbacks: Vec<SubmissionPresentationFeedback>,
    async_flip: bool,
    is_modeset: bool,
    hdr_rejected: bool,
}

impl DrmOutput {
    fn output_name(&self) -> &str {
        &self.in_use.connector.interface_name
    }

    fn hdr_update(&self) -> Option<ProgrammedHdr> {
        self.in_use
            .connector
            .hdr
            .as_ref()
            .and_then(|_| hdr_property_update(self.programmed_hdr, self.desired_hdr))
    }

    /// The value `content type` should change to, ignoring the rate limit.
    fn pending_content_type(&self) -> Option<u64> {
        if self.content_type_rejected || self.in_use.connector.content_type_prop.is_none() {
            return None;
        }
        content_type_property_update(self.programmed_content_type, self.desired_content_type)
    }

    fn content_type_write(&self, now: Instant) -> ContentTypeWrite {
        content_type_write_plan(self.pending_content_type(), self.last_content_type_write, now)
    }

    /// Value a commit made `now` writes to `content type`, if any.
    fn content_type_update(&self, now: Instant) -> Option<u64> {
        (self.content_type_write(now) == ContentTypeWrite::Now)
            .then(|| self.pending_content_type())
            .flatten()
    }

    /// Physical framebuffer (or 2x `gpu-2pass` render target), at the origin. Layout rects are `State::output_bounds`.
    fn output_bounds(&self) -> RectI {
        if let Some((w, h)) = self.gpu_supersample_size {
            return RectI::new(0, 0, w, h)
                .expect("gpu supersample dimensions must be non-negative");
        }
        let buffer = self.render_buffer();
        RectI::new(0, 0, buffer.width, buffer.height)
            .expect("framebuffer dimensions must be non-negative")
    }

    /// Physical CRTC mode bounds, at the origin. Distinct from [`Self::output_bounds`]
    /// when `hw-kms` primary-plane supersampling renders into a larger framebuffer.
    pub(super) fn crtc_bounds(&self) -> RectI {
        let (w, h) = self.drm_mode.size();
        RectI::new(0, 0, i32::from(w), i32::from(h)).unwrap_or_else(|| self.output_bounds())
    }

    fn begin_render(&mut self) -> bool {
        self.pipeline.begin_render()
    }

    fn mark_render_failed(&mut self) {
        self.pipeline.mark_render_failed();
    }

    fn mark_frame_idle(&mut self) {
        self.pipeline.mark_frame_idle();
    }

    fn allocate_submission_id(&mut self) -> u64 {
        self.pipeline.allocate_submission_id()
    }

    fn in_flight_submission_id(&self) -> Option<u64> {
        self.pipeline.in_flight_submission_id()
    }

    fn build_submission(
        &self,
        id: u64,
        output_id: Option<OutputId>,
        scene: Vec<SceneItemState>,
        in_frame_surfaces: Vec<SurfaceKey>,
        surface_revisions: Vec<(SurfaceKey, u64)>,
        presentation_feedbacks: Vec<SubmissionPresentationFeedback>,
        zero_copy: bool,
        effects: Vec<RecordedEffectState>,
        scene_build_duration: Duration,
        render_submit_duration: Duration,
        commit_duration: Duration,
        submitted_at: Instant,
        protected: bool,
        async_flip: bool,
    ) -> OutputSubmission {
        self.pipeline.build_submission(
            id,
            output_id,
            scene,
            in_frame_surfaces,
            surface_revisions,
            presentation_feedbacks,
            zero_copy,
            effects,
            scene_build_duration,
            render_submit_duration,
            commit_duration,
            submitted_at,
            protected,
            async_flip,
        )
    }

    fn mark_frame_submitted(&mut self, frame: SubmittedFrame) {
        self.pipeline.mark_frame_submitted(frame);
    }

    fn take_in_flight_presentation_feedbacks_for_discard(
        &mut self,
    ) -> (Vec<SubmissionPresentationFeedback>, Option<u64>) {
        self.pipeline
            .take_in_flight_presentation_feedbacks_for_discard()
    }

    fn finish_page_flip(&mut self, submission_token: u64) -> Option<CompletedSubmission> {
        self.pipeline.finish_page_flip(submission_token)
    }

    fn render_buffer(&self) -> &RenderBuffer {
        self.pipeline.render_buffer()
    }

    fn render_buffer_index(&self) -> usize {
        self.pipeline.render_buffer_index()
    }

    fn render_projection(&self) -> transform::Mat3 {
        let buffer = self.render_buffer();
        transform::output_projection(
            buffer.width as f32,
            buffer.height as f32,
            self.presentation_transform,
        )
    }

    fn buffer_age(&self) -> Option<usize> {
        self.pipeline.buffer_age()
    }

    fn cursor_plane_available(&mut self) -> bool {
        let (next_state, available) = advance_cursor_plane_state(self.cursor_plane_state);
        self.cursor_plane_state = next_state;
        available
    }

    fn note_cursor_plane_failure(&mut self) {
        self.cursor_plane_state = next_cursor_plane_backoff_state(self.cursor_plane_state);
    }

    fn note_cursor_plane_success(&mut self) {
        self.cursor_plane_state = CursorPlaneState::Ready;
    }

    fn cursor_slot(&self, index: usize) -> Option<&CachedCursorPlaneSlot> {
        self.cursor_slots.get(index)?.as_ref()
    }

    fn cursor_slot_index_for_content_key(
        &self,
        content_key: CursorPlaneContentKey,
    ) -> Option<usize> {
        find_cursor_slot_index_for_key(
            std::array::from_fn(|index| self.cursor_slot(index).and_then(|slot| slot.content_key)),
            content_key,
        )
    }

    fn preferred_upload_cursor_slot(&self) -> Option<usize> {
        select_cursor_upload_slot(
            self.pipeline.displayed_cursor_slot(),
            std::array::from_fn(|index| self.cursor_slot(index).is_some()),
        )
    }

    fn has_displayed_cursor_slot(&self) -> bool {
        self.pipeline.has_displayed_cursor_slot()
    }

    fn preserve_render_buffer_contents(&self) -> bool {
        self.pipeline.preserve_render_buffer_contents()
    }

    fn accumulate_damage_from_age(&self, base_damage: &DamageRegion) -> DamageRegion {
        self.pipeline
            .accumulate_damage_from_age(base_damage.clone(), self.output_bounds())
    }

    fn queue_pending_damage(&mut self, rect: RectI) {
        self.pipeline.queue_pending_damage(rect);
    }
}

#[derive(Clone, Debug)]
pub struct DrmFd {
    fd: Rc<OwnedFd>,
}

impl AsFd for DrmFd {
    fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

impl AsRawFd for DrmFd {
    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

impl DrmFd {
    pub fn kms(&self) -> crate::kms::KmsFd<'_> {
        crate::kms::KmsFd::new(self)
    }

    pub(crate) fn from_owned(fd: OwnedFd) -> Self {
        Self { fd: Rc::new(fd) }
    }

    /// Independent render-node file description for this DRM device.
    ///
    /// Allocator setup consumes this. KMS stays on `self`.
    pub(crate) fn open_render_node(&self) -> Result<OwnedFd, node::RenderNodeError> {
        node::open_matching_render_node(self.as_raw_fd())
    }

    /// New primary-node file description. This does not return `self`.
    pub(crate) fn open_primary_node(&self) -> Result<OwnedFd, node::RenderNodeError> {
        node::open_independent_primary_node(self.as_raw_fd())
    }

    pub(crate) fn describe_node(&self) -> String {
        node::describe_drm_node(self.as_raw_fd())
    }

    fn destroy_blob_u64(&self, id: u64) {
        if let Some(blob_id) = u32::try_from(id).ok().and_then(BlobId::new) {
            let _ = self.kms().destroy_blob(blob_id);
        }
    }

    pub fn try_create_lease(&self) -> std::io::Result<DrmFd> {
        self.kms()
            .create_lease(&[], libc::O_CLOEXEC as u32)
            .map(DrmFd::from_owned)
    }

    pub(crate) fn create_lease_with_objects(
        &self,
        objects: &[u32],
    ) -> std::io::Result<crate::kms::device::CreatedLease> {
        self.kms()
            .create_lease_with_id(objects, libc::O_CLOEXEC as u32)
    }

    pub(crate) fn revoke_lease(&self, lessee_id: u32) -> std::io::Result<()> {
        self.kms().revoke_lease(lessee_id)
    }
}

fn set_nonblocking(fd: RawFd) -> std::io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags == -1 {
        return Err(std::io::Error::last_os_error());
    }
    if (flags & libc::O_NONBLOCK) != 0 {
        return Ok(());
    }
    let result = unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    if result == -1 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Outputs a connector re-probe no longer supports, by the rule the VT restore uses:
/// the connector is gone or disconnected, or it stopped advertising the output's mode
/// (another monitor was plugged into it).
fn unplugged_outputs(
    outputs: impl Iterator<Item = (u32, ConnectorId, Mode)>,
    connectors: &BTreeMap<ConnectorId, Connector>,
) -> Vec<u32> {
    outputs
        .filter(|(_, handle, mode)| {
            let connector = connectors.get(handle);
            let connected = connector.is_some_and(|connector| {
                matches!(connector.state, ConnectorState::Connected) && !connector.non_desktop
            });
            let advertised = connector.is_some_and(|connector| {
                connector
                    .modes
                    .iter()
                    .any(|candidate| same_drm_mode(candidate, mode))
            });
            Drm::retained_assignment_failure(connected, true, advertised).is_some()
        })
        .map(|(crtc_id, _, _)| crtc_id)
        .collect()
}

fn resources_support_display(
    crtcs: &BTreeMap<CrtcId, Crtc>,
    connectors: &BTreeMap<ConnectorId, Connector>,
) -> bool {
    !crtcs.is_empty() && !connectors.is_empty()
}

fn apply_output_disables(crtc_ids: &[u32], mut disable: impl FnMut(u32) -> Result<(), String>) {
    for &crtc_id in crtc_ids {
        if let Err(error) = disable(crtc_id) {
            log::warn!("failed to disable CRTC {crtc_id}: {error}");
        }
    }
}

fn append_crtc_color_clear_properties(
    changes: &mut AtomicReq,
    crtc: CrtcId,
    color: &CrtcColorProperties,
) -> bool {
    let mut added = false;
    if let Some(gamma_lut) = color.gamma_lut {
        changes.set(crtc, gamma_lut, 0u64);
        added = true;
    }
    if let Some(degamma_lut) = color.degamma_lut {
        changes.set(crtc, degamma_lut, 0u64);
        added = true;
    }
    if let Some(ctm) = color.ctm {
        changes.set(crtc, ctm, 0u64);
        added = true;
    }
    added
}

fn append_connector_hdr_off_properties(
    changes: &mut AtomicReq,
    connector: ConnectorId,
    hdr: Option<ConnectorHdrProperties>,
) -> bool {
    let Some(hdr) = hdr else {
        return false;
    };
    changes.set(connector, hdr.colorspace, hdr.default_colorspace);
    changes.set(connector, hdr.metadata, 0u64);
    true
}

fn output_disable_request(in_use: &ConnectorInUse) -> AtomicReq {
    let mut changes = AtomicReq::new();
    if let Some(active_prop) = in_use.crtc.active_prop {
        changes.set(in_use.crtc.handle, active_prop, 0u64);
    } else {
        log::warn!("CRTC {:?} has no ACTIVE property", in_use.crtc.handle);
    }
    if let Some(mode_id_prop) = in_use.crtc.mode_id_prop {
        changes.set(in_use.crtc.handle, mode_id_prop, 0u64);
    }
    if let Some(vrr_prop) = in_use.crtc.vrr_enabled_prop {
        changes.set(in_use.crtc.handle, vrr_prop, false);
    }
    append_crtc_color_clear_properties(&mut changes, in_use.crtc.handle, &in_use.crtc.color);
    if let Some(crtc_id_prop) = in_use.connector.crtc_id_prop {
        changes.set(in_use.connector.handler, crtc_id_prop, None::<CrtcId>);
    }
    append_connector_hdr_off_properties(
        &mut changes,
        in_use.connector.handler,
        in_use.connector.hdr,
    );
    if let Some(max_bpc) = in_use.connector.max_bpc {
        if max_bpc.min <= max_bpc.max {
            changes.set(
                in_use.connector.handler,
                max_bpc.handle,
                8u64.clamp(max_bpc.min, max_bpc.max),
            );
        }
    }
    for plane in &in_use.planes {
        changes.set(plane.handle, plane.fb_id, None::<FbId>);
        changes.set(plane.handle, plane.crtc_id, None::<CrtcId>);
    }
    changes
}

#[derive(Debug)]
struct PauseResetPlan {
    /// Full reset including modeset-capable props (`Colorspace`, `HDR_OUTPUT_METADATA`, `max bpc`).
    full: AtomicReq,
    full_flags: AtomicCommitFlags,
    /// Optional non-modeset fallback (`VRR_ENABLED`, `GAMMA_LUT`, `DEGAMMA_LUT`, `CTM`) used only
    /// if `full` needed `ALLOW_MODESET` and failed with a non-permission error.
    nonmodeset_fallback: Option<AtomicReq>,
    nonmodeset_flags: AtomicCommitFlags,
}

fn output_pause_reset_plan(in_use: &ConnectorInUse, blocking: bool) -> Option<PauseResetPlan> {
    let mut nonmodeset = AtomicReq::new();
    let mut has_nonmodeset = false;
    if let Some(vrr_prop) = in_use.crtc.vrr_enabled_prop {
        nonmodeset.set(in_use.crtc.handle, vrr_prop, false);
        has_nonmodeset = true;
    }
    if append_crtc_color_clear_properties(&mut nonmodeset, in_use.crtc.handle, &in_use.crtc.color) {
        has_nonmodeset = true;
    }

    let mut full = nonmodeset.clone();
    let mut has_modeset = append_connector_hdr_off_properties(
        &mut full,
        in_use.connector.handler,
        in_use.connector.hdr,
    );
    if let Some(max_bpc) = in_use.connector.max_bpc {
        if max_bpc.min <= max_bpc.max {
            full.set(
                in_use.connector.handler,
                max_bpc.handle,
                8u64.clamp(max_bpc.min, max_bpc.max),
            );
            has_modeset = true;
        }
    }

    if !has_nonmodeset && !has_modeset {
        return None;
    }

    let nonmodeset_flags =
        if blocking { AtomicCommitFlags::empty() } else { AtomicCommitFlags::NONBLOCK };
    let full_flags = if has_modeset {
        nonmodeset_flags | AtomicCommitFlags::ALLOW_MODESET
    } else {
        nonmodeset_flags
    };
    let nonmodeset_fallback = (has_modeset && has_nonmodeset).then_some(nonmodeset);

    Some(PauseResetPlan { full, full_flags, nonmodeset_fallback, nonmodeset_flags })
}

fn commit_pause_reset_with_retry<F>(blocking: bool, mut commit: F) -> std::io::Result<()>
where
    F: FnMut() -> std::io::Result<()>,
{
    let max_attempts = if blocking { 4 } else { 1 };
    for attempt in 0..max_attempts {
        match commit() {
            Ok(()) => return Ok(()),
            Err(err)
                if blocking
                    && err.raw_os_error() == Some(libc::EINTR)
                    && attempt + 1 < max_attempts =>
            {
                continue;
            }
            Err(err) => return Err(err),
        }
    }
    unreachable!("max_attempts is always >= 1")
}

fn color_matrix_fixed_point(value: f32) -> u64 {
    let scaled = (value.abs() as f64 * (1u64 << 32) as f64).round() as u64;
    if value.is_sign_negative() {
        scaled | (1u64 << 63)
    } else {
        scaled
    }
}

#[derive(Clone)]
pub struct Property<T> {
    value: T,
    handle: PropId,
}

impl<T> Property<T> {
    pub fn value(&self) -> &T {
        &self.value
    }
}

#[derive(Clone)]
pub struct Geometry {
    pub x: Property<u64>,
    pub y: Property<u64>,
    pub width: Property<u64>,
    pub height: Property<u64>,
}

impl std::fmt::Debug for Geometry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { x, y, width, height } = self;
        f.write_fmt(format_args!(
            "Geometry {{ x: {:?}, y: {:?}, width: {:?}, height: {:?} }}",
            x.value(),
            y.value(),
            width.value(),
            height.value()
        ))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct YuvPlaneProps {
    pub(super) color_encoding: Option<PropId>,
    pub(super) encoding_bt601: Option<u64>,
    pub(super) encoding_bt709: Option<u64>,
    pub(super) encoding_bt2020: Option<u64>,
    pub(super) color_range: Option<PropId>,
    pub(super) range_limited: Option<u64>,
    pub(super) range_full: Option<u64>,
}

impl YuvPlaneProps {
    /// Resolve `(COLOR_ENCODING, COLOR_RANGE)` raw enum values for `rep`.
    /// Uses `CoefficientKind::Bt709` + `VideoRange::Limited` defaults when unset.
    /// Returns `None` if `rep` requests `Identity` or if the plane does not expose
    /// the required encoding/range enum values.
    pub(super) fn resolve(&self, rep: crate::color::ColorRepresentation) -> Option<(u64, u64)> {
        self.color_encoding?;
        self.color_range?;
        let coeffs = rep.coefficients.unwrap_or(crate::color::yuv::Coefficients {
            kind: crate::color::yuv::CoefficientKind::Bt709,
            range: crate::color::yuv::VideoRange::Limited,
        });
        let encoding = match coeffs.kind {
            crate::color::yuv::CoefficientKind::Identity => return None,
            crate::color::yuv::CoefficientKind::Bt601 => self.encoding_bt601?,
            crate::color::yuv::CoefficientKind::Bt709 => self.encoding_bt709?,
            crate::color::yuv::CoefficientKind::Bt2020 => self.encoding_bt2020?,
        };
        let range = match coeffs.range {
            crate::color::yuv::VideoRange::Limited => self.range_limited?,
            crate::color::yuv::VideoRange::Full => self.range_full?,
        };
        Some((encoding, range))
    }
}

#[derive(Clone, Debug)]
pub struct Plane {
    pub handle: PlaneId,
    pub kind: PlaneType,
    pub crtc: Geometry,
    pub src: Geometry,
    pub formats: HashMap<DrmFourcc, PlaneFormat>,
    pub possible_crtcs: u32,
    pub crtc_handle: Option<CrtcId>,
    pub fb_id: PropId,
    pub crtc_id: PropId,
    pub in_fence_fd: Option<PropId>,
    pub fb_damage_clips: Option<PropId>,
    pub fb_handle: Option<FbId>,
    pub hotspot_x: Option<PropId>,
    pub hotspot_y: Option<PropId>,
    pub size_hints: Vec<(u32, u32)>,
    pub(super) yuv: YuvPlaneProps,
    pub(super) zpos: Option<u64>,
    color_pipelines: color_pipeline::PlaneColorPipelines,
}

impl Plane {
    fn supports_explicit_sync(&self) -> bool {
        self.in_fence_fd.is_some()
    }
}

pub use crate::render::RenderSyncMode;

#[derive(Clone, Debug)]
struct Crtc {
    handle: CrtcId,
    index: usize,
    possible_planes: HashSet<PlaneId>,
    active: bool,
    active_prop: Option<PropId>,
    current_mode: Option<Mode>,
    /// MODE_ID blob created by this compositor. The blob inherited at startup is not ours.
    owned_mode_blob_id: Option<u64>,
    mode_id_prop: Option<PropId>,
    color: CrtcColorProperties,
    vrr_enabled_prop: Option<PropId>,
    vrr_enabled: bool,
}

#[derive(Debug)]
struct Encoder {
    handle: EncoderId,
    possible_crtcs: HashSet<CrtcId>,
}

#[derive(Clone, Copy, Debug)]
pub struct ConnectorMaxBpc {
    pub handle: PropId,
    pub min: u64,
    pub max: u64,
}

impl ConnectorMaxBpc {
    fn includes(self, bits: u64) -> bool {
        bits >= self.min && bits <= self.max
    }
}

impl Connector {
    fn link_status_is_bad(&self) -> bool {
        self.link_status.is_some_and(|ls| ls.is_bad)
    }

    fn link_status_reset(&self) -> Option<(PropId, u64)> {
        self.link_status
            .filter(|ls| ls.is_bad)
            .map(|ls| (ls.handle, ls.good))
    }

    /// EDID and property signals phase 20 requires before it builds a PQ description.
    pub(crate) fn display_hdr(&self) -> crate::color::hdr::DisplayHdr {
        let chromaticities = self.edid.as_ref().and_then(|edid| {
            let color = &edid.color;
            let xy = |(x, y): (f32, f32)| (f64::from(x), f64::from(y));
            crate::color::Primaries::from_chromaticities(
                xy(color.red),
                xy(color.green),
                xy(color.blue),
                xy(color.white),
            )
        });
        crate::color::hdr::DisplayHdr {
            pq: self.cta.hdr.is_some_and(|hdr| hdr.pq),
            bt2020_rgb: self.cta.colorimetry.is_some_and(|color| color.bt2020_rgb),
            has_kms_properties: self.hdr.is_some(),
            min_luminance: self.cta.hdr.and_then(|hdr| hdr.min_luminance),
            max_luminance: self.cta.hdr.and_then(|hdr| hdr.max_luminance),
            max_fall: self.cta.hdr.and_then(|hdr| hdr.max_fall),
            primaries: chromaticities,
        }
    }
}

fn colorspace_enum(info: &PropertyInfo, name: &[u8]) -> Option<u64> {
    let PropertyValueType::Enum(values) = &info.value_type else {
        return None;
    };
    values
        .iter()
        .find(|value| value.name.as_bytes() == name)
        .map(|value| value.value)
}

fn decode_enum_property_name(value: u64, info: &PropertyInfo) -> Option<String> {
    let PropertyValueType::Enum(values) = &info.value_type else {
        return None;
    };
    values
        .iter()
        .find(|entry| entry.value == value)
        .map(|entry| entry.name.clone())
}

#[derive(Clone, Debug)]
pub struct Connector {
    pub handler: ConnectorId,
    pub edid: Option<edid_rs::EDID>,
    pub crtcs: BTreeSet<CrtcId>,
    pub preferred_mode: Option<Mode>,
    /// Every mode the connector advertised when it was probed, in kernel order.
    pub modes: Vec<Mode>,
    pub state: ConnectorState,
    pub mm_width: u32,
    pub mm_height: u32,
    pub model_name: Option<String>,
    pub manufacturer_id: String,
    pub interface_name: String,
    pub non_desktop: bool,
    pub panel_orientation: Option<String>,
    pub vrr_capable: bool,
    pub crtc_id_prop: Option<PropId>,
    /// CRTC the connector was routed to when it was probed.
    pub current_crtc: Option<CrtcId>,
    /// Connector `"max bpc"` range. Absent when the driver does not expose it.
    pub max_bpc: Option<ConnectorMaxBpc>,
    /// CTA-861 colorimetry and HDR static metadata. Empty when the EDID has none.
    pub cta: edid_cta::Cta861,
    /// Present when `Colorspace` has `Default` and `BT2020_RGB` and `HDR_OUTPUT_METADATA` exists.
    pub hdr: Option<ConnectorHdrProperties>,
    /// Connector `"content type"` enum property. Absent when the driver does not expose it.
    pub content_type_prop: Option<PropId>,
    /// Connector `"link-status"` enum property (`Good` / `Bad`). Absent when the driver does not expose it.
    pub link_status: Option<ConnectorLinkStatus>,
}

/// Connector `"link-status"` enum property handles and current link health.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConnectorLinkStatus {
    pub handle: PropId,
    pub good: u64,
    pub bad: u64,
    pub is_bad: bool,
}

/// Connector properties used to enter and leave HDR.
#[derive(Clone, Copy, Debug)]
pub struct ConnectorHdrProperties {
    pub colorspace: PropId,
    pub default_colorspace: u64,
    pub bt2020_rgb: u64,
    pub metadata: PropId,
}

#[derive(Debug)]
pub struct Driver {
    pub name: String,
    pub date: String,
    pub desc: String,
}

impl From<DriverInfo> for Driver {
    fn from(value: DriverInfo) -> Self {
        Self { name: value.name, date: value.date, desc: value.desc }
    }
}

#[derive(Debug)]
pub struct ConnectorInUse {
    crtc: Crtc,
    pub connector: Connector,
    planes: Vec<Plane>,
    primary_plane_index: usize,
    cursor_plane_index: Option<usize>,
    overlay_plane_indices: Vec<usize>,
}

impl ConnectorInUse {
    pub fn crtc_id(&self) -> u32 {
        self.crtc.handle.raw()
    }

    pub fn primary_plane(&self) -> (&Plane, &BTreeSet<Modifier>) {
        let plane = &self.planes[self.primary_plane_index];
        let format = &plane.formats[&DrmFourcc::Xrgb8888];
        (plane, &format.modifiers)
    }

    pub fn primary_plane_modifiers(&self, fourcc: DrmFourcc) -> Option<&BTreeSet<Modifier>> {
        self.planes[self.primary_plane_index]
            .formats
            .get(&fourcc)
            .map(|format| &format.modifiers)
    }

    pub fn cursor_plane(&self) -> Option<&Plane> {
        self.cursor_plane_index.map(|index| &self.planes[index])
    }

    pub(super) fn overlay_planes(&self) -> impl Iterator<Item = &Plane> {
        self.overlay_plane_indices
            .iter()
            .map(|&index| &self.planes[index])
    }

    /// The connector was already lit on this CRTC with its preferred mode when it was probed,
    /// so the first frame only has to replace the primary plane. Anything else needs a full modeset.
    fn inherits_live_crtc(&self) -> bool {
        self.connector
            .preferred_mode
            .is_some_and(|mode| self.inherits_live_crtc_mode(mode))
    }

    /// The connector was already lit on this CRTC with `mode` when it was probed, so the
    /// first frame only has to replace the primary plane. Anything else needs a full modeset.
    fn inherits_live_crtc_mode(&self, mode: Mode) -> bool {
        self.crtc.active
            && self.connector.current_crtc == Some(self.crtc.handle)
            && !self.connector.link_status_is_bad()
            && self
                .crtc
                .current_mode
                .is_some_and(|current| same_drm_mode(&current, &mode))
    }
}

/// One connector's CRTC choices: the CRTC it is routed to now, and every CRTC its
/// encoders can drive.
struct CrtcChoice<H> {
    current: Option<H>,
    candidates: Vec<H>,
}

/// Give each connector a CRTC of its own. A connector keeps its current CRTC unless
/// another connector can only be placed by moving it; no connector is left without a
/// CRTC when an assignment that serves it exists.
fn assign_crtcs<H: Copy + Ord>(choices: &[CrtcChoice<H>]) -> Vec<Option<H>> {
    fn place<H: Copy + Ord>(
        index: usize,
        choices: &[CrtcChoice<H>],
        assigned: &mut [Option<H>],
        owners: &mut BTreeMap<H, usize>,
        visited: &mut BTreeSet<H>,
    ) -> bool {
        let candidates = &choices[index].candidates;
        let free = candidates
            .iter()
            .copied()
            .find(|candidate| !owners.contains_key(candidate));
        if let Some(free) = free {
            owners.insert(free, index);
            assigned[index] = Some(free);
            return true;
        }
        for &candidate in candidates {
            if !visited.insert(candidate) {
                continue;
            }
            let Some(owner) = owners.get(&candidate).copied() else {
                continue;
            };
            if place(owner, choices, assigned, owners, visited) {
                owners.insert(candidate, index);
                assigned[index] = Some(candidate);
                return true;
            }
        }
        false
    }

    let mut assigned = vec![None; choices.len()];
    let mut owners = BTreeMap::new();
    for (index, choice) in choices.iter().enumerate() {
        let Some(current) = choice.current else {
            continue;
        };
        if choice.candidates.contains(&current) && !owners.contains_key(&current) {
            owners.insert(current, index);
            assigned[index] = Some(current);
        }
    }
    let mut remaining: Vec<usize> = (0..choices.len())
        .filter(|index| assigned[*index].is_none())
        .collect();
    remaining.sort_by_key(|index| choices[*index].candidates.len());
    for index in remaining {
        place(index, choices, &mut assigned, &mut owners, &mut BTreeSet::new());
    }
    assigned
}

/// CRTCs outside `keep` that are still active, have a connector routed to them, or still
/// have a plane attached.
fn active_or_routed_crtcs_excluding(
    crtcs: &BTreeMap<CrtcId, Crtc>,
    connectors: &BTreeMap<ConnectorId, Connector>,
    planes: &BTreeMap<PlaneId, Plane>,
    keep: &BTreeSet<CrtcId>,
) -> BTreeSet<CrtcId> {
    crtcs
        .iter()
        .filter(|(handle, crtc)| {
            !keep.contains(handle)
                && (crtc.active
                    || connectors
                        .values()
                        .any(|connector| connector.current_crtc == Some(**handle))
                    || planes
                        .values()
                        .any(|plane| plane.crtc_handle == Some(**handle)))
        })
        .map(|(handle, _)| *handle)
        .collect()
}

/// CRTCs to switch off before the selected outputs are programmed: unused active/routed
/// CRTCs, the CRTC of every output that needs a full modeset, and the CRTC a moved
/// connector leaves behind. A CRTC whose live pipeline an output inherits, or that belongs
/// to an existing output outside `free_crtcs`, is never in the set.
fn crtcs_to_reset(
    selected: &[ConnectorInUse],
    free_crtcs: &BTreeMap<CrtcId, Crtc>,
    connectors: &BTreeMap<ConnectorId, Connector>,
    planes: &BTreeMap<PlaneId, Plane>,
) -> BTreeSet<CrtcId> {
    let inherited: BTreeSet<_> = selected
        .iter()
        .filter(|in_use| in_use.inherits_live_crtc())
        .map(|in_use| in_use.crtc.handle)
        .collect();
    let selected_crtcs: BTreeSet<_> = selected.iter().map(|in_use| in_use.crtc.handle).collect();
    let mut reset =
        active_or_routed_crtcs_excluding(free_crtcs, connectors, planes, &selected_crtcs);
    for in_use in selected
        .iter()
        .filter(|in_use| !in_use.inherits_live_crtc())
    {
        if !inherited.contains(&in_use.crtc.handle) {
            reset.insert(in_use.crtc.handle);
        }
        if let Some(current) = in_use.connector.current_crtc {
            if !inherited.contains(&current) {
                reset.insert(current);
            }
        }
    }
    reset.retain(|crtc| free_crtcs.contains_key(crtc));
    reset
}

/// Build an atomic commit request that disables every CRTC in `reset`, unroutes
/// connectors pointing at them, and detaches planes bound to them.
fn build_crtc_reset_request(
    reset: &BTreeSet<CrtcId>,
    crtcs: &BTreeMap<CrtcId, Crtc>,
    connectors: &BTreeMap<ConnectorId, Connector>,
    planes: &BTreeMap<PlaneId, Plane>,
) -> AtomicReq {
    let mut changes = AtomicReq::new();
    for handle in reset {
        let Some(crtc) = crtcs.get(handle) else {
            continue;
        };
        if let Some(active_prop) = crtc.active_prop {
            changes.set(crtc.handle, active_prop, 0u64);
        }
        if let Some(mode_id_prop) = crtc.mode_id_prop {
            changes.set(crtc.handle, mode_id_prop, 0u64);
        }
    }
    for connector in connectors.values() {
        let routed = connector
            .current_crtc
            .is_some_and(|crtc| reset.contains(&crtc));
        if let (true, Some(crtc_id_prop)) = (routed, connector.crtc_id_prop) {
            changes.set(connector.handler, crtc_id_prop, None::<CrtcId>);
        }
    }
    for plane in planes.values() {
        if plane.crtc_handle.is_some_and(|crtc| reset.contains(&crtc)) {
            detach_plane(&mut changes, plane.handle, plane.fb_id, plane.crtc_id);
        }
    }
    changes
}

/// Update cached `DrmResources` maps after a successful CRTC-disable atomic commit so
/// subsequent output initialization does not see stale active/routed/plane state.
fn mark_crtcs_disabled_in_resources(
    crtcs: &mut BTreeMap<CrtcId, Crtc>,
    connectors: &mut BTreeMap<ConnectorId, Connector>,
    planes: &mut BTreeMap<PlaneId, Plane>,
    disabled: &BTreeSet<CrtcId>,
) {
    for handle in disabled {
        if let Some(crtc) = crtcs.get_mut(handle) {
            crtc.active = false;
            crtc.current_mode = None;
        }
    }
    for connector in connectors.values_mut() {
        if connector
            .current_crtc
            .is_some_and(|crtc| disabled.contains(&crtc))
        {
            connector.current_crtc = None;
        }
    }
    for plane in planes.values_mut() {
        if plane
            .crtc_handle
            .is_some_and(|crtc| disabled.contains(&crtc))
        {
            plane.crtc_handle = None;
        }
    }
}

struct RestoreModesetTarget<'a> {
    in_use: &'a ConnectorInUse,
    mode_blob_id: u64,
    fb: FbId,
    size: (u16, u16),
    fb_size: (u32, u32),
    max_bpc: Option<ScanoutMaxBpc>,
}

fn append_modeset_request(
    changes: &mut AtomicReq,
    in_use: &ConnectorInUse,
    mode_blob_id: u64,
    fb: FbId,
    (width, height): (u16, u16),
    (fb_width, fb_height): (u32, u32),
    max_bpc: Option<ScanoutMaxBpc>,
) {
    let (plane, _) = in_use.primary_plane();
    if let Some(active_prop) = in_use.crtc.active_prop {
        changes.set(in_use.crtc.handle, active_prop, 1u64);
    }
    if let Some(mode_id_prop) = in_use.crtc.mode_id_prop {
        changes.set(in_use.crtc.handle, mode_id_prop, mode_blob_id);
    }
    if let Some(crtc_id_prop) = in_use.connector.crtc_id_prop {
        changes.set(in_use.connector.handler, crtc_id_prop, Some(in_use.crtc.handle));
    }
    changes.set(plane.handle, plane.fb_id, Some(fb));
    changes.set(plane.handle, plane.crtc_id, Some(in_use.crtc.handle));
    append_primary_plane_geometry(
        changes,
        plane.commit_props(),
        primary_plane_geometry_scaled(
            u64::from(fb_width),
            u64::from(fb_height),
            u64::from(width),
            u64::from(height),
        ),
    );
    if let Some(property) = plane.in_fence_fd {
        changes.set(plane.handle, property, -1i64);
    }
    if let Some(property) = plane.fb_damage_clips {
        changes.set(plane.handle, property, 0u64);
    }
    if let Some(property) = plane.color_pipelines.prop {
        changes.set(plane.handle, property, 0u64);
    }
    for extra in &in_use.planes {
        if extra.handle == plane.handle {
            continue;
        }
        detach_plane(changes, extra.handle, extra.fb_id, extra.crtc_id);
    }
    if let Some(setting) = max_bpc {
        changes.set(setting.connector, setting.property, setting.bits);
    }
    if let Some((prop, good)) = in_use.connector.link_status_reset() {
        changes.set(in_use.connector.handler, prop, good);
    }
}

/// Build a combined multi-CRTC restore `AtomicReq` in exact overwrite order:
/// 1. `build_crtc_reset_request(disabled_crtcs, crtcs, connectors, planes)` (switches off unused/disabled CRTCs),
/// 2. unroute (`CRTC_ID = None`) every connector in `connectors` whose `current_crtc` is in `restored_crtcs`
///    and whose `handler` is NOT in `restored_connectors` (prevents EINVAL from foreign connectors left on a restored CRTC),
/// 3. detach every foreign plane in `planes` whose `crtc_handle` is in `restored_crtcs`
///    and whose `handle` is NOT in that CRTC's `in_use.planes`,
/// 4. append `append_modeset_request` for every target in `restored` (overwriting any prior clear on restored objects).
fn build_multi_crtc_restore_request(
    crtcs: &BTreeMap<CrtcId, Crtc>,
    connectors: &BTreeMap<ConnectorId, Connector>,
    planes: &BTreeMap<PlaneId, Plane>,
    disabled_crtcs: &BTreeSet<CrtcId>,
    restored: &[RestoreModesetTarget<'_>],
) -> AtomicReq {
    let mut changes = build_crtc_reset_request(disabled_crtcs, crtcs, connectors, planes);
    let restored_crtcs: BTreeSet<CrtcId> = restored
        .iter()
        .map(|target| target.in_use.crtc.handle)
        .collect();
    let restored_connectors: BTreeSet<ConnectorId> = restored
        .iter()
        .map(|target| target.in_use.connector.handler)
        .collect();
    let restored_owned_planes: BTreeMap<CrtcId, HashSet<PlaneId>> = restored
        .iter()
        .map(|target| {
            (
                target.in_use.crtc.handle,
                target
                    .in_use
                    .planes
                    .iter()
                    .map(|plane| plane.handle)
                    .collect(),
            )
        })
        .collect();
    for connector in connectors.values() {
        let foreign_on_restored = connector
            .current_crtc
            .is_some_and(|crtc| restored_crtcs.contains(&crtc))
            && !restored_connectors.contains(&connector.handler);
        if let (true, Some(crtc_id_prop)) = (foreign_on_restored, connector.crtc_id_prop) {
            changes.set(connector.handler, crtc_id_prop, None::<CrtcId>);
        }
    }
    for plane in planes.values() {
        let Some(crtc_handle) = plane.crtc_handle else {
            continue;
        };
        if let Some(owned) = restored_owned_planes.get(&crtc_handle) {
            if !owned.contains(&plane.handle) {
                detach_plane(&mut changes, plane.handle, plane.fb_id, plane.crtc_id);
            }
        }
    }
    for target in restored {
        append_modeset_request(
            &mut changes,
            target.in_use,
            target.mode_blob_id,
            target.fb,
            target.size,
            target.fb_size,
            target.max_bpc,
        );
    }
    changes
}

/// CRTCs that must be switched off via a blocking `ALLOW_MODESET` reset commit before
/// deferred per-output `PendingModeset` frames run:
/// - any unused/disabled CRTC in `crtcs` (not in `restored_crtcs`) that is currently active, routed, or has attached planes
///   (reusing `active_or_routed_crtcs_excluding`);
/// - any restored CRTC whose connector is currently routed to a DIFFERENT CRTC in `connectors`,
///   or that currently has a DIFFERENT connector routed to it, or foreign planes attached (preventing cross-CRTC EINVAL on per-output commits).
fn restore_crtcs_to_reset(
    crtcs: &BTreeMap<CrtcId, Crtc>,
    connectors: &BTreeMap<ConnectorId, Connector>,
    planes: &BTreeMap<PlaneId, Plane>,
    restored_assignments: &[(CrtcId, ConnectorId)],
    restored_owned_planes: &BTreeMap<CrtcId, HashSet<PlaneId>>,
) -> BTreeSet<CrtcId> {
    let restored_crtcs: BTreeSet<CrtcId> =
        restored_assignments.iter().map(|(crtc, _)| *crtc).collect();
    let restored_by_crtc: BTreeMap<CrtcId, ConnectorId> =
        restored_assignments.iter().copied().collect();
    let mut reset = active_or_routed_crtcs_excluding(crtcs, connectors, planes, &restored_crtcs);
    for &(restored_crtc, restored_connector) in restored_assignments {
        if let Some(current) = connectors
            .get(&restored_connector)
            .and_then(|c| c.current_crtc)
        {
            if current != restored_crtc {
                reset.insert(restored_crtc);
                if crtcs.contains_key(&current) {
                    reset.insert(current);
                }
            }
        }
    }
    for connector in connectors.values() {
        let Some(crtc) = connector.current_crtc else {
            continue;
        };
        if let Some(&expected_connector) = restored_by_crtc.get(&crtc) {
            if connector.handler != expected_connector {
                reset.insert(crtc);
            }
        }
    }
    for plane in planes.values() {
        let Some(crtc) = plane.crtc_handle else {
            continue;
        };
        if restored_crtcs.contains(&crtc)
            && restored_owned_planes
                .get(&crtc)
                .is_none_or(|owned| !owned.contains(&plane.handle))
        {
            reset.insert(crtc);
        }
    }
    reset
}

/// Return `(handle, fb_id, crtc_id)` for every non-primary plane in `in_use.planes`,
/// optionally including the claimed cursor plane.
fn stale_non_primary_planes(
    in_use: &ConnectorInUse,
    include_cursor: bool,
) -> Vec<(PlaneId, PropId, PropId)> {
    let primary_handle = in_use.planes[in_use.primary_plane_index].handle;
    let cursor_handle = in_use.cursor_plane().map(|plane| plane.handle);
    in_use
        .planes
        .iter()
        .filter(|plane| {
            plane.handle != primary_handle
                && (include_cursor || Some(plane.handle) != cursor_handle)
        })
        .map(|plane| (plane.handle, plane.fb_id, plane.crtc_id))
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Copy)]
#[repr(transparent)]
pub struct Modifier(pub u64);

impl Modifier {
    pub const INVALID: Self = Self(0x00ff_ffff_ffff_ffff);
    pub const LINEAR: Self = Self(0);
    pub const ZERO: Self = Self(0);

    pub fn as_u64(&self) -> u64 {
        self.0
    }

    pub fn low(&self) -> u32 {
        (self.0 & 0xFFFF_FFFF) as u32
    }

    pub fn high(&self) -> u32 {
        (self.0 >> 32) as u32
    }
}

#[derive(Clone, Debug)]
pub struct PlaneFormat {
    format: Format,
    modifiers: BTreeSet<Modifier>,
}

#[derive(Debug)]
pub struct InFormat {
    format: DrmFourcc,
    modifiers: BTreeSet<Modifier>,
}

impl Drm {
    pub(crate) fn renderer(&self) -> &dyn Renderer {
        self.renderer.as_ref()
    }

    pub(crate) fn renderer_mut(&mut self) -> &mut dyn Renderer {
        self.renderer.as_mut()
    }

    pub(crate) fn bind_context(&self) {
        self.renderer.make_current();
    }

    pub(crate) fn invalidate_cached_textures(
        &mut self,
        dmabufs: &[crate::dmabuf::DmaBufId],
        shms: &[crate::render::ShmTextureKey],
    ) {
        if dmabufs.is_empty() && shms.is_empty() {
            return;
        }
        self.renderer.make_current();
        for &id in dmabufs {
            self.renderer.invalidate_dmabuf(id);
        }
        for &key in shms {
            self.renderer.invalidate_shm(key);
        }
    }

    pub(crate) fn forget_seat_cursor(&mut self, seat: SeatId) {
        if !seat_cursor_cache_has_seat(&self.seat_cursor_textures, seat) {
            return;
        }
        // A GLES texture must be deleted with this device's context current
        // (`requires_device_context_on_drop`); this runs from IPC, reload or a
        // binding, where no context is current.
        self.bind_context();
        seat_cursor_cache_drop_seat(&mut self.seat_cursor_textures, seat);
    }

    fn output(&self, drm_crtc_id: u32) -> Option<&DrmOutput> {
        self.outputs.get(&drm_crtc_id)
    }

    pub(crate) fn output_is_waiting_for_flip(&self, drm_crtc_id: u32) -> bool {
        self.output(drm_crtc_id)
            .is_some_and(|output| output.pipeline.is_waiting_for_flip())
    }

    fn output_mut(&mut self, drm_crtc_id: u32) -> Option<&mut DrmOutput> {
        self.outputs.get_mut(&drm_crtc_id)
    }

    pub(crate) fn force_full_redraw(&mut self, drm_crtc_id: u32) {
        if let Some(output) = self.output_mut(drm_crtc_id) {
            output.pipeline.set_force_full_redraw(true);
        }
    }

    pub fn output_connector_in_use(&self, drm_crtc_id: u32) -> Option<&ConnectorInUse> {
        self.output(drm_crtc_id).map(|output| &output.in_use)
    }

    pub fn current_output_mode(&self, drm_crtc_id: u32) -> Option<OutputMode> {
        self.output(drm_crtc_id)
            .map(|output| output.configured_mode.clone())
    }

    pub fn output_gamma_size(&self, drm_crtc_id: u32) -> u32 {
        self.output(drm_crtc_id)
            .map(|output| output.in_use.crtc.color.gamma_lut_size)
            .unwrap_or(0)
    }

    pub fn output_supports_ctm(&self, drm_crtc_id: u32) -> bool {
        self.output(drm_crtc_id)
            .is_some_and(|output| output.in_use.crtc.color.ctm.is_some())
    }

    pub fn output_vrr_capable(&self, drm_crtc_id: u32) -> bool {
        self.output(drm_crtc_id)
            .is_some_and(|output| output.in_use.connector.vrr_capable)
    }

    pub fn output_vrr_enabled(&self, drm_crtc_id: u32) -> bool {
        self.output(drm_crtc_id)
            .is_some_and(|output| output.in_use.crtc.vrr_enabled)
    }

    pub fn output_vrr_range(
        &self,
        drm_crtc_id: u32,
    ) -> Option<crate::scheduler::frame_clock::VrrRange> {
        let output = self.output(drm_crtc_id)?;
        let current_refresh_millihz = self
            .current_output_mode(drm_crtc_id)?
            .refresh_millihz
            .max(0) as u32;
        let edid = output.in_use.connector.edid.as_ref()?;
        use edid_rs::MonitorDescriptor;
        edid.descriptors.0.iter().find_map(|desc| match desc {
            MonitorDescriptor::RangeLimits { vertical_rate, .. } => {
                let min_refresh_millihz = u32::from(vertical_rate.0).saturating_mul(1000);
                let max_refresh_millihz =
                    current_refresh_millihz.min(u32::from(vertical_rate.1).saturating_mul(1000));
                (min_refresh_millihz > 0 && max_refresh_millihz >= min_refresh_millihz).then_some(
                    crate::scheduler::frame_clock::VrrRange {
                        min_refresh_millihz,
                        max_refresh_millihz,
                    },
                )
            }
            _ => None,
        })
    }

    pub fn set_output_vrr_enabled(
        &mut self,
        drm_crtc_id: u32,
        enabled: bool,
    ) -> std::io::Result<()> {
        let Some(output) = self.output_mut(drm_crtc_id) else {
            return Err(std::io::Error::new(std::io::ErrorKind::NotFound, "missing DRM output"));
        };
        if !output.in_use.connector.vrr_capable {
            if enabled {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    "output does not support VRR",
                ));
            }
            output.in_use.crtc.vrr_enabled = false;
            return Ok(());
        }
        if output.in_use.crtc.vrr_enabled_prop.is_none() {
            if enabled {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    "CRTC does not expose VRR_ENABLED",
                ));
            }
            output.in_use.crtc.vrr_enabled = false;
            return Ok(());
        }
        output.in_use.crtc.vrr_enabled = enabled;
        Ok(())
    }

    pub fn set_output_gamma_lut(
        &mut self,
        drm_crtc_id: u32,
        lut: Option<Vec<u16>>,
    ) -> std::io::Result<()> {
        let Some(output) = self.output_mut(drm_crtc_id) else {
            return Err(std::io::Error::new(std::io::ErrorKind::NotFound, "missing DRM output"));
        };
        let expected_len = output.in_use.crtc.color.gamma_lut_size as usize * 3;
        if expected_len == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "output does not support gamma LUTs",
            ));
        }
        if let Some(lut) = lut.as_ref() {
            if lut.len() != expected_len {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "gamma LUT length does not match advertised ramp size",
                ));
            }
        }
        if output.color_state.gamma_lut == lut {
            return Ok(());
        }
        output.color_state.gamma_lut = lut;
        output.color_state.gamma_dirty = true;
        Ok(())
    }

    pub fn set_output_ctm(
        &mut self,
        drm_crtc_id: u32,
        ctm: Option<ColorTransformMatrix>,
    ) -> std::io::Result<()> {
        let Some(output) = self.output_mut(drm_crtc_id) else {
            return Err(std::io::Error::new(std::io::ErrorKind::NotFound, "missing DRM output"));
        };
        if output.in_use.crtc.color.ctm.is_none() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "output does not support CTM",
            ));
        }
        if output.color_state.ctm == ctm {
            return Ok(());
        }
        output.color_state.ctm = ctm;
        output.color_state.ctm_dirty = true;
        Ok(())
    }

    /// Queues or probes the PQ infoframe. `None` leaves HDR on the next commit by writing
    /// blob 0. Returns the outcome (`Accepted` if queued state changed).
    pub fn set_output_hdr(
        &mut self,
        drm_crtc_id: u32,
        metadata: Option<[u8; 32]>,
        session_active: bool,
    ) -> HdrSetOutcome {
        let Some(output) = self.outputs.get(&drm_crtc_id) else {
            return HdrSetOutcome::Unchanged;
        };
        if output.desired_hdr == metadata {
            return HdrSetOutcome::Unchanged;
        }
        let Some(bytes) = metadata else {
            self.outputs.get_mut(&drm_crtc_id).unwrap().desired_hdr = None;
            return HdrSetOutcome::Accepted;
        };
        if !session_active {
            return HdrSetOutcome::Deferred;
        }
        let (hdr_props, drm_mode, already_ten_bit) = {
            let output = self.outputs.get(&drm_crtc_id).unwrap();
            let already_ten_bit = output
                .staged_mode
                .as_ref()
                .map(|m| &m.buffers[0])
                .unwrap_or_else(|| output.render_buffer())
                .bo
                .dmabuf()
                .is_some_and(|d| is_ten_bit_scanout_fourcc(d.format.drm));
            (output.in_use.connector.hdr, output.drm_mode, already_ten_bit)
        };
        let Some(hdr_props) = hdr_props else {
            self.note_hdr_rejected(
                drm_crtc_id,
                "connector is missing Colorspace or HDR_OUTPUT_METADATA",
            );
            return HdrSetOutcome::Rejected;
        };
        if already_ten_bit {
            let (fb, mode_size, fb_size, max_bpc, existing_mode_blob_id, connector_handler) = {
                let output = self.outputs.get(&drm_crtc_id).unwrap();
                let (fb, mode_size, fb_size, max_bpc, existing_mode_blob_id) =
                    if let Some(staged) = output.staged_mode.as_ref() {
                        let buf = &staged.buffers[0];
                        (
                            buf.drm_fb.id(),
                            staged.drm_mode.size(),
                            (buf.width.max(0) as u32, buf.height.max(0) as u32),
                            staged.scanout_max_bpc,
                            Some(staged.mode_blob_id),
                        )
                    } else {
                        let buf = output.render_buffer();
                        (
                            buf.drm_fb.id(),
                            output.drm_mode.size(),
                            (buf.width.max(0) as u32, buf.height.max(0) as u32),
                            output.scanout_max_bpc,
                            output
                                .pending_modeset
                                .and_then(|p| p.crtc)
                                .map(|c| c.mode_blob_id)
                                .or(output.in_use.crtc.owned_mode_blob_id),
                        )
                    };
                (
                    fb,
                    mode_size,
                    fb_size,
                    max_bpc,
                    existing_mode_blob_id,
                    output.in_use.connector.handler,
                )
            };
            let mut temp_mode_blob_guard = None;
            let mode_blob_id = match existing_mode_blob_id {
                Some(id) => id,
                None => {
                    let id = match self
                        .fd
                        .kms()
                        .create_blob_typed(drm_mode.raw())
                        .map(|id| u64::from(id.raw()))
                    {
                        Ok(id) => id,
                        Err(err) => {
                            if matches!(err.raw_os_error(), Some(libc::EACCES | libc::EPERM)) {
                                log::debug!("HDR TEST_ONLY mode blob deferred: {err}");
                                return HdrSetOutcome::Deferred;
                            }
                            self.note_hdr_rejected(
                                drm_crtc_id,
                                &format!("HDR TEST_ONLY mode blob failed: {err}"),
                            );
                            return HdrSetOutcome::Rejected;
                        }
                    };
                    temp_mode_blob_guard = Some(PropertyBlobGuard::new(self.fd.clone(), id));
                    id
                }
            };
            let hdr_blob_id = match self
                .fd
                .kms()
                .create_blob(&bytes)
                .map(|id| u64::from(id.raw()))
            {
                Ok(id) => id,
                Err(err) => {
                    drop(temp_mode_blob_guard);
                    if matches!(err.raw_os_error(), Some(libc::EACCES | libc::EPERM)) {
                        log::debug!("HDR TEST_ONLY metadata blob deferred: {err}");
                        return HdrSetOutcome::Deferred;
                    }
                    self.note_hdr_rejected(
                        drm_crtc_id,
                        &format!("HDR TEST_ONLY metadata blob failed: {err}"),
                    );
                    return HdrSetOutcome::Rejected;
                }
            };
            let hdr_blob_guard = PropertyBlobGuard::new(self.fd.clone(), hdr_blob_id);
            let mut changes = {
                let output = self.outputs.get(&drm_crtc_id).unwrap();
                Self::modeset_request(output, mode_blob_id, fb, mode_size, fb_size, max_bpc)
            };
            changes.set(connector_handler, hdr_props.colorspace, hdr_props.bt2020_rgb);
            changes.set(connector_handler, hdr_props.metadata, hdr_blob_id);
            let test_result = self.fd.kms().atomic_commit(
                &changes,
                AtomicCommitFlags::ALLOW_MODESET | AtomicCommitFlags::TEST_ONLY,
                0,
            );
            drop(hdr_blob_guard);
            drop(temp_mode_blob_guard);
            match test_result {
                Ok(()) => {
                    self.outputs.get_mut(&drm_crtc_id).unwrap().desired_hdr = Some(bytes);
                    HdrSetOutcome::Accepted
                }
                Err(err) if matches!(err.raw_os_error(), Some(libc::EACCES | libc::EPERM)) => {
                    log::debug!("HDR TEST_ONLY deferred: {err}");
                    HdrSetOutcome::Deferred
                }
                Err(err) => {
                    self.note_hdr_rejected(drm_crtc_id, &format!("TEST_ONLY rejected HDR: {err}"));
                    HdrSetOutcome::Rejected
                }
            }
        } else {
            let (fourcc, active_fb_size) = {
                let output = self.outputs.get(&drm_crtc_id).unwrap();
                let ten_bit_allowed = output
                    .in_use
                    .connector
                    .max_bpc
                    .is_none_or(|r| r.includes(10));
                let fourcc = preferred_scanout_fourcc(ten_bit_allowed, |fourcc| {
                    renderer_render_modifiers(self.renderer.as_ref(), fourcc)
                        .zip(output.in_use.primary_plane_modifiers(fourcc))
                        .is_some_and(|(rm, pm)| !intersect_scanout_modifiers(rm, pm).is_empty())
                });
                let buf = output
                    .staged_mode
                    .as_ref()
                    .map(|m| &m.buffers[0])
                    .unwrap_or_else(|| output.render_buffer());
                (fourcc, (buf.width.max(0) as u32, buf.height.max(0) as u32))
            };
            if !is_ten_bit_scanout_fourcc(fourcc) {
                self.note_hdr_rejected(drm_crtc_id, "no 10-bit scanout format available");
                return HdrSetOutcome::Rejected;
            }
            let (crtc_w, crtc_h) = drm_mode.size();
            let crtc_fb_size = (u32::from(crtc_w), u32::from(crtc_h));
            match self.prepare_output_mode_with_fourcc(
                drm_crtc_id,
                drm_mode,
                fourcc,
                Some(&bytes),
                active_fb_size,
            ) {
                Err(PrepareModeError::PermissionDenied(err)) => {
                    log::debug!("HDR 10-bit reallocation deferred: {err}");
                    HdrSetOutcome::Deferred
                }
                Err(PrepareModeError::Other(_)) if active_fb_size != crtc_fb_size => {
                    match self.prepare_output_mode_with_fourcc(
                        drm_crtc_id,
                        drm_mode,
                        fourcc,
                        Some(&bytes),
                        crtc_fb_size,
                    ) {
                        Err(PrepareModeError::PermissionDenied(err)) => {
                            log::debug!("HDR 10-bit reallocation deferred: {err}");
                            HdrSetOutcome::Deferred
                        }
                        Err(PrepareModeError::Other(err)) => {
                            self.note_hdr_rejected(drm_crtc_id, &err);
                            HdrSetOutcome::Rejected
                        }
                        Ok(prepared) => {
                            self.outputs
                                .get_mut(&drm_crtc_id)
                                .unwrap()
                                .hw_kms_rejected_probe = Some((drm_mode, fourcc, active_fb_size));
                            self.stage_output_mode(drm_crtc_id, prepared);
                            self.outputs.get_mut(&drm_crtc_id).unwrap().desired_hdr = Some(bytes);
                            HdrSetOutcome::Accepted
                        }
                    }
                }
                Err(PrepareModeError::Other(err)) => {
                    self.note_hdr_rejected(drm_crtc_id, &err);
                    HdrSetOutcome::Rejected
                }
                Ok(prepared) => {
                    self.stage_output_mode(drm_crtc_id, prepared);
                    self.outputs.get_mut(&drm_crtc_id).unwrap().desired_hdr = Some(bytes);
                    HdrSetOutcome::Accepted
                }
            }
        }
    }

    /// False after startup or runtime KMS rejected HDR.
    pub fn hdr_kms_available(&self, drm_crtc_id: u32) -> bool {
        self.output(drm_crtc_id)
            .is_none_or(|output| !output.hdr_kms_rejected)
    }

    pub fn clear_hdr_kms_rejected(&mut self, drm_crtc_id: u32) {
        if let Some(output) = self.output_mut(drm_crtc_id) {
            output.hdr_kms_rejected = false;
        }
    }

    fn note_hdr_rejected(&mut self, drm_crtc_id: u32, log_reason: &str) {
        let blob_to_destroy = {
            let Some(output) = self.output_mut(drm_crtc_id) else {
                return;
            };
            let was_rejected = output.hdr_kms_rejected;
            output.hdr_kms_rejected = true;
            output.desired_hdr = None;
            if !was_rejected {
                log::warn!("output {}: {log_reason}", output.output_name());
            }
            output.held_hdr_blob.take().map(|blob| blob.id)
        };
        if let Some(blob_id) = blob_to_destroy {
            self.fd.destroy_blob_u64(blob_id);
        }
    }

    /// Queues the connector `content type` value.
    pub fn set_output_content_type(&mut self, drm_crtc_id: u32, value: u64) {
        if let Some(output) = self.output_mut(drm_crtc_id) {
            output.desired_content_type = value;
        }
    }

    /// When the pending `content type` write of this output may happen.
    fn output_content_type_write(&self, drm_crtc_id: u32, now: Instant) -> ContentTypeWrite {
        self.output(drm_crtc_id)
            .map_or(ContentTypeWrite::Idle, |output| output.content_type_write(now))
    }

    fn note_content_type_rejected(&mut self, drm_crtc_id: u32) {
        if let Some(output) = self.output_mut(drm_crtc_id) {
            if !output.content_type_rejected {
                log::warn!(
                    "output {}: the driver rejected the connector content type; it is no longer set",
                    output.output_name()
                );
            }
            output.content_type_rejected = true;
        }
    }

    fn append_output_color_changes(
        &mut self,
        drm_crtc_id: u32,
        changes: &mut AtomicReq,
        include_hdr: bool,
        include_content_type: bool,
        now: Instant,
    ) -> std::io::Result<PendingColorBlobs> {
        let Some(output) = self.output(drm_crtc_id) else {
            return Err(std::io::Error::new(std::io::ErrorKind::NotFound, "missing DRM output"));
        };
        let crtc_handle = output.in_use.crtc.handle;
        let color_props = output.in_use.crtc.color.clone();
        let gamma_dirty = output.color_state.gamma_dirty;
        let degamma_dirty = output.color_state.degamma_dirty;
        let ctm_dirty = output.color_state.ctm_dirty;
        let gamma_lut = output.color_state.gamma_lut.clone();
        let ctm = output.color_state.ctm;

        let mut pending = PendingColorBlobs::default();

        if gamma_dirty {
            let Some(property) = color_props.gamma_lut else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    "output does not support gamma LUTs",
                ));
            };
            match gamma_lut.as_ref() {
                Some(gamma_lut) => {
                    let lut = gamma_lut
                        .chunks_exact(3)
                        .map(|entry| ColorLut {
                            red: entry[0],
                            green: entry[1],
                            blue: entry[2],
                            reserved: 0,
                        })
                        .collect::<Vec<_>>();
                    let blob_id = self
                        .fd
                        .kms()
                        .create_blob_slice(&lut)
                        .map(|id| u64::from(id.raw()))?;
                    pending.gamma_blob = Some(PropertyBlobGuard::new(self.fd.clone(), blob_id));
                    changes.set(crtc_handle, property, blob_id);
                }
                None => {
                    changes.set(crtc_handle, property, 0u64);
                }
            }
        }

        if degamma_dirty {
            if let Some(property) = color_props.degamma_lut {
                changes.set(crtc_handle, property, 0u64);
                pending.degamma_applied = true;
            }
        }

        if ctm_dirty {
            let Some(property) = color_props.ctm else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    "output does not support CTM",
                ));
            };
            match ctm {
                Some(ctm) => {
                    let mut raw = ColorCtm { matrix: [0; 9] };
                    for (index, value) in ctm.values.into_iter().enumerate() {
                        raw.matrix[index] = color_matrix_fixed_point(value);
                    }
                    let blob_id = self
                        .fd
                        .kms()
                        .create_blob_typed(&raw)
                        .map(|id| u64::from(id.raw()))?;
                    pending.ctm_blob = Some(PropertyBlobGuard::new(self.fd.clone(), blob_id));
                    changes.set(crtc_handle, property, blob_id);
                }
                None => {
                    changes.set(crtc_handle, property, 0u64);
                }
            }
        }

        if include_hdr {
            self.append_hdr_metadata(drm_crtc_id, changes, &mut pending)?;
        }
        if include_content_type {
            if let Some(output) = self.output(drm_crtc_id) {
                if let (Some(value), Some(property)) =
                    (output.content_type_update(now), output.in_use.connector.content_type_prop)
                {
                    changes.set(output.in_use.connector.handler, property, value);
                    pending.content_type_applied = Some(value);
                }
            }
        }
        Ok(pending)
    }

    /// Programs `Colorspace` and `HDR_OUTPUT_METADATA` when the desired HDR state
    /// differs from the last successful commit. The first SDR commit after startup or
    /// VT restore normalizes `Colorspace=Default` and `HDR_OUTPUT_METADATA=0` when the
    /// connector exposes HDR properties. Leaving HDR writes blob 0, never an SDR infoframe.
    fn append_hdr_metadata(
        &mut self,
        drm_crtc_id: u32,
        changes: &mut AtomicReq,
        pending: &mut PendingColorBlobs,
    ) -> std::io::Result<()> {
        let (update, properties, connector, held) = {
            let Some(output) = self.output(drm_crtc_id) else {
                return Ok(());
            };
            (
                output.hdr_update(),
                output.in_use.connector.hdr,
                output.in_use.connector.handler,
                output.held_hdr_blob,
            )
        };
        let Some(update) = update else {
            return Ok(());
        };
        let Some(properties) = properties else {
            return Ok(());
        };
        match update {
            ProgrammedHdr::Off => {
                changes.set(connector, properties.colorspace, properties.default_colorspace);
                changes.set(connector, properties.metadata, 0u64);
            }
            ProgrammedHdr::On(bytes) => {
                let blob_id = if let Some(id) = reusable_hdr_blob_id(held, bytes) {
                    id
                } else {
                    let blob_id = self
                        .fd
                        .kms()
                        .create_blob(&bytes)
                        .map(|id| u64::from(id.raw()))?;
                    pending.new_hdr_blob = Some(PropertyBlobGuard::new(self.fd.clone(), blob_id));
                    blob_id
                };
                changes.set(connector, properties.colorspace, properties.bt2020_rgb);
                changes.set(connector, properties.metadata, blob_id);
            }
        }
        pending.hdr_applied = Some(update);
        Ok(())
    }

    fn append_output_vrr_change(
        &self,
        drm_crtc_id: u32,
        changes: &mut AtomicReq,
    ) -> std::io::Result<()> {
        let Some(output) = self.output(drm_crtc_id) else {
            return Err(std::io::Error::new(std::io::ErrorKind::NotFound, "missing DRM output"));
        };
        let Some(property) = output.in_use.crtc.vrr_enabled_prop else {
            return Ok(());
        };
        changes.set(output.in_use.crtc.handle, property, output.in_use.crtc.vrr_enabled);
        Ok(())
    }

    fn finish_output_color_commit(&mut self, drm_crtc_id: u32, mut blobs: PendingColorBlobs) {
        if self.output(drm_crtc_id).is_none() {
            return;
        }
        let new_gamma_blob = blobs
            .gamma_blob
            .as_mut()
            .and_then(PropertyBlobGuard::disarm);
        let new_ctm_blob = blobs.ctm_blob.as_mut().and_then(PropertyBlobGuard::disarm);
        let (old_gamma_blob, old_ctm_blob, old_hdr_blob) = {
            let output = self.output_mut(drm_crtc_id).unwrap();
            let (old_gamma_blob, old_ctm_blob) = output.color_state.apply_committed_color_blobs(
                new_gamma_blob,
                new_ctm_blob,
                blobs.degamma_applied,
            );
            let old_hdr_blob = match blobs.hdr_applied {
                Some(applied) => {
                    output.programmed_hdr = Some(applied);
                    match applied {
                        ProgrammedHdr::Off => output.held_hdr_blob.take().map(|blob| blob.id),
                        ProgrammedHdr::On(bytes) => blobs
                            .new_hdr_blob
                            .as_mut()
                            .and_then(PropertyBlobGuard::disarm)
                            .and_then(|blob_id| {
                                std::mem::replace(
                                    &mut output.held_hdr_blob,
                                    Some(HeldHdrBlob { id: blob_id, bytes }),
                                )
                                .map(|old| old.id)
                            }),
                    }
                }
                None => None,
            };
            if let Some(value) = blobs.content_type_applied {
                output.programmed_content_type = Some(value);
                output.last_content_type_write = Some(Instant::now());
            }
            (old_gamma_blob, old_ctm_blob, old_hdr_blob)
        };

        if let Some(blob_id) = old_gamma_blob {
            self.fd.destroy_blob_u64(blob_id);
        }
        if let Some(blob_id) = old_ctm_blob {
            self.fd.destroy_blob_u64(blob_id);
        }
        if let Some(blob_id) = old_hdr_blob {
            self.fd.destroy_blob_u64(blob_id);
        }
    }

    pub fn create_drm(
        fd: OwnedFd,
        device: udev::Device,
        selection: crate::config::RendererSelection,
        color: impl Fn(&str) -> crate::config::OutputColorConfig,
    ) -> Result<Self, String> {
        let drm = DrmFd { fd: Rc::new(fd) };
        set_nonblocking(drm.as_raw_fd()).map_err(|error| format!("set nonblocking: {error}"))?;
        match drm.kms().set_client_cap(ClientCap::UniversalPlanes, true) {
            Ok(()) => log::info!("Enabled DRM client capability: UniversalPlanes"),
            Err(error) => {
                log::warn!("Failed to enable DRM client capability UniversalPlanes: {:?}", error)
            }
        }
        drm.kms()
            .set_client_cap(ClientCap::Atomic, true)
            .map(|()| log::info!("Enabled DRM client capability: Atomic"))
            .map_err(|error| format!("atomic capability: {error}"))?;
        let supports_async_flip = drm
            .kms()
            .get_driver_cap(DriverCap::AtomicAsyncPageFlip)
            .unwrap_or(0)
            == 1;
        log::info!("DRM atomic async page flip capability: {supports_async_flip}");
        match drm
            .kms()
            .set_client_cap(ClientCap::CursorPlaneHotspot, true)
        {
            Ok(()) => log::info!("Enabled DRM client capability: CursorPlaneHotspot"),
            Err(error) => {
                log::warn!("Failed to enable DRM client capability CursorPlaneHotspot: {:?}", error)
            }
        }
        match drm
            .kms()
            .set_client_cap(ClientCap::PlaneColorPipeline, true)
        {
            Ok(()) => log::info!("Enabled DRM client capability: PlaneColorPipeline"),
            Err(error) => {
                log::debug!("DRM client capability PlaneColorPipeline unsupported: {:?}", error)
            }
        }

        let driver: Driver = drm
            .kms()
            .get_driver()
            .map_err(|error| format!("driver: {error}"))?
            .into();
        log::info!(
            "Initializing DRM backend: devnode={:?} driver={} desc={}",
            device.devnode(),
            driver.name,
            driver.desc
        );
        let mut resources = Self::list_resources(&drm)?;
        if !resources_support_display(&resources.crtcs, &resources.connectors) {
            return Err("DRM device has no display CRTCs or connectors".into());
        }
        log::info!(
            "Discovered DRM resources: connectors={} crtcs={} planes={}",
            resources.connectors.len(),
            resources.crtcs.len(),
            resources.planes.len()
        );

        let gbm = GbmDevice::new(&drm).map_err(|error| format!("gbm: {error}"))?;
        let mut renderer = create_renderer(selection, &gbm)?;
        let leases = lease::DrmLeaseManager::default();
        let outputs = Self::init_drm_outputs(
            &drm,
            renderer.as_mut(),
            &gbm,
            &mut resources,
            &BTreeMap::new(),
            &leases,
            &color,
        );
        if outputs.is_empty() {
            log::info!("DRM backend initialized with no connected monitor; waiting for hotplug");
        }

        let allocator = gbm.allocator_fd();
        let supports_syncobj_timeline = allocator
            .kms()
            .get_driver_cap(DriverCap::TimelineSyncObj)
            .unwrap_or(0)
            != 0;
        let supports_syncobj_eventfd =
            supports_syncobj_timeline && probe_syncobj_eventfd_support(&allocator);
        log::info!(
            "probed syncobj timeline support on allocator {}: timeline={supports_syncobj_timeline} eventfd={supports_syncobj_eventfd}",
            gbm.describe_node()
        );

        let mut drm_backend = Self {
            fd: drm,
            device,
            resources,
            outputs,
            single_pixel_textures: Default::default(),
            seat_cursor_textures: BTreeMap::new(),
            capture_targets: Default::default(),
            scanout_fb_cache: ScanoutFbCache::default(),
            renderer,
            gbm,
            driver,
            supports_syncobj_timeline,
            supports_syncobj_eventfd,
            supports_async_flip,
            event_generation: 0,
            scanout_feedback_dirty: false,
            device_lost: false,
            vt_switch_pending: false,
            leases,
        };
        let drm_output_ids = drm_backend.outputs.keys().copied().collect::<Vec<_>>();
        for drm_output_id in drm_output_ids {
            drm_backend.initialize_cursor_plane_slots(drm_output_id);
        }
        Ok(drm_backend)
    }

    pub fn make_output_model(&self, drm_id: DrmId, output_id: OutputId) -> DrmOutputModel {
        DrmOutputModel { drm_id, output_id }
    }

    pub fn make_output_scheduler(
        &self,
        output_id: OutputId,
        startup_hold_until: Option<Instant>,
    ) -> OutputScheduler {
        OutputScheduler::new(output_id).with_startup_hold(startup_hold_until)
    }

    pub fn fd(&self) -> DrmFd {
        self.fd.clone()
    }

    pub(crate) fn max_fb_size(&self) -> (u32, u32) {
        (self.resources.resources.max_width, self.resources.resources.max_height)
    }

    fn desktop_claimed_resources(&self) -> (BTreeSet<CrtcId>, BTreeSet<PlaneId>) {
        let mut crtcs = BTreeSet::new();
        let mut planes = BTreeSet::new();
        for output in self.outputs.values() {
            crtcs.insert(output.in_use.crtc.handle);
            planes.insert(output.in_use.planes[output.in_use.primary_plane_index].handle);
            if let Some(cursor) = output.in_use.cursor_plane() {
                planes.insert(cursor.handle);
            }
        }
        (crtcs, planes)
    }

    fn revoke_kms_lease(fd: &DrmFd, lessee_id: u32) {
        if let Err(err) = fd.revoke_lease(lessee_id) {
            match err.raw_os_error() {
                Some(code)
                    if code == libc::ENOENT || code == libc::EACCES || code == libc::ENODEV =>
                {
                    log::debug!("ignoring expected error revoking DRM lessee {lessee_id}: {err}");
                }
                _ => {
                    log::warn!("failed to revoke DRM lessee {lessee_id}: {err}");
                }
            }
        }
    }

    pub(crate) fn sync_lease_connectors(&mut self) -> lease::ConnectorDiff {
        self.leases.sync_connectors(&self.resources)
    }

    pub(crate) fn available_lease_connectors(&self) -> Vec<lease::LeaseableConnector> {
        self.leases.available_connectors()
    }

    pub(crate) fn create_drm_lease(
        &mut self,
        requested: &[ConnectorId],
    ) -> Result<(u64, OwnedFd, Vec<ConnectorId>), lease::LeaseAllocError> {
        let (desktop_crtcs, desktop_planes) = self.desktop_claimed_resources();
        let (crtcs, planes, objects) = self.leases.allocate_objects(
            &self.resources,
            &desktop_crtcs,
            &desktop_planes,
            requested,
        )?;
        let created = self.fd.create_lease_with_objects(&objects)?;
        let connectors = requested.to_vec();
        let lease_id =
            self.leases
                .record_lease(created.lessee_id, connectors.clone(), crtcs, planes);
        Ok((lease_id, created.fd, connectors))
    }

    pub(crate) fn revoke_drm_lease(&mut self, lease_id: u64) -> Vec<lease::LeaseableConnector> {
        let Some(lease) = self.leases.remove_lease(lease_id) else {
            return Vec::new();
        };
        Self::revoke_kms_lease(&self.fd, lease.lessee_id);
        self.leases.reavailable_connectors(&lease.connectors)
    }

    pub(crate) fn revoke_leases_for_connector(
        &mut self,
        connector_id: ConnectorId,
    ) -> (Vec<u64>, Vec<lease::LeaseableConnector>) {
        let removed = self.leases.remove_leases_for_connector(connector_id);
        let mut revoked_ids = Vec::with_capacity(removed.len());
        let mut candidate_connectors = Vec::new();
        for lease in removed {
            Self::revoke_kms_lease(&self.fd, lease.lessee_id);
            revoked_ids.push(lease.lease_id);
            for cid in lease.connectors {
                if cid != connector_id && !candidate_connectors.contains(&cid) {
                    candidate_connectors.push(cid);
                }
            }
        }
        let surviving = self.leases.reavailable_connectors(&candidate_connectors);
        (revoked_ids, surviving)
    }

    pub(crate) fn revoke_all_leases(&mut self) -> Vec<u64> {
        let removed = self.leases.drain_all_leases();
        let mut revoked_ids = Vec::with_capacity(removed.len());
        for lease in removed {
            Self::revoke_kms_lease(&self.fd, lease.lessee_id);
            revoked_ids.push(lease.lease_id);
        }
        revoked_ids
    }

    /// File description used for renderer timelines. This is the GBM allocator,
    /// not the logind primary descriptor used for atomic commits.
    pub fn allocator_fd(&self) -> DrmFd {
        self.gbm.allocator_fd()
    }

    pub(crate) fn describe_allocator(&self) -> String {
        self.gbm.describe_node()
    }

    pub fn devnum(&self) -> Option<libc::dev_t> {
        self.device.devnum()
    }

    /// DRM render node `dev_t` reported by the active renderer, if any.
    pub fn render_node_dev(&self) -> Option<libc::dev_t> {
        self.renderer.render_node_dev()
    }

    pub(crate) fn take_scanout_feedback_dirty(&mut self) -> bool {
        let dirty = self.scanout_feedback_dirty;
        self.scanout_feedback_dirty = false;
        dirty
    }

    pub(crate) fn test_import_client_dmabuf(
        &mut self,
        dmabuf: &crate::dmabuf::DmaBuf,
    ) -> Result<(), crate::render::RendererError> {
        self.renderer.test_import_dmabuf(dmabuf)
    }

    /// Probe every connector again (forced probe) and return the outputs whose monitor
    /// is gone along with any surviving powered outputs reporting `link-status=BAD`.
    /// Outputs that stay take the connector's new EDID and mode list.
    pub(crate) fn reprobe_connectors(
        &mut self,
        arm_retrains: bool,
    ) -> Result<ReprobeOutcome, String> {
        self.resources = Self::list_resources(&self.fd)?;
        let connectors = &self.resources.connectors;
        let gone = unplugged_outputs(
            self.outputs
                .iter()
                .filter(|(_, output)| !output.unplugged)
                .map(|(id, output)| (*id, output.in_use.connector.handler, output.drm_mode)),
            connectors,
        );
        for (crtc_id, output) in &mut self.outputs {
            if output.unplugged || gone.contains(crtc_id) {
                continue;
            }
            if let Some(connector) = connectors.get(&output.in_use.connector.handler) {
                output.in_use.connector = connector.clone();
            }
        }
        let bad_link_crtcs: Vec<(u32, String)> = if arm_retrains {
            self.outputs
                .iter()
                .filter(|(crtc_id, output)| {
                    !output.unplugged
                        && !output.layout_disabled
                        && output.crtc_powered
                        && !gone.contains(crtc_id)
                        && output.in_use.connector.link_status_is_bad()
                })
                .map(|(crtc_id, output)| (*crtc_id, output.in_use.connector.interface_name.clone()))
                .collect()
        } else {
            Vec::new()
        };
        let mut retrain_crtcs = Vec::new();
        for (crtc_id, interface_name) in bad_link_crtcs {
            log::warn!(
                "connector {interface_name} reported link-status=BAD; scheduling modeset retrain"
            );
            match self.arm_link_retrain(crtc_id) {
                Ok(()) => retrain_crtcs.push(crtc_id),
                Err(error) => {
                    log::warn!(
                        "failed to schedule link-status retrain for {interface_name} (CRTC {crtc_id}): {error}"
                    );
                }
            }
        }
        Ok(ReprobeOutcome { unplugged_crtcs: gone, retrain_crtcs })
    }

    pub(crate) fn arm_link_retrain(&mut self, drm_crtc_id: u32) -> Result<(), String> {
        let (mode, skip) = {
            let Some(output) = self.output(drm_crtc_id) else {
                return Err(format!("missing DRM output for CRTC {drm_crtc_id}"));
            };
            if output.unplugged || output.layout_disabled || !output.crtc_powered {
                return Err(format!("DRM output for CRTC {drm_crtc_id} is inactive"));
            }
            let skip = output.staged_mode.is_some()
                || output.pending_modeset.and_then(|p| p.crtc).is_some();
            (output.drm_mode, skip)
        };
        if skip {
            return Ok(());
        }
        let (w, h) = mode.size();
        let mode_blob_id = self
            .fd
            .kms()
            .create_blob_typed(mode.raw())
            .map(|id| u64::from(id.raw()))
            .map_err(|e| format!("mode blob: {e}"))?;
        let Some(output) = self.output_mut(drm_crtc_id) else {
            self.fd.destroy_blob_u64(mode_blob_id);
            return Err(format!("missing DRM output for CRTC {drm_crtc_id}"));
        };
        let (buf_w, buf_h) = {
            let buf = output.render_buffer();
            (buf.width.max(0) as u32, buf.height.max(0) as u32)
        };
        output.pending_modeset = Some(PendingModeset {
            geometry: primary_plane_geometry_scaled(
                u64::from(buf_w),
                u64::from(buf_h),
                u64::from(w),
                u64::from(h),
            ),
            crtc: Some(PendingCrtc { mode_blob_id }),
        });
        output.pipeline.set_force_full_redraw(true);
        Ok(())
    }

    /// Switch an unplugged output's CRTC off. The entry stays until
    /// `drop_unplugged_output`, after the output's models have stopped.
    pub(crate) fn disable_unplugged_output(&mut self, drm_crtc_id: u32) {
        if let Some(output) = self.output_mut(drm_crtc_id) {
            output.unplugged = true;
        }
        if let Err(error) = self.deactivate_output_crtc(drm_crtc_id) {
            log::warn!("failed to disable the CRTC {drm_crtc_id} of an unplugged output: {error}");
        }
    }

    /// Release the buffers, cursor planes and blobs of an output `disable_unplugged_output`
    /// switched off, which frees its CRTC for another connector.
    pub(crate) fn drop_unplugged_output(&mut self, drm_crtc_id: u32) {
        if !self
            .output(drm_crtc_id)
            .is_some_and(|output| output.unplugged)
        {
            return;
        }
        let (staged, tested) = match self.output_mut(drm_crtc_id) {
            Some(output) => (output.staged_mode.take(), output.tested_mode.take()),
            None => (None, None),
        };
        if let Some(staged) = staged {
            self.discard_prepared_mode(staged);
        }
        if let Some(tested) = tested {
            self.discard_prepared_mode(tested);
        }
        self.renderer.make_current();
        let Some(output) = self.outputs.remove(&drm_crtc_id) else {
            return;
        };
        let blobs = [
            output.held_hdr_blob.map(|b| b.id),
            output.color_state.gamma_blob_id,
            output.color_state.ctm_blob_id,
            output.in_use.crtc.owned_mode_blob_id,
            output
                .pending_modeset
                .and_then(|pending| pending.crtc)
                .map(|crtc| crtc.mode_blob_id),
        ];
        for blob in blobs.into_iter().flatten() {
            self.fd.destroy_blob_u64(blob);
        }
        drop(output);
        self.scanout_feedback_dirty = true;
    }

    /// Create an output for every connected connector that has none, on a CRTC no
    /// output uses, the way startup does. Returns the CRTC ids of the new outputs.
    pub(crate) fn add_connected_outputs(
        &mut self,
        color: impl Fn(&str) -> crate::config::OutputColorConfig,
    ) -> Vec<u32> {
        self.renderer.make_current();
        let added = Self::init_drm_outputs(
            &self.fd,
            self.renderer.as_mut(),
            &self.gbm,
            &mut self.resources,
            &self.outputs,
            &self.leases,
            &color,
        );
        let crtc_ids: Vec<u32> = added.keys().copied().collect();
        self.outputs.extend(added);
        for drm_crtc_id in &crtc_ids {
            self.initialize_cursor_plane_slots(*drm_crtc_id);
        }
        if !crtc_ids.is_empty() {
            self.scanout_feedback_dirty = true;
        }
        crtc_ids
    }

    /// Best-effort atomic disable of every active output. A failed commit does
    /// not stop the remaining outputs. This does not restore the mode that was
    /// active before the compositor started.
    pub fn disable_outputs(&mut self) {
        let crtc_ids: Vec<u32> = self.outputs.keys().copied().collect();
        apply_output_disables(&crtc_ids, |crtc_id| self.disable_output(crtc_id));
    }

    fn disable_output(&mut self, crtc_id: u32) -> Result<(), String> {
        let changes = {
            let Some(output) = self.outputs.get(&crtc_id) else {
                return Ok(());
            };
            output_disable_request(&output.in_use)
        };
        self.fd
            .kms()
            .atomic_commit(&changes, AtomicCommitFlags::ALLOW_MODESET, 0)
            .map_err(|error| format!("{error:?}"))
    }

    fn commit_pause_reset_plan(&self, output: &DrmOutput, blocking: bool) {
        if output.unplugged || output.layout_disabled || !output.crtc_powered {
            return;
        }
        let Some(plan) = output_pause_reset_plan(&output.in_use, blocking) else {
            return;
        };
        if let Err(err) = commit_pause_reset_with_retry(blocking, || {
            self.fd.kms().atomic_commit(&plan.full, plan.full_flags, 0)
        }) {
            log::debug!(
                "best-effort pause reset failed for {}: {err:?}",
                output.in_use.connector.interface_name
            );
            let permission_denied = matches!(err.raw_os_error(), Some(libc::EACCES | libc::EPERM));
            if !permission_denied {
                if let Some(fallback) = plan.nonmodeset_fallback {
                    if let Err(fallback_err) = commit_pause_reset_with_retry(blocking, || {
                        self.fd
                            .kms()
                            .atomic_commit(&fallback, plan.nonmodeset_flags, 0)
                    }) {
                        log::debug!(
                            "best-effort non-modeset pause fallback failed for {}: {fallback_err:?}",
                            output.in_use.connector.interface_name
                        );
                    }
                }
            }
        }
    }

    fn arm_outputs_for_restore(&mut self) {
        for output in self.outputs.values_mut() {
            output.committed_vrr_enabled = None;
            output.programmed_hdr = None;
            output
                .color_state
                .arm_for_crtc_properties(&output.in_use.crtc.color);
        }
    }

    fn best_effort_reset_outputs_for_pause(&mut self) {
        self.vt_switch_pending = false;
        self.arm_outputs_for_restore();
        for output in self.outputs.values() {
            self.commit_pause_reset_plan(output, false);
        }
    }

    /// Synchronously reset CRTC color/VRR/HDR properties before asking logind to switch VTs.
    ///
    /// Logind drops DRM master before delivering `PauseDevice`, so clearing `CTM`, LUTs, VRR, and
    /// HDR here is the last point where we still hold DRM master. We also set `vt_switch_pending`
    /// so no new KMS frame is committed during the `SwitchTo` → `PauseDevice` window;
    /// `best_effort_reset_outputs_for_pause` (on pause), `rearm_outputs_after_vt_switch_error`
    /// (on `SwitchTo` error), or `restore_outputs_in_place` (on resume) clears the flag and
    /// re-arms color state.
    fn best_effort_reset_outputs_for_vt_switch(&mut self) {
        self.vt_switch_pending = true;
        for output in self.outputs.values() {
            self.commit_pause_reset_plan(output, true);
        }
    }

    /// DPMS off: CRTC `ACTIVE=0` only. Mode, planes and connector routing stay.
    /// Blocking, without a page-flip event; the caller makes sure no flip is in flight.
    ///
    /// One-frame window: from this commit until the first frame after power-on,
    /// the panel holds its last scanout and shows nothing new. A session lock that
    /// is still `Locking` does not hold back `locked` for an off output, so its lock
    /// scene is painted by that first frame after power-on, not by this commit.
    fn power_off_output(&mut self, drm_crtc_id: u32) -> Result<(), String> {
        let changes = {
            let output = self
                .output(drm_crtc_id)
                .ok_or_else(|| "missing DRM output".to_string())?;
            let active_prop = output
                .in_use
                .crtc
                .active_prop
                .ok_or_else(|| "CRTC has no ACTIVE property".to_string())?;
            let mut changes = AtomicReq::new();
            changes.set(output.in_use.crtc.handle, active_prop, 0u64);
            changes
        };
        self.fd
            .kms()
            .atomic_commit(&changes, AtomicCommitFlags::ALLOW_MODESET, 0)
            .map_err(|error| format!("{error:?}"))?;
        if let Some(output) = self.output_mut(drm_crtc_id) {
            output.crtc_powered = false;
            output.in_use.crtc.active = false;
            output.committed_primary_geometry = None;
            output.committed_primary_color_pipeline = false;
            output.committed_overlay_planes.clear();
            output.last_overlay_surface_keys.clear();
            output.pipeline.clear_external_scanout_fbs();
        }
        Ok(())
    }

    /// A client disabled the output: full KMS disable (CRTC, connector, planes).
    /// Blocking; the kernel waits for a flip still in flight.
    fn deactivate_output_crtc(&mut self, drm_crtc_id: u32) -> Result<(), String> {
        // First, so a failed disable still keeps the output out of VT-resume restore.
        if let Some(output) = self.output_mut(drm_crtc_id) {
            output.layout_disabled = true;
        }
        self.disable_output(drm_crtc_id)?;
        // `staged_mode` stays: `drm_mode` already names it, and the re-enable's
        // `test_crtc_restore` installs its buffers first.
        let (crtc_handle, blobs, tested, retired, retiring) = {
            let output = self
                .output_mut(drm_crtc_id)
                .ok_or_else(|| "missing DRM output".to_string())?;
            output.crtc_powered = false;
            output.in_use.crtc.active = false;
            output.in_use.crtc.current_mode = None;
            output.committed_vrr_enabled = None;
            output.programmed_hdr = None;
            output
                .color_state
                .arm_for_crtc_properties(&output.in_use.crtc.color);
            output.committed_primary_color_pipeline = false;
            output.committed_overlay_planes.clear();
            output.last_overlay_surface_keys.clear();
            output.pipeline.clear_external_scanout_fbs();
            let pending = output
                .pending_modeset
                .take()
                .and_then(|pending| pending.crtc)
                .map(|crtc| crtc.mode_blob_id);
            let owned = output.in_use.crtc.owned_mode_blob_id.take();
            let tested = output.tested_mode.take();
            let retired = output.retired_mode.take();
            let retiring = output.retiring_mode_buffers.take();
            (output.in_use.crtc.handle, [pending, owned], tested, retired, retiring)
        };
        mark_crtcs_disabled_in_resources(
            &mut self.resources.crtcs,
            &mut self.resources.connectors,
            &mut self.resources.planes,
            &BTreeSet::from([crtc_handle]),
        );
        for blob in blobs.into_iter().flatten() {
            self.fd.destroy_blob_u64(blob);
        }
        if let Some(tested) = tested {
            self.discard_prepared_mode(tested);
        }
        self.renderer.make_current();
        drop(retired);
        drop(retiring);
        Ok(())
    }

    /// Check each retained output's modeset and leave the commit for its next frame.
    /// Failed CRTCs are returned so the caller can remove only those outputs.
    pub(crate) fn restore_outputs_in_place(
        &mut self,
    ) -> Vec<(u32, Result<(Vec<SubmissionPresentationFeedback>, Option<u64>), OutputRestoreError>)>
    {
        self.vt_switch_pending = false;
        let crtc_ids: Vec<u32> = self
            .outputs
            .iter()
            .filter(|(_, output)| !output.layout_disabled && !output.unplugged)
            .map(|(id, _)| *id)
            .collect();
        if crtc_ids.is_empty() {
            return Vec::new();
        }
        self.resources = match Self::list_resources(&self.fd) {
            Ok(res) => res,
            Err(err) => {
                return crtc_ids
                    .into_iter()
                    .map(|id| (id, Err(OutputRestoreError::Refresh(err.clone()))))
                    .collect();
            }
        };

        let mut results: BTreeMap<
            u32,
            Result<(Vec<SubmissionPresentationFeedback>, Option<u64>), OutputRestoreError>,
        > = BTreeMap::new();
        let mut candidates: Vec<(u32, PropertyBlobGuard)> = Vec::new();

        // Phase A: refresh & stage per candidate.
        for crtc_id in crtc_ids {
            if let Err(err) = self.refresh_retained_output_from_resources(crtc_id) {
                results.insert(crtc_id, Err(OutputRestoreError::Refresh(err)));
                continue;
            }
            self.install_staged_mode(crtc_id);
            let drm_mode = {
                let Some(output) = self.output_mut(crtc_id) else {
                    results.insert(
                        crtc_id,
                        Err(OutputRestoreError::Refresh("missing DRM output".into())),
                    );
                    continue;
                };
                output.scanout_max_bpc = output
                    .render_buffer()
                    .bo
                    .dmabuf()
                    .and_then(|d| scanout_max_bpc(&output.in_use, d.format.drm));
                output.drm_mode
            };
            if OutputMode::from_drm_mode(&drm_mode).is_none() {
                results.insert(
                    crtc_id,
                    Err(OutputRestoreError::Refresh("unsupported retained DRM mode".into())),
                );
                continue;
            }
            let mode_blob_id = match self
                .fd
                .kms()
                .create_blob_typed(drm_mode.raw())
                .map(|id| u64::from(id.raw()))
            {
                Ok(id) => id,
                Err(err) => {
                    results.insert(
                        crtc_id,
                        Err(OutputRestoreError::Refresh(format!("mode blob: {err}"))),
                    );
                    continue;
                }
            };
            candidates.push((crtc_id, PropertyBlobGuard::new(self.fd.clone(), mode_blob_id)));
        }

        fn target_for(output: &DrmOutput, mode_blob_id: u64) -> RestoreModesetTarget<'_> {
            let buf = output.render_buffer();
            RestoreModesetTarget {
                in_use: &output.in_use,
                mode_blob_id,
                fb: buf.drm_fb.id(),
                size: output.drm_mode.size(),
                fb_size: (buf.width.max(0) as u32, buf.height.max(0) as u32),
                max_bpc: output.scanout_max_bpc,
            }
        }

        // Phase B: combined multi-CRTC TEST_ONLY with greedy incremental fallback.
        let passing = if candidates.is_empty() {
            Vec::new()
        } else {
            let candidate_crtcs: BTreeSet<CrtcId> = candidates
                .iter()
                .map(|(crtc_id, _)| self.outputs[crtc_id].in_use.crtc.handle)
                .collect();
            let disabled_crtcs = active_or_routed_crtcs_excluding(
                &self.resources.crtcs,
                &self.resources.connectors,
                &self.resources.planes,
                &candidate_crtcs,
            );
            let targets: Vec<RestoreModesetTarget<'_>> = candidates
                .iter()
                .map(|(crtc_id, guard)| {
                    target_for(&self.outputs[crtc_id], guard.id().expect("mode blob id"))
                })
                .collect();
            let req = build_multi_crtc_restore_request(
                &self.resources.crtcs,
                &self.resources.connectors,
                &self.resources.planes,
                &disabled_crtcs,
                &targets,
            );
            let combined = self.fd.kms().atomic_commit(
                &req,
                AtomicCommitFlags::ALLOW_MODESET | AtomicCommitFlags::TEST_ONLY,
                0,
            );
            if combined.is_ok() {
                candidates
            } else {
                let mut passing: Vec<(u32, PropertyBlobGuard)> = Vec::new();
                for (crtc_id, guard) in candidates {
                    let mut keep: BTreeSet<CrtcId> = passing
                        .iter()
                        .map(|(id, _)| self.outputs[id].in_use.crtc.handle)
                        .collect();
                    keep.insert(self.outputs[&crtc_id].in_use.crtc.handle);
                    let disabled = active_or_routed_crtcs_excluding(
                        &self.resources.crtcs,
                        &self.resources.connectors,
                        &self.resources.planes,
                        &keep,
                    );
                    let mut trial_targets: Vec<RestoreModesetTarget<'_>> = passing
                        .iter()
                        .map(|(id, g)| target_for(&self.outputs[id], g.id().expect("mode blob id")))
                        .collect();
                    trial_targets.push(target_for(
                        &self.outputs[&crtc_id],
                        guard.id().expect("mode blob id"),
                    ));
                    let req = build_multi_crtc_restore_request(
                        &self.resources.crtcs,
                        &self.resources.connectors,
                        &self.resources.planes,
                        &disabled,
                        &trial_targets,
                    );
                    match self.fd.kms().atomic_commit(
                        &req,
                        AtomicCommitFlags::ALLOW_MODESET | AtomicCommitFlags::TEST_ONLY,
                        0,
                    ) {
                        Ok(()) => passing.push((crtc_id, guard)),
                        Err(err) => {
                            results
                                .insert(crtc_id, Err(OutputRestoreError::Modeset(err.to_string())));
                        }
                    }
                }
                passing
            }
        };

        // Phase C: reset unused or conflicting CRTCs before deferred per-output commits.
        let passing_assignments: Vec<(CrtcId, ConnectorId)> = passing
            .iter()
            .map(|(crtc_id, _)| {
                let output = &self.outputs[crtc_id];
                (output.in_use.crtc.handle, output.in_use.connector.handler)
            })
            .collect();
        let passing_owned_planes: BTreeMap<CrtcId, HashSet<PlaneId>> = passing
            .iter()
            .map(|(crtc_id, _)| {
                let output = &self.outputs[crtc_id];
                (output.in_use.crtc.handle, output.in_use.planes.iter().map(|p| p.handle).collect())
            })
            .collect();
        let reset = restore_crtcs_to_reset(
            &self.resources.crtcs,
            &self.resources.connectors,
            &self.resources.planes,
            &passing_assignments,
            &passing_owned_planes,
        );
        if !reset.is_empty() {
            let req = build_crtc_reset_request(
                &reset,
                &self.resources.crtcs,
                &self.resources.connectors,
                &self.resources.planes,
            );
            match self
                .fd
                .kms()
                .atomic_commit(&req, AtomicCommitFlags::ALLOW_MODESET, 0)
            {
                Ok(()) => mark_crtcs_disabled_in_resources(
                    &mut self.resources.crtcs,
                    &mut self.resources.connectors,
                    &mut self.resources.planes,
                    &reset,
                ),
                Err(err) => {
                    log::warn!("failed to reset conflicting/unused CRTCs before restore: {err:?}");
                }
            }
        }

        // Phase D: arm passing candidates.
        for (crtc_id, mut guard) in passing {
            let mode_blob_id = guard.disarm().expect("mode blob id");
            results.insert(crtc_id, self.arm_tested_crtc_restore(crtc_id, mode_blob_id));
        }

        results.into_iter().collect()
    }

    /// TEST_ONLY a full CRTC + connector + primary plane modeset and leave it for the next rendered frame. Used by the VT restore and by power-on.
    fn arm_crtc_restore(
        &mut self,
        drm_crtc_id: u32,
    ) -> Result<(Vec<SubmissionPresentationFeedback>, Option<u64>), OutputRestoreError> {
        let mode_blob_id = self.test_crtc_restore(drm_crtc_id)?;
        self.arm_tested_crtc_restore(drm_crtc_id, mode_blob_id)
    }

    /// The connector mode matching `mode`, preferring the one flagged preferred.
    pub(crate) fn drm_mode_for(&self, drm_crtc_id: u32, mode: &OutputMode) -> Option<Mode> {
        let modes = &self.output(drm_crtc_id)?.in_use.connector.modes;
        let matching = || {
            modes
                .iter()
                .filter(|candidate| OutputMode::from_drm_mode(candidate).as_ref() == Some(mode))
        };
        matching()
            .find(|candidate| candidate.mode_type().contains(ModeTypeFlags::PREFERRED))
            .or_else(|| matching().next())
            .copied()
    }

    /// Buffers for `mode` in the current scanout format (reusing the tested-mode cache when
    /// it holds the same mode and format) and a TEST_ONLY full modeset with them. Nothing on screen
    /// changes.
    pub(crate) fn prepare_output_mode(
        &mut self,
        drm_crtc_id: u32,
        mode: Mode,
    ) -> Result<PreparedOutputMode, String> {
        let fourcc = {
            let output = self
                .outputs
                .get(&drm_crtc_id)
                .ok_or_else(|| "missing DRM output".to_string())?;
            output
                .staged_mode
                .as_ref()
                .map(|m| &m.buffers[0])
                .unwrap_or_else(|| output.render_buffer())
                .bo
                .dmabuf()
                .map(|dmabuf| dmabuf.format.drm)
                .ok_or_else(|| "render buffer has no dmabuf".to_string())?
        };
        let (w, h) = mode.size();
        self.prepare_output_mode_with_fourcc(
            drm_crtc_id,
            mode,
            fourcc,
            None,
            (u32::from(w), u32::from(h)),
        )
        .map_err(PrepareModeError::into_string)
    }

    fn prepare_output_mode_with_fourcc(
        &mut self,
        drm_crtc_id: u32,
        mode: Mode,
        fourcc: DrmFourcc,
        hdr_test_metadata: Option<&[u8; 32]>,
        fb_size: (u32, u32),
    ) -> Result<PreparedOutputMode, PrepareModeError> {
        let configured_mode = OutputMode::from_drm_mode(&mode)
            .ok_or_else(|| PrepareModeError::Other("mode is not usable".to_string()))?;
        // Checked before the tested-mode cache is taken: an early return after that
        // would leak the cached blob.
        {
            let Some(output) = self.outputs.get(&drm_crtc_id) else {
                return Err(PrepareModeError::Other("missing DRM output".to_string()));
            };
            if hdr_test_metadata.is_some() && output.in_use.connector.hdr.is_none() {
                return Err(PrepareModeError::Other(
                    "connector is missing Colorspace or HDR_OUTPUT_METADATA".to_string(),
                ));
            }
        }
        let cached = if hdr_test_metadata.is_none() {
            self.outputs
                .get_mut(&drm_crtc_id)
                .and_then(|output| output.tested_mode.take())
        } else {
            None
        };
        let reused = match cached {
            Some(cached)
                if same_drm_mode(&cached.drm_mode, &mode)
                    && cached.buffers[0].bo.dmabuf().map(|d| d.format.drm) == Some(fourcc)
                    && (cached.buffers[0].width, cached.buffers[0].height)
                        == (fb_size.0 as i32, fb_size.1 as i32) =>
            {
                Some(cached)
            }
            Some(other) => {
                self.discard_prepared_mode(other);
                None
            }
            None => None,
        };
        self.renderer.make_current();
        let output = self
            .outputs
            .get(&drm_crtc_id)
            .ok_or_else(|| PrepareModeError::Other("missing DRM output".to_string()))?;
        let (buffers, mode_blob_id) = match reused {
            Some(cached) => (cached.buffers, cached.mode_blob_id),
            None => {
                let buffers = [
                    Self::make_render_buffer(
                        &self.fd,
                        self.renderer.as_mut(),
                        &self.gbm,
                        &output.in_use,
                        fb_size,
                        fourcc,
                        false,
                    )
                    .map_err(|error| PrepareModeError::from_io("render buffer #0", error))?,
                    Self::make_render_buffer(
                        &self.fd,
                        self.renderer.as_mut(),
                        &self.gbm,
                        &output.in_use,
                        fb_size,
                        fourcc,
                        false,
                    )
                    .map_err(|error| PrepareModeError::from_io("render buffer #1", error))?,
                ];
                let mode_blob_id = self
                    .fd
                    .kms()
                    .create_blob_typed(mode.raw())
                    .map(|id| u64::from(id.raw()))
                    .map_err(|error| PrepareModeError::from_io("mode blob", error))?;
                (buffers, mode_blob_id)
            }
        };
        let mut mode_blob_guard = PropertyBlobGuard::new(self.fd.clone(), mode_blob_id);
        let (width, height) = mode.size();
        let max_bpc = scanout_max_bpc(&output.in_use, fourcc);
        let mut changes = Self::modeset_request(
            output,
            mode_blob_id,
            buffers[0].drm_fb.id(),
            (width, height),
            fb_size,
            max_bpc,
        );
        let hdr_blob_guard = if let Some(bytes) = hdr_test_metadata {
            let hdr_props = output
                .in_use
                .connector
                .hdr
                .expect("connector HDR properties checked upfront");
            let hdr_blob_id = self
                .fd
                .kms()
                .create_blob(bytes)
                .map(|id| u64::from(id.raw()))
                .map_err(|error| PrepareModeError::from_io("HDR metadata blob", error))?;
            let guard = PropertyBlobGuard::new(self.fd.clone(), hdr_blob_id);
            changes.set(
                output.in_use.connector.handler,
                hdr_props.colorspace,
                hdr_props.bt2020_rgb,
            );
            changes.set(output.in_use.connector.handler, hdr_props.metadata, hdr_blob_id);
            Some(guard)
        } else {
            None
        };
        let test_result = self.fd.kms().atomic_commit(
            &changes,
            AtomicCommitFlags::ALLOW_MODESET | AtomicCommitFlags::TEST_ONLY,
            0,
        );
        drop(hdr_blob_guard);
        if let Err(error) = test_result {
            drop(mode_blob_guard);
            drop(buffers);
            return Err(PrepareModeError::from_io(
                format!("mode {width}x{height} rejected"),
                error,
            ));
        }
        let mode_blob_id = mode_blob_guard.disarm().expect("mode blob id");
        Ok(PreparedOutputMode {
            drm_mode: mode,
            configured_mode,
            buffers,
            mode_blob_id,
            geometry: primary_plane_geometry_scaled(
                u64::from(fb_size.0),
                u64::from(fb_size.1),
                u64::from(width),
                u64::from(height),
            ),
            scanout_max_bpc: max_bpc,
        })
    }

    pub(crate) fn discard_prepared_mode(&mut self, prepared: PreparedOutputMode) {
        self.renderer.make_current();
        self.fd.destroy_blob_u64(prepared.mode_blob_id);
        drop(prepared);
    }

    /// Keep what a `test` prepared for a later test or apply of the same mode.
    pub(crate) fn keep_tested_mode(&mut self, drm_crtc_id: u32, prepared: PreparedOutputMode) {
        let replaced = match self.outputs.get_mut(&drm_crtc_id) {
            Some(output) => output.tested_mode.replace(prepared),
            None => Some(prepared),
        };
        if let Some(old) = replaced {
            self.discard_prepared_mode(old);
        }
    }

    /// Record a tested mode: state sees it now; buffers swap when the next frame starts.
    pub(crate) fn stage_output_mode(&mut self, drm_crtc_id: u32, prepared: PreparedOutputMode) {
        let (replaced, cached) = match self.outputs.get_mut(&drm_crtc_id) {
            Some(output) => {
                output.drm_mode = prepared.drm_mode;
                output.configured_mode = prepared.configured_mode.clone();
                (output.staged_mode.replace(prepared), output.tested_mode.take())
            }
            None => (Some(prepared), None),
        };
        for old in replaced.into_iter().chain(cached) {
            self.discard_prepared_mode(old);
        }
    }

    /// Swap in staged buffers and arm the modeset. Only while the pipeline is idle: right
    /// after `begin_render`, or from a restore (pipeline quiesced).
    fn install_staged_mode(&mut self, drm_crtc_id: u32) {
        let (to_drop, previous_blob) = {
            let Some(output) = self.outputs.get_mut(&drm_crtc_id) else {
                return;
            };
            let Some(staged) = output.staged_mode.take() else {
                return;
            };
            let PreparedOutputMode {
                buffers,
                mode_blob_id,
                geometry,
                scanout_max_bpc: staged_scanout_max_bpc,
                ..
            } = staged;
            let displayed_buffer_index = output.pipeline.displayed_buffer_index();
            let old = output.pipeline.replace_buffers(buffers);
            let previous_blob = output
                .pending_modeset
                .and_then(|pending| pending.crtc)
                .map(|crtc| crtc.mode_blob_id);
            output.pending_modeset =
                Some(PendingModeset { geometry, crtc: Some(PendingCrtc { mode_blob_id }) });
            let committed_drm_mode = output.committed_drm_mode;
            let committed_configured_mode = output.committed_configured_mode.clone();
            let committed_geometry = output.committed_primary_geometry;
            let committed_scanout_max_bpc = output.committed_scanout_max_bpc;
            let to_drop =
                select_retired_mode_on_install(&mut output.retired_mode, old, |buffers| {
                    RetiredOutputMode {
                        buffers,
                        displayed_buffer_index,
                        drm_mode: committed_drm_mode,
                        configured_mode: committed_configured_mode,
                        geometry: committed_geometry,
                        scanout_max_bpc: committed_scanout_max_bpc,
                    }
                });
            output.scanout_max_bpc = staged_scanout_max_bpc;
            output.gpu_supersample_size = None;
            (to_drop, previous_blob)
        };
        if to_drop.is_some() {
            self.renderer.make_current();
            drop(to_drop);
        }
        if let Some(blob) = previous_blob {
            self.fd.destroy_blob_u64(blob);
        }
    }

    fn rollback_failed_modeset(&mut self, drm_crtc_id: u32) -> bool {
        let (failed_buffers, pending_blob, rolled_back_to_eight_bit_with_hdr) = {
            let Some(output) = self.output_mut(drm_crtc_id) else {
                return false;
            };
            let has_committed_geometry = output
                .retired_mode
                .as_ref()
                .is_some_and(|r| r.geometry.is_some());
            let Some(retired) = take_retired_mode_for_rollback(
                output.in_use.crtc.active,
                output.staged_mode.is_some(),
                has_committed_geometry,
                &mut output.retired_mode,
            ) else {
                return false;
            };
            let failed_mode = output.drm_mode;
            let (crtc_w, crtc_h) = failed_mode.size();
            let failed_buffers = output
                .pipeline
                .restore_buffers(retired.buffers, retired.displayed_buffer_index);
            let failed_fb_size =
                (failed_buffers[0].width.max(0) as u32, failed_buffers[0].height.max(0) as u32);
            if failed_fb_size != (u32::from(crtc_w), u32::from(crtc_h)) {
                if let Some(failed_fourcc) = failed_buffers[0].bo.dmabuf().map(|d| d.format.drm) {
                    output.hw_kms_rejected_probe =
                        Some((failed_mode, failed_fourcc, failed_fb_size));
                }
            }
            output.drm_mode = retired.drm_mode;
            output.configured_mode = retired.configured_mode;
            output.committed_primary_geometry = retired.geometry;
            output.scanout_max_bpc = retired.scanout_max_bpc;
            output.gpu_supersample_size = None;
            output.scanout_backoff.clear();
            let pending_blob = output
                .pending_modeset
                .take()
                .and_then(|pending| pending.crtc)
                .map(|crtc| crtc.mode_blob_id);
            output.pipeline.set_force_full_redraw(true);
            let rolled_back_to_eight_bit_with_hdr = output.desired_hdr.is_some()
                && !output
                    .render_buffer()
                    .bo
                    .dmabuf()
                    .is_some_and(|d| is_ten_bit_scanout_fourcc(d.format.drm));
            (failed_buffers, pending_blob, rolled_back_to_eight_bit_with_hdr)
        };
        self.renderer.make_current();
        drop(failed_buffers);
        if let Some(blob) = pending_blob {
            self.fd.destroy_blob_u64(blob);
        }
        if rolled_back_to_eight_bit_with_hdr {
            self.note_hdr_rejected(drm_crtc_id, "failed 10-bit HDR modeset rolled back to 8-bit");
        }
        self.scanout_feedback_dirty = true;
        true
    }

    /// TEST_ONLY the full restore modeset. Returns the mode blob for
    /// arm_tested_crtc_restore; on any later failure the caller destroys it with
    /// destroy_mode_blob.
    fn test_crtc_restore(&mut self, drm_crtc_id: u32) -> Result<u64, OutputRestoreError> {
        self.install_staged_mode(drm_crtc_id);
        let mode = self
            .output(drm_crtc_id)
            .map(|output| output.drm_mode)
            .ok_or_else(|| OutputRestoreError::Refresh("connector has no retained mode".into()))?;
        OutputMode::from_drm_mode(&mode)
            .ok_or_else(|| OutputRestoreError::Refresh("retained mode is not usable".into()))?;
        let mode_blob_id = self
            .fd
            .kms()
            .create_blob_typed(mode.raw())
            .map(|id| u64::from(id.raw()))
            .map_err(|error| OutputRestoreError::Refresh(format!("mode blob: {error}")))?;
        let changes = {
            let Some(output) = self.output(drm_crtc_id) else {
                self.fd.destroy_blob_u64(mode_blob_id);
                return Err(OutputRestoreError::Refresh("missing DRM output".into()));
            };
            let buf = output.render_buffer();
            Self::modeset_request(
                output,
                mode_blob_id,
                buf.drm_fb.id(),
                output.drm_mode.size(),
                (buf.width.max(0) as u32, buf.height.max(0) as u32),
                output.scanout_max_bpc,
            )
        };
        if let Err(error) = self.fd.kms().atomic_commit(
            &changes,
            AtomicCommitFlags::ALLOW_MODESET | AtomicCommitFlags::TEST_ONLY,
            0,
        ) {
            self.fd.destroy_blob_u64(mode_blob_id);
            return Err(OutputRestoreError::Modeset(error.to_string()));
        }
        Ok(mode_blob_id)
    }

    /// Arm a TEST_ONLY-passed restore for the next rendered frame.
    fn arm_tested_crtc_restore(
        &mut self,
        drm_crtc_id: u32,
        mode_blob_id: u64,
    ) -> Result<(Vec<SubmissionPresentationFeedback>, Option<u64>), OutputRestoreError> {
        let configured_mode = self
            .output(drm_crtc_id)
            .map(|output| output.drm_mode)
            .as_ref()
            .and_then(OutputMode::from_drm_mode);
        let Some(configured_mode) = configured_mode else {
            self.fd.destroy_blob_u64(mode_blob_id);
            return Err(OutputRestoreError::Refresh("retained mode is not usable".into()));
        };
        let (replaced_blob, reset, stale_retired) = {
            let Some(output) = self.output_mut(drm_crtc_id) else {
                self.fd.destroy_blob_u64(mode_blob_id);
                return Err(OutputRestoreError::Modeset("missing DRM output".into()));
            };
            let (width, height) = output.drm_mode.size();
            let (buf_w, buf_h) = {
                let buf = output.render_buffer();
                (buf.width.max(0) as u32, buf.height.max(0) as u32)
            };
            let previous_blob = output
                .pending_modeset
                .and_then(|pending| pending.crtc)
                .map(|crtc| crtc.mode_blob_id);
            output.configured_mode = configured_mode;
            // Another DRM master may have changed color, HDR, or VRR properties while tema was away.
            rearm_output_color_and_vrr_for_restore(
                &mut output.programmed_content_type,
                &mut output.programmed_hdr,
                &mut output.committed_vrr_enabled,
                &mut output.color_state,
                &output.in_use.crtc.color,
            );
            output.pending_modeset = Some(PendingModeset {
                geometry: primary_plane_geometry_scaled(
                    u64::from(buf_w),
                    u64::from(buf_h),
                    u64::from(width),
                    u64::from(height),
                ),
                crtc: Some(PendingCrtc { mode_blob_id }),
            });
            output.crtc_powered = true;
            output.in_use.crtc.active = false;
            output.committed_primary_geometry = None;
            output.committed_primary_color_pipeline = false;
            output.committed_overlay_planes.clear();
            output.last_overlay_surface_keys.clear();
            output.scanout_backoff.clear();
            let bounds = output.output_bounds();
            let reset = output.pipeline.reset_after_session_resume();
            output.pipeline.resume_commits();
            output.pipeline.queue_pending_damage(bounds);
            let stale_retired = output.retired_mode.take();
            (mode_blob_replaced(previous_blob, mode_blob_id), reset, stale_retired)
        };
        if stale_retired.is_some() {
            self.renderer.make_current();
            drop(stale_retired);
        }
        if let Some(blob) = replaced_blob {
            self.fd.destroy_blob_u64(blob);
        }
        log::info!("deferred output restore until the first rendered frame: crtc={drm_crtc_id}");
        Ok(reset)
    }

    pub(crate) fn destroy_mode_blob(&self, mode_blob_id: u64) {
        self.fd.destroy_blob_u64(mode_blob_id);
    }

    fn refresh_retained_output_from_resources(&mut self, drm_crtc_id: u32) -> Result<(), String> {
        let (
            connector_handle,
            retained_mode,
            crtc_handle,
            primary_plane_handle,
            cursor_plane_handle,
        ) = {
            let output = self
                .output(drm_crtc_id)
                .ok_or_else(|| "missing DRM output".to_string())?;
            let (plane, _) = output.in_use.primary_plane();
            (
                output.in_use.connector.handler,
                output.drm_mode,
                output.in_use.crtc.handle,
                plane.handle,
                output.in_use.cursor_plane().map(|p| p.handle),
            )
        };
        let connector = self.resources.connectors.get(&connector_handle);
        let connected = connector
            .is_some_and(|c| matches!(c.state, ConnectorState::Connected) && !c.non_desktop);
        let advertised = connector.is_some_and(|c| {
            c.modes
                .iter()
                .any(|candidate| same_drm_mode(candidate, &retained_mode))
        });
        if let Some(reason) = Self::retained_assignment_failure(connected, true, advertised) {
            return Err(reason.into());
        }
        let connector = connector.expect("connected implies connector exists");
        if connector.crtc_id_prop.is_none() {
            return Err("connector has no CRTC_ID property".into());
        }
        let crtc = self
            .resources
            .crtcs
            .get(&crtc_handle)
            .ok_or_else(|| "missing DRM CRTC".to_string())?;
        if crtc.active_prop.is_none() {
            return Err("CRTC has no ACTIVE property".into());
        }
        if crtc.mode_id_prop.is_none() {
            return Err("CRTC has no MODE_ID property".into());
        }
        let plane = self
            .resources
            .planes
            .get(&primary_plane_handle)
            .ok_or_else(|| "missing primary plane".to_string())?;
        if !plane.formats.contains_key(&DrmFourcc::Xrgb8888) {
            return Err("primary plane no longer supports XRGB8888".into());
        }
        let refreshed_cursor =
            cursor_plane_handle.and_then(|ch| self.resources.planes.get(&ch).cloned());
        let connector = connector.clone();
        let crtc_active_prop = crtc.active_prop;
        let crtc_mode_id_prop = crtc.mode_id_prop;
        let crtc_color = crtc.color.clone();
        let crtc_vrr_enabled_prop = crtc.vrr_enabled_prop;
        let crtc_current_mode = crtc.current_mode;
        let plane = plane.clone();

        let output = self.output_mut(drm_crtc_id).unwrap();
        output.in_use.connector = connector;
        output.in_use.crtc.active_prop = crtc_active_prop;
        output.in_use.crtc.mode_id_prop = crtc_mode_id_prop;
        output.in_use.crtc.color = crtc_color;
        output.in_use.crtc.vrr_enabled_prop = crtc_vrr_enabled_prop;
        output.in_use.crtc.current_mode = crtc_current_mode;
        let primary_idx = output.in_use.primary_plane_index;
        output.in_use.planes[primary_idx] = plane;
        if let (Some(cursor_idx), Some(cursor_plane)) =
            (output.in_use.cursor_plane_index, refreshed_cursor)
        {
            output.in_use.planes[cursor_idx] = cursor_plane;
        }
        Ok(())
    }

    fn retained_assignment_failure(
        connected: bool,
        has_mode: bool,
        mode_advertised: bool,
    ) -> Option<&'static str> {
        if !connected {
            Some("connector is not connected")
        } else if !has_mode {
            Some("connector has no retained mode")
        } else if !mode_advertised {
            Some("retained mode is no longer advertised")
        } else {
            None
        }
    }

    fn readable_properties<T: Into<KmsObject>>(
        drm: &DrmFd,
        object: T,
    ) -> Result<BTreeMap<String, (u64, PropertyInfo)>, String> {
        let properties = drm
            .kms()
            .properties(object)
            .map_err(|error| format!("properties: {error}"))?;
        let mut named = BTreeMap::new();
        for (prop, value) in properties {
            let info = drm
                .kms()
                .property(prop)
                .map_err(|error| format!("property: {error}"))?;
            named.insert(info.name.clone(), (value, info));
        }
        Ok(named)
    }

    fn modeset_request(
        output: &DrmOutput,
        mode_blob_id: u64,
        fb: FbId,
        (width, height): (u16, u16),
        fb_size: (u32, u32),
        max_bpc: Option<ScanoutMaxBpc>,
    ) -> AtomicReq {
        let mut changes = AtomicReq::new();
        append_modeset_request(
            &mut changes,
            &output.in_use,
            mode_blob_id,
            fb,
            (width, height),
            fb_size,
            max_bpc,
        );
        changes
    }

    pub fn supports_syncobj_timeline(&self) -> bool {
        self.supports_syncobj_timeline
    }

    pub fn supports_linux_drm_syncobj(&self) -> bool {
        self.supports_syncobj_timeline && self.supports_syncobj_eventfd
    }

    /// Opaque sample pairs the primary plane can also scan out.
    /// A plane that lists `INVALID` accepts every sample modifier of that format.
    pub(crate) fn opaque_primary_scanout_pairs(&self, drm_crtc_id: u32) -> Vec<(u32, u64)> {
        let Some(output) = self.output(drm_crtc_id) else {
            return Vec::new();
        };
        let plane = &output.in_use.planes[output.in_use.primary_plane_index];
        let mut pairs = Vec::new();
        for sample in &self.renderer.capabilities().sample_formats {
            let Some(mapped) = client_format(sample.fourcc) else {
                continue;
            };
            if mapped.has_alpha || matches!(mapped.kind, FormatKind::Yuv { .. }) {
                continue;
            }
            let Some(plane_format) = plane.formats.get(&sample.fourcc) else {
                continue;
            };
            let implicit = plane_format.modifiers.contains(&Modifier::INVALID);
            for modifier in &sample.modifiers {
                let modifier = Modifier(*modifier);
                if implicit || plane_format.modifiers.contains(&modifier) {
                    pairs.push((mapped.drm as u32, modifier.0));
                }
            }
        }
        pairs.sort_unstable();
        pairs.dedup();
        pairs
    }

    pub(crate) fn accepts_shm_format(&self, fourcc: DrmFourcc) -> bool {
        self.renderer.accepts_shm_format(fourcc)
    }

    pub fn supported_dmabuf_read_formats(&self) -> Vec<(&'static Format, BTreeSet<Modifier>)> {
        self.renderer
            .sampleable_formats()
            .iter()
            .filter_map(|format| {
                let mapped = client_format(format.fourcc)?;
                let modifiers = format.modifiers.iter().copied().map(Modifier).collect();
                Some((mapped, modifiers))
            })
            .collect()
    }

    /// Formats and modifiers this device's renderer can draw into. Capture destinations use them.
    pub(crate) fn capture_render_formats(&self) -> &[crate::render::FormatSupport] {
        &self.renderer.capabilities().render_formats
    }

    /// Formats and modifiers this device's renderer can sample. A client capture buffer must
    /// also pass linux-dmabuf's sampling test, so constraints intersect with these.
    pub(crate) fn capture_sample_formats(&self) -> &[crate::render::FormatSupport] {
        self.renderer.sampleable_formats()
    }

    /// Format of the buffer this output renders into now. `None` for an unknown CRTC.
    pub(crate) fn output_render_format(&self, drm_crtc_id: u32) -> Option<&'static Format> {
        self.output(drm_crtc_id)?
            .render_buffer()
            .bo
            .dmabuf()
            .map(|dmabuf| dmabuf.format)
    }

    /// The output's current render buffer can be sampled as a texture (probed at creation).
    pub(crate) fn output_buffer_sampleable(&self, drm_crtc_id: u32) -> bool {
        self.output(drm_crtc_id)
            .is_some_and(|output| output.render_buffer().capture_sampleable)
    }

    /// Drop imported capture targets whose buffer is gone and whose last copy finished.
    pub(crate) fn prune_capture_targets(&mut self) {
        if self.capture_targets.is_empty() {
            return;
        }
        self.renderer.make_current();
        self.capture_targets.prune();
    }

    fn get_or_create_scanout_fb(
        &mut self,
        dmabuf: &crate::dmabuf::DmaBuf,
        content: &Rc<crate::buffer_content::BufferContent>,
    ) -> std::io::Result<Rc<DrmFrameBuffer>> {
        let Drm { fd, scanout_fb_cache, .. } = self;
        scanout_fb_cache.get_or_insert_with(dmabuf.id, content, || Drm::add_framebuffer(fd, dmabuf))
    }

    pub(crate) fn prune_scanout_fb_cache(&mut self) {
        self.scanout_fb_cache.prune();
    }

    fn render_output(
        &mut self,
        drm_crtc_id: u32,
        recipe: &OutputFrameRecipe,
        damage: &DamageRegion,
        preserve_contents: bool,
        clear_color: Option<[f32; 4]>,
        linear_blend: Option<crate::color::TransferFunction>,
        supersample: Option<crate::render::GpuSupersampleFrame>,
    ) -> Result<crate::render::RenderCompletion, crate::render::RendererError> {
        let Drm { renderer, outputs, .. } = self;
        let output = outputs
            .get_mut(&drm_crtc_id)
            .expect("missing DRM output pipeline for render");
        let presentation_transform = output.presentation_transform;
        let sync_mode = output.render_sync_mode;
        let target = output.pipeline.render_buffer_mut().target_mut();
        match renderer.render(
            target,
            RenderFrame {
                recipe,
                damage,
                preserve_contents,
                presentation_transform,
                sync_mode,
                blur_reference: None,
                clear_color,
                linear_blend,
                supersample,
            },
        ) {
            Ok(completion) => Ok(completion),
            Err(error) => {
                log::error!("output render failed: {error}");
                Err(error)
            }
        }
    }

    fn collect_cursor_plane_candidate(
        &mut self,
        drm_crtc_id: u32,
        request: &CursorPlaneRequest,
    ) -> Option<CursorPlaneCandidate> {
        let (fb_width, fb_height) = self.cursor_plane_size_for_crtc(drm_crtc_id);
        if request.pixel_width <= 0
            || request.pixel_height <= 0
            || request.pixel_width as u32 > fb_width
            || request.pixel_height as u32 > fb_height
        {
            return None;
        }
        let x = request.plane_x;
        let y = request.plane_y;
        let framebuffer = self.output(drm_crtc_id)?.crtc_bounds();
        let bounds = RectI::new(x, y, request.pixel_width, request.pixel_height)?;
        if classify_cursor_output_visibility(bounds, framebuffer)
            != CursorOutputVisibility::FullyVisible
        {
            return None;
        }
        if self.output(drm_crtc_id)?.cursor_plane_supported
            && self
                .output(drm_crtc_id)?
                .cursor_slots
                .iter()
                .all(Option::is_none)
        {
            self.initialize_cursor_plane_slots(drm_crtc_id);
            if self
                .output(drm_crtc_id)?
                .cursor_slots
                .iter()
                .all(Option::is_none)
            {
                self.output_mut(drm_crtc_id)
                    .unwrap()
                    .note_cursor_plane_failure();
                return None;
            }
        }
        let (slot, completion) = if let Some(slot) = self
            .output(drm_crtc_id)?
            .cursor_slot_index_for_content_key(request.content_key)
        {
            let cached = self.output(drm_crtc_id)?.cursor_slot(slot).unwrap();
            if crate::logger::ENABLE_NOISY_LOG {
                log::debug!(
                "Reusing cached DRM cursor plane buffer: slot={} visible_size={}x{} fb_size={}x{} pos=({}, {}) hotspot=({}, {}) fb={:?}",
                slot,
                request.pixel_width,
                request.pixel_height,
                fb_width,
                fb_height,
                x,
                y,
                request.hotspot_x,
                request.hotspot_y,
                cached.buffer.framebuffer.id()
                );
            }
            (slot, RenderCompletion::blocking_fallback())
        } else {
            let slot = self.output(drm_crtc_id)?.preferred_upload_cursor_slot()?;
            let completion = self.upload_cursor_plane_slot(drm_crtc_id, slot, request)?;
            let cached = self.output(drm_crtc_id)?.cursor_slot(slot).unwrap();
            if crate::logger::ENABLE_NOISY_LOG {
                log::debug!(
                "Prepared DRM cursor plane candidate: slot={} visible_size={}x{} fb_size={}x{} pos=({}, {}) hotspot=({}, {}) fb={:?}",
                slot,
                request.pixel_width,
                request.pixel_height,
                fb_width,
                fb_height,
                x,
                y,
                request.hotspot_x,
                request.hotspot_y,
                cached.buffer.framebuffer.id()
                );
            }
            (slot, completion)
        };
        Some(CursorPlaneCandidate {
            x,
            y,
            hotspot_x: request.pixel_hotspot_x,
            hotspot_y: request.pixel_hotspot_y,
            slot,
            completion,
        })
    }

    fn wait_cursor_render_from(&mut self, cursor: Option<CursorPlaneCandidate>) {
        let Some(cursor) = cursor else {
            return;
        };
        self.wait_cursor_render(cursor.completion);
    }

    fn wait_cursor_render(&mut self, completion: RenderCompletion) {
        if completion.used_blocking_fallback {
            return;
        }
        let Some(fence) = completion.in_fence_fd else {
            return;
        };
        if let Err(error) = self.renderer.wait_fence(fence) {
            log::warn!("failed to wait on cursor render fence after atomic rejection: {error:?}");
        }
    }

    fn wait_fence_dup(&mut self, fence: &std::os::fd::OwnedFd, what: &str) {
        match fence.try_clone() {
            Ok(duplicated) => {
                if let Err(error) = self.renderer.wait_fence(duplicated) {
                    log::warn!("failed to wait on {what}: {error:?}");
                }
            }
            Err(error) => log::warn!("failed to duplicate {what}: {error}"),
        }
    }

    fn cursor_plane_sync_mode(&self, drm_crtc_id: u32) -> RenderSyncMode {
        let plane_accepts_in_fence = self.output(drm_crtc_id).is_some_and(|output| {
            output.allow_in_fence_fd
                && output
                    .in_use
                    .cursor_plane()
                    .is_some_and(|plane| plane.supports_explicit_sync())
        });
        cursor_render_sync_mode(self.renderer.capabilities().explicit_sync, plane_accepts_in_fence)
    }

    fn initialize_cursor_plane_slots(&mut self, drm_crtc_id: u32) {
        let Some(plane_format) = self.cursor_plane_format(drm_crtc_id) else {
            if let Some(output) = self.output_mut(drm_crtc_id) {
                output.cursor_plane_supported = false;
            }
            return;
        };
        if self
            .output(drm_crtc_id)
            .is_none_or(|output| output.cursor_slots.len() != 2)
        {
            self.clear_cursor_plane_slots(drm_crtc_id);
            return;
        }
        let fb_size = self.cursor_plane_size_for_crtc(drm_crtc_id);
        let first = self.allocate_cursor_plane_buffer(&plane_format, fb_size);
        let second = if first.is_ok() {
            self.allocate_cursor_plane_buffer(&plane_format, fb_size)
        } else {
            Err(String::new())
        };
        let failure = first
            .as_ref()
            .err()
            .filter(|reason| !reason.is_empty())
            .cloned()
            .or_else(|| {
                second
                    .as_ref()
                    .err()
                    .filter(|reason| !reason.is_empty())
                    .cloned()
            });
        if first.is_err() || second.is_err() {
            self.renderer.make_current();
        }
        let committed = commit_cursor_slot_results([first, second]);
        let [Some(first), Some(second)] = committed else {
            if let Some(reason) = failure {
                log::warn!("Hardware cursor failed ({reason}); backing off to software cursor");
            }
            self.clear_cursor_plane_slots(drm_crtc_id);
            return;
        };
        let (fb_width, fb_height) = fb_size;
        let Some(output) = self.output_mut(drm_crtc_id) else {
            return;
        };
        for (slot, buffer) in [first, second].into_iter().enumerate() {
            log::debug!(
                "Preallocated DRM cursor plane slot: slot={slot} fb_size={fb_width}x{fb_height} fb={:?} target={}x{}",
                buffer.framebuffer.id(),
                buffer.target.width(),
                buffer.target.height()
            );
            output.cursor_slots[slot] = Some(CachedCursorPlaneSlot { content_key: None, buffer });
        }
    }

    fn clear_cursor_plane_slots(&mut self, drm_crtc_id: u32) {
        self.renderer.make_current();
        if let Some(output) = self.output_mut(drm_crtc_id) {
            output.cursor_slots = [None, None];
        }
    }

    fn cursor_plane_format(&self, drm_crtc_id: u32) -> Option<PlaneFormat> {
        let Some(plane) = self.output(drm_crtc_id)?.in_use.cursor_plane() else {
            log::warn!("Disabling hardware cursor: output has no ARGB8888 cursor plane");
            return None;
        };
        let plane_format = plane.formats.get(&DrmFourcc::Argb8888)?.clone();
        let render_modifiers = argb8888_render_modifiers(self.renderer.capabilities());
        if cursor_buffer_allocations(&plane_format.modifiers, render_modifiers).is_empty() {
            log::warn!(
                "Disabling hardware cursor: no shared renderable linear or implicit ARGB8888 modifier; plane={:?} render={render_modifiers:?}",
                plane_format.modifiers
            );
            return None;
        }
        Some(plane_format)
    }

    fn min_cursor_plane_size(&self) -> u32 {
        // virtio rejects AddFB2 framebuffers smaller than 32x32 even for cursor planes.
        if self.driver.name == "virtio_gpu" {
            32
        } else {
            1
        }
    }

    fn fixed_cursor_plane_size(&self) -> (u32, u32) {
        let min_cursor_fb_size = self.min_cursor_plane_size();
        let cursor_width = u32::try_from(self.resources.cursor_width).unwrap_or(u32::MAX);
        let cursor_height = u32::try_from(self.resources.cursor_height).unwrap_or(u32::MAX);
        (cursor_width.max(min_cursor_fb_size), cursor_height.max(min_cursor_fb_size))
    }

    fn cursor_plane_size_for_crtc(&self, drm_crtc_id: u32) -> (u32, u32) {
        let size_hints = self
            .output(drm_crtc_id)
            .and_then(|output| output.in_use.cursor_plane())
            .map(|plane| plane.size_hints.as_slice())
            .unwrap_or(&[]);
        select_cursor_plane_size(
            size_hints,
            self.fixed_cursor_plane_size(),
            self.min_cursor_plane_size(),
        )
    }

    fn upload_cursor_plane_slot(
        &mut self,
        drm_crtc_id: u32,
        slot: usize,
        request: &CursorPlaneRequest,
    ) -> Option<RenderCompletion> {
        let cached_key = self.output(drm_crtc_id)?.cursor_slots[slot]
            .as_ref()
            .and_then(|cached| cached.content_key);
        if cursor_upload_reuses_cached(cached_key, request.content_key) {
            let framebuffer_id = self.output(drm_crtc_id)?.cursor_slots[slot]
                .as_ref()?
                .buffer
                .framebuffer
                .id();
            log::debug!(
                "Reused cached DRM cursor plane slot without pixel upload: slot={slot} fb={framebuffer_id:?}"
            );
            return Some(RenderCompletion::blocking_fallback());
        }
        let (fb_width, fb_height) = self.cursor_plane_size_for_crtc(drm_crtc_id);
        let sync_mode = self.cursor_plane_sync_mode(drm_crtc_id);
        let Some(damage) = cursor_target_damage(fb_width, fb_height) else {
            log::warn!(
                "Hardware cursor failed (cursor target has no positive size); backing off to software cursor"
            );
            self.output_mut(drm_crtc_id)
                .unwrap()
                .note_cursor_plane_failure();
            return None;
        };
        let texture = match self.import_cursor_texture(request) {
            Ok(texture) => texture,
            Err(error) => {
                log::warn!(
                    "Hardware cursor failed (cursor texture import failed: {error}); backing off to software cursor"
                );
                self.output_mut(drm_crtc_id)
                    .unwrap()
                    .note_cursor_plane_failure();
                return None;
            }
        };
        let recipe = cursor_plane_recipe(texture, request.pixel_width, request.pixel_height);
        let content_key = request.content_key;
        let rendered = {
            let Drm { renderer, outputs, .. } = self;
            let Some(output) = outputs.get_mut(&drm_crtc_id) else {
                return None;
            };
            let Some(cached) = output.cursor_slots[slot].as_mut() else {
                return None;
            };
            renderer.render(
                cached.buffer.target.as_mut(),
                RenderFrame {
                    recipe: &recipe,
                    damage: &damage,
                    preserve_contents: false,
                    presentation_transform: cursor_plane_presentation(),
                    sync_mode,
                    blur_reference: None,
                    clear_color: Some(CURSOR_CLEAR),
                    linear_blend: None,
                    supersample: None,
                },
            )
        };
        match rendered {
            Ok(completion) => {
                if self
                    .output(drm_crtc_id)
                    .and_then(|output| output.cursor_slots[slot].as_ref())
                    .is_none()
                {
                    self.wait_cursor_render(completion);
                    return None;
                }
                let cached = self.output_mut(drm_crtc_id).unwrap().cursor_slots[slot]
                    .as_mut()
                    .unwrap();
                cached.content_key = Some(content_key);
                log::debug!(
                    "Rendered DRM cursor plane slot: slot={slot} fb={:?} explicit_fence={}",
                    cached.buffer.framebuffer.id(),
                    completion.in_fence_fd.is_some()
                );
                Some(completion)
            }
            Err(error) => {
                log::warn!(
                    "Hardware cursor failed (cursor render failed: {error}); backing off to software cursor"
                );
                if let Some(output) = self.output_mut(drm_crtc_id) {
                    if let Some(cached) = output.cursor_slots[slot].as_mut() {
                        cached.content_key = None;
                    }
                    output.note_cursor_plane_failure();
                }
                None
            }
        }
    }

    fn import_cursor_texture(
        &mut self,
        request: &CursorPlaneRequest,
    ) -> Result<Rc<dyn Texture>, String> {
        match &request.upload {
            CursorPlaneUploadSource::Named { image } => self
                .renderer
                .upload_rgba(&image.pixels_rgba, image.width, image.height)
                .map_err(|error| error.to_string()),
            CursorPlaneUploadSource::SurfaceShm { buffer } => {
                let bytes = buffer.argb_bytes();
                if bytes.is_empty() {
                    return Err("SHM cursor has no ARGB bytes".to_string());
                }
                self.renderer
                    .import_shm(ShmImage {
                        bytes: &bytes,
                        width: buffer.width(),
                        height: buffer.height(),
                        stride: buffer.stride(),
                        fourcc: DrmFourcc::Argb8888,
                    })
                    .map_err(|error| error.to_string())
            }
        }
    }

    fn allocate_cursor_plane_buffer(
        &mut self,
        plane_format: &PlaneFormat,
        fb_size: (u32, u32),
    ) -> Result<CursorPlaneBuffer, String> {
        let (fb_width, fb_height) = fb_size;
        let render_modifiers = argb8888_render_modifiers(self.renderer.capabilities()).to_vec();
        let allocations = cursor_buffer_allocations(&plane_format.modifiers, &render_modifiers);
        if allocations.is_empty() {
            return Err(format!(
                "no shared renderable linear or implicit ARGB8888 modifier; plane={:?} render={render_modifiers:?}",
                plane_format.modifiers
            ));
        }
        let allow_implicit = cursor_modifiers_contain(&plane_format.modifiers, Modifier::INVALID)
            && render_modifiers_contain(&render_modifiers, Modifier::INVALID);
        let mut failures = Vec::new();
        for allocation in allocations {
            log::debug!(
                "Trying DRM cursor allocation: size={fb_width}x{fb_height} method={allocation:?} plane_modifiers={:?} render_modifiers={render_modifiers:?}",
                plane_format.modifiers
            );
            let Some(bo) = self.gbm.try_create_linear_cursor_bo(
                fb_width,
                fb_height,
                match allocation {
                    CursorBufferAllocation::ExplicitLinear { flags } => Some(flags),
                    CursorBufferAllocation::PlainLinear => None,
                },
            ) else {
                log::debug!("Cursor allocation produced no exported buffer: method={allocation:?}");
                failures.push(format!("{allocation:?}: no exported buffer"));
                continue;
            };
            let bo_modifier = bo.modifier();
            let planes = bo.plane_count();
            if !cursor_allocation_result_accepted(allocation, bo_modifier, allow_implicit) {
                log::debug!(
                    "Rejecting cursor buffer: method={allocation:?} modifier={bo_modifier:?} planes={planes}"
                );
                failures.push(format!(
                    "{allocation:?}: rejected modifier {bo_modifier:?} planes={planes}"
                ));
                continue;
            }
            let imported = {
                let Some(dmabuf) = bo.dmabuf() else {
                    failures.push(format!("{allocation:?}: missing dma-buf"));
                    continue;
                };
                if let Err(reason) =
                    cursor_dmabuf_retained(fb_width, fb_height, dmabuf, allow_implicit)
                {
                    log::debug!(
                        "Rejecting cursor dma-buf before renderer import: method={allocation:?} {reason}"
                    );
                    failures.push(format!("{allocation:?}: {reason}"));
                    continue;
                }
                let framebuffer = match Self::add_framebuffer(&self.fd, dmabuf) {
                    Ok(framebuffer) => framebuffer,
                    Err(error) => {
                        log::debug!(
                            "Cursor PRIME import failed: method={allocation:?} modifier={bo_modifier:?} planes={planes}: {error}"
                        );
                        failures.push(format!("{allocation:?}: import {error}"));
                        continue;
                    }
                };
                let target = match self.renderer.import_output_target(dmabuf) {
                    Ok(target) => target,
                    Err(error) => {
                        log::debug!(
                            "Cursor renderer import failed: method={allocation:?} modifier={bo_modifier:?} planes={planes}: {error}"
                        );
                        failures.push(format!("{allocation:?}: renderer import {error}"));
                        continue;
                    }
                };
                if let Err(reason) = cursor_target_size_retained(
                    fb_width,
                    fb_height,
                    target.width(),
                    target.height(),
                ) {
                    log::debug!(
                        "Rejecting cursor render target: method={allocation:?} modifier={bo_modifier:?} {reason}"
                    );
                    failures.push(format!("{allocation:?}: {reason}"));
                    continue;
                }
                log::debug!(
                    "Imported DRM cursor plane buffer: method={allocation:?} modifier={bo_modifier:?} planes={planes} fb={:?} target={}x{}",
                    framebuffer.id(),
                    target.width(),
                    target.height()
                );
                (framebuffer, target)
            };
            return Ok(CursorPlaneBuffer { target: imported.1, framebuffer: imported.0, bo });
        }
        Err(format!("cursor allocation attempts failed: {}", failures.join("; ")))
    }

    fn list_resources(drm: &DrmFd) -> Result<DrmResources, String> {
        let resources = drm
            .kms()
            .resources()
            .map_err(|error| format!("resource handles: {error}"))?;

        let (cursor_height, cursor_width) = {
            let height = drm
                .kms()
                .get_driver_cap(DriverCap::CursorHeight)
                .unwrap_or(64);
            let width = drm
                .kms()
                .get_driver_cap(DriverCap::CursorWidth)
                .unwrap_or(64);
            (height, width)
        };

        let plane_handles = drm
            .kms()
            .planes()
            .map_err(|error| format!("plane handles: {error}"))?;
        log::info!("DRM plane handles reported by kernel: count={}", plane_handles.len());

        let make_plane = |plane: PlaneId| Self::make_plane(drm, plane);
        let planes: BTreeMap<PlaneId, Plane> = plane_handles
            .iter()
            .copied()
            .filter_map(make_plane)
            .collect();
        for plane in planes.values() {
            let kind = match plane.kind {
                PlaneType::Primary => "Primary",
                PlaneType::Cursor => "Cursor",
                PlaneType::Overlay => "Overlay",
            };
            log::info!(
                "Discovered DRM plane: handle={:?} kind={} possible_crtcs=0x{:x} current_crtc={:?} current_fb={:?} argb8888={} xrgb8888={}",
                plane.handle,
                kind,
                plane.possible_crtcs,
                plane.crtc_handle,
                plane.fb_handle,
                plane.formats.contains_key(&DrmFourcc::Argb8888),
                plane.formats.contains_key(&DrmFourcc::Xrgb8888)
            );
        }

        let make_crtc = |(index, crtc)| Self::make_crtc(drm, index, crtc, &planes);
        let crtcs: BTreeMap<CrtcId, Crtc> = resources
            .crtcs
            .iter()
            .copied()
            .enumerate()
            .filter_map(make_crtc)
            .collect();

        let make_encoder = |encoder| Self::make_encoder(drm, encoder, &crtcs);
        let encoders: BTreeMap<EncoderId, Encoder> = resources
            .encoders
            .iter()
            .copied()
            .filter_map(make_encoder)
            .collect();

        let make_connector = |connector| Self::make_connector(drm, connector, &encoders);
        let connectors: BTreeMap<ConnectorId, Connector> = resources
            .connectors
            .iter()
            .copied()
            .filter_map(make_connector)
            .collect();

        Ok(DrmResources {
            planes,
            crtcs,
            encoders,
            connectors,
            cursor_height,
            cursor_width,
            resources,
        })
    }
}

struct ProgrammedScanout {
    buffers: [RenderBuffer; 2],
    geometry: PrimaryPlaneGeometry,
    max_bpc: Option<ScanoutMaxBpc>,
    hdr_blob: Option<u64>,
    hdr_off_rejected: bool,
}

fn renderer_render_modifiers(renderer: &dyn Renderer, fourcc: DrmFourcc) -> Option<&[u64]> {
    renderer
        .capabilities()
        .render_formats
        .iter()
        .find(|format| format.fourcc == fourcc)
        .map(|format| format.modifiers.as_slice())
}

fn intersect_scanout_modifiers(
    renderer_modifiers: &[u64],
    plane_modifiers: &BTreeSet<Modifier>,
) -> Vec<Modifier> {
    if renderer_modifiers.is_empty() {
        return Vec::new();
    }
    if plane_modifiers.contains(&Modifier::INVALID) {
        // Match `src/gbm/gbm.rs:288`: `[Modifier::INVALID]` triggers plain `gbm_bo_create`
        // without `FbCmd2Flags::MODIFIERS` on drivers lacking `IN_FORMATS`.
        if renderer_modifiers.contains(&Modifier::INVALID.0) {
            return vec![Modifier::INVALID];
        }
        if renderer_modifiers.contains(&Modifier::LINEAR.0) {
            return vec![Modifier::LINEAR];
        }
        return renderer_modifiers
            .iter()
            .copied()
            .map(Modifier)
            .filter(|modifier| *modifier != Modifier::INVALID)
            .collect();
    }
    renderer_modifiers
        .iter()
        .copied()
        .map(Modifier)
        .filter(|modifier| plane_modifiers.contains(modifier))
        .collect()
}

fn scanout_max_bpc(in_use: &ConnectorInUse, fourcc: DrmFourcc) -> Option<ScanoutMaxBpc> {
    let bits = match fourcc {
        DrmFourcc::Xrgb2101010 | DrmFourcc::Xbgr2101010 => 10,
        DrmFourcc::Xrgb8888 => 8,
        _ => return None,
    };
    let range = in_use.connector.max_bpc?;
    range.includes(bits).then_some(ScanoutMaxBpc {
        connector: in_use.connector.handler,
        property: range.handle,
        bits,
    })
}

impl Drm {
    fn init_drm_outputs(
        drm: &DrmFd,
        renderer: &mut dyn Renderer,
        gbm: &GbmDevice,
        drm_resources: &mut DrmResources,
        existing: &BTreeMap<u32, DrmOutput>,
        leases: &lease::DrmLeaseManager,
        color_for: &impl Fn(&str) -> crate::config::OutputColorConfig,
    ) -> BTreeMap<u32, DrmOutput> {
        let leased_crtcs = leases.leased_crtcs();
        let leased_planes = leases.leased_planes();
        // Startup has no output yet. A hotplug leaves the outputs that exist alone:
        // their connectors are not candidates and their CRTCs are not free.
        let connectors: BTreeMap<_, _> = drm_resources
            .connectors
            .iter()
            .filter(|(handle, _)| {
                !existing
                    .values()
                    .any(|output| !output.unplugged && output.in_use.connector.handler == **handle)
            })
            .map(|(handle, connector)| (*handle, connector.clone()))
            .collect();
        let crtcs: BTreeMap<_, _> = drm_resources
            .crtcs
            .iter()
            .filter(|(handle, _)| {
                !leased_crtcs.contains(handle)
                    && !existing
                        .values()
                        .any(|output| output.in_use.crtc.handle == **handle)
            })
            .map(|(handle, crtc)| (*handle, crtc.clone()))
            .collect();
        let mut claimed_planes: HashSet<PlaneId> = leased_planes.into_iter().collect();
        for output in existing.values() {
            claimed_planes.insert(output.in_use.planes[output.in_use.primary_plane_index].handle);
            if let Some(cursor) = output.in_use.cursor_plane() {
                claimed_planes.insert(cursor.handle);
            }
            claimed_planes.extend(output.in_use.overlay_planes().map(|plane| plane.handle));
        }
        let mut outputs = BTreeMap::new();
        let mut selected = Self::find_valid_connectors(
            &connectors,
            &crtcs,
            &drm_resources.planes,
            &claimed_planes,
        );
        Self::reset_stale_pipelines(drm, drm_resources, &crtcs, &mut selected);
        for in_use in selected {
            let drm_crtc_id = in_use.crtc_id();
            let name = in_use.connector.interface_name.clone();
            let crtc_handle = in_use.crtc.handle;
            let inherited = in_use.inherits_live_crtc();
            match Self::init_drm_output(drm, renderer, gbm, in_use, color_for) {
                Ok(output) => {
                    outputs.insert(drm_crtc_id, output);
                }
                Err(error) => {
                    log::error!("skipping connector {name}: {error}");
                    if inherited {
                        let reset = BTreeSet::from([crtc_handle]);
                        let changes = build_crtc_reset_request(
                            &reset,
                            &drm_resources.crtcs,
                            &drm_resources.connectors,
                            &drm_resources.planes,
                        );
                        match drm
                            .kms()
                            .atomic_commit(&changes, AtomicCommitFlags::ALLOW_MODESET, 0)
                        {
                            Ok(()) => mark_crtcs_disabled_in_resources(
                                &mut drm_resources.crtcs,
                                &mut drm_resources.connectors,
                                &mut drm_resources.planes,
                                &reset,
                            ),
                            Err(reset_err) => {
                                log::warn!(
                                    "could not switch off failed inherited CRTC {reset:?}: {reset_err}"
                                );
                            }
                        }
                    }
                }
            }
        }
        outputs
    }

    fn init_drm_output(
        drm: &DrmFd,
        renderer: &mut dyn Renderer,
        gbm: &GbmDevice,
        in_use: ConnectorInUse,
        color_for: &impl Fn(&str) -> crate::config::OutputColorConfig,
    ) -> Result<DrmOutput, String> {
        let mut candidate_modes = preferred_resolution_modes_by_refresh(&in_use.connector.modes);
        if candidate_modes.is_empty() {
            if let Some(mode) = in_use.connector.preferred_mode {
                candidate_modes.push(mode);
            }
        }
        if candidate_modes.is_empty() {
            return Err("connector has no mode".into());
        }
        let (primary_plane, _) = in_use.primary_plane();
        let explicit_sync = renderer.capabilities().explicit_sync;
        let render_sync_mode = if explicit_sync && primary_plane.supports_explicit_sync() {
            log::info!(
                "Using explicit compositor sync: connector={} plane={:?} in_fence_fd={:?}",
                in_use.connector.interface_name,
                primary_plane.handle,
                primary_plane.in_fence_fd
            );
            RenderSyncMode::ExplicitInFence
        } else {
            log::warn!(
                "Falling back to blocking GL sync: connector={} plane={:?} renderer_explicit_sync={} plane_in_fence_fd={}",
                in_use.connector.interface_name,
                primary_plane.handle,
                explicit_sync,
                primary_plane.supports_explicit_sync()
            );
            RenderSyncMode::BlockingFinishFallback
        };

        let color = color_for(&in_use.connector.interface_name);
        let hdr = (color.mode == crate::config::OutputColorMode::Hdr)
            .then(|| {
                crate::color::hdr::prepare(
                    crate::color::hdr::HdrRequest {
                        white: color.reference_white(true),
                        min_luminance: color.min_luminance,
                        max_luminance: color.max_luminance,
                        max_fall: color.max_fall,
                    },
                    in_use.connector.display_hdr(),
                )
            })
            .flatten();
        let metadata = hdr.as_ref().map(crate::color::hdr::metadata_bytes);
        let ten_bit_allowed = crate::config::ten_bit_scanout(&color, metadata.is_some())
            && in_use
                .connector
                .max_bpc
                .is_none_or(|range| range.includes(10));
        let fourcc = preferred_scanout_fourcc(ten_bit_allowed, |fourcc| {
            renderer_render_modifiers(renderer, fourcc)
                .zip(in_use.primary_plane_modifiers(fourcc))
                .is_some_and(|(rm, pm)| !intersect_scanout_modifiers(rm, pm).is_empty())
        });

        let mut chosen = None;
        let mut last_error = String::new();
        for drm_mode in candidate_modes {
            let Some(configured_mode) = OutputMode::from_drm_mode(&drm_mode) else {
                last_error =
                    format!("connector {} mode is not usable", in_use.connector.interface_name);
                continue;
            };
            let (hdisplay, vdisplay) = drm_mode.size();
            // A CRTC that is off, lit for another connector, or on another mode has no
            // mode/routing to inherit: the first frame programs both.
            let mode_blob_id = if in_use.inherits_live_crtc_mode(drm_mode) {
                None
            } else {
                let id = drm
                    .kms()
                    .create_blob_typed(drm_mode.raw())
                    .map(|id| u64::from(id.raw()))
                    .map_err(|error| format!("mode blob: {error}"))?;
                Some(id)
            };
            let mut programmed = None;
            let mut programmed_metadata = None;
            for (attempt_fourcc, attempt_hdr) in scanout_attempts(fourcc, metadata.is_some()) {
                let bytes = attempt_hdr.then_some(metadata).flatten();
                match Self::program_scanout_buffers(
                    drm,
                    renderer,
                    gbm,
                    &in_use,
                    mode_blob_id,
                    attempt_fourcc,
                    hdisplay,
                    vdisplay,
                    (u32::from(hdisplay), u32::from(vdisplay)),
                    bytes.as_ref(),
                ) {
                    Ok(result) => {
                        programmed = Some(result);
                        programmed_metadata = bytes;
                        break;
                    }
                    Err(error) => {
                        log::warn!(
                            "scanout for {} mode={}x{}@{:.3}Hz format={attempt_fourcc:?} hdr={attempt_hdr} failed ({error})",
                            in_use.connector.interface_name,
                            hdisplay,
                            vdisplay,
                            configured_mode.refresh_millihz as f64 / 1000.0,
                        );
                        last_error = error;
                    }
                }
            }
            if let Some(programmed) = programmed {
                chosen = Some((
                    drm_mode,
                    configured_mode,
                    mode_blob_id,
                    programmed,
                    programmed_metadata,
                ));
                break;
            }
            if let Some(blob) = mode_blob_id {
                drm.destroy_blob_u64(blob);
            }
        }
        let Some((drm_mode, configured_mode, mode_blob_id, programmed, programmed_metadata)) =
            chosen
        else {
            return Err(last_error);
        };
        let (hdisplay, vdisplay) = drm_mode.size();
        log::info!(
            "Selected output: connector={} crtc={:?} plane={:?} mode={}x{}@{:.3}Hz modifiers={:?}",
            in_use.connector.interface_name,
            in_use.crtc.handle,
            primary_plane.handle,
            hdisplay,
            vdisplay,
            configured_mode.refresh_millihz as f64 / 1000.0,
            in_use.primary_plane_modifiers(fourcc)
        );
        let ProgrammedScanout { buffers, geometry, max_bpc, hdr_blob, hdr_off_rejected } =
            programmed;
        log::info!(
            "deferred initial modeset until the first rendered frame: connector={} crtc={:?} mode={}x{} format={:?}",
            in_use.connector.interface_name,
            in_use.crtc.handle,
            hdisplay,
            vdisplay,
            buffers[0].bo.dmabuf().map(|dmabuf| dmabuf.format.drm)
        );

        let mut color_state = OutputColorState::default();
        color_state.arm_for_crtc_properties(&in_use.crtc.color);

        Ok(DrmOutput {
            in_use,
            color_state,
            presentation_transform: OutputPresentationTransform::FlipY,
            render_sync_mode,
            pipeline: output_pipeline::OutputPipeline::new(buffers),
            cursor_slots: [None, None],
            cursor_plane_supported: true,
            cursor_plane_state: CursorPlaneState::Ready,
            cursor_animation_delay_msec: None,
            allow_in_fence_fd: true,
            allow_fb_damage_clips: true,
            committed_configured_mode: configured_mode.clone(),
            committed_drm_mode: drm_mode,
            configured_mode,
            drm_mode,
            staged_mode: None,
            tested_mode: None,
            hw_kms_rejected_probe: None,
            gpu_supersample_size: None,
            retired_mode: None,
            retiring_mode_buffers: None,
            pending_modeset: Some(PendingModeset {
                geometry,
                crtc: mode_blob_id.map(|mode_blob_id| PendingCrtc { mode_blob_id }),
            }),
            committed_primary_geometry: None,
            committed_primary_color_pipeline: false,
            committed_cursor: None,
            committed_vrr_enabled: None,
            committed_fb_kind: None,
            committed_overlay_planes: Vec::new(),
            last_overlay_surface_keys: Vec::new(),
            async_flip_rejections: 0,
            scanout_backoff: ScanoutRejectionBackoff::default(),
            scanout_max_bpc: max_bpc,
            committed_scanout_max_bpc: max_bpc,
            desired_hdr: programmed_metadata,
            programmed_hdr: if hdr_off_rejected { Some(ProgrammedHdr::Off) } else { None },
            held_hdr_blob: hdr_blob
                .zip(programmed_metadata)
                .map(|(id, bytes)| HeldHdrBlob { id, bytes }),
            hdr_kms_rejected: (metadata.is_some() && programmed_metadata.is_none())
                || hdr_off_rejected,
            desired_content_type: DRM_CONTENT_TYPE_NO_DATA,
            programmed_content_type: None,
            content_type_rejected: false,
            last_content_type_write: None,
            crtc_powered: true,
            layout_disabled: false,
            unplugged: false,
        })
    }

    fn program_scanout_buffers(
        drm: &DrmFd,
        renderer: &mut dyn Renderer,
        gbm: &GbmDevice,
        in_use: &ConnectorInUse,
        mode_blob_id: Option<u64>,
        fourcc: DrmFourcc,
        hdisplay: u16,
        vdisplay: u16,
        fb_size: (u32, u32),
        hdr_metadata: Option<&[u8; 32]>,
    ) -> Result<ProgrammedScanout, String> {
        let (primary_plane, _) = in_use.primary_plane();
        let buffers: [_; 2] = [
            Self::make_render_buffer(drm, renderer, gbm, in_use, fb_size, fourcc, false)
                .map_err(|error| format!("render buffer #0: {error}"))?,
            Self::make_render_buffer(drm, renderer, gbm, in_use, fb_size, fourcc, false)
                .map_err(|error| format!("render buffer #1: {error}"))?,
        ];
        let geometry = primary_plane_geometry_scaled(
            u64::from(fb_size.0),
            u64::from(fb_size.1),
            u64::from(hdisplay),
            u64::from(vdisplay),
        );
        let max_bpc = scanout_max_bpc(in_use, fourcc);
        let hdr_blob = match hdr_metadata {
            Some(bytes) => {
                if in_use.connector.hdr.is_none() {
                    return Err(
                        "connector is missing Colorspace or HDR_OUTPUT_METADATA".to_string()
                    );
                }
                let blob_id = drm
                    .kms()
                    .create_blob(bytes)
                    .map(|id| u64::from(id.raw()))
                    .map_err(|error| format!("HDR metadata blob: {error}"))?;
                Some(blob_id)
            }
            None => None,
        };
        let build_request = |include_hdr_off: bool| -> AtomicReq {
            let mut changes = AtomicReq::new();
            changes.set(primary_plane.handle, primary_plane.fb_id, Some(buffers[0].drm_fb.id()));
            changes.set(primary_plane.handle, primary_plane.crtc_id, Some(in_use.crtc.handle));
            append_primary_plane_geometry(&mut changes, primary_plane.commit_props(), geometry);
            if let Some(mode_blob_id) = mode_blob_id {
                // The same CRTC, connector and plane writes the first frame commits.
                append_pending_crtc_properties(
                    &mut changes,
                    PendingCrtcCommit {
                        crtc: in_use.crtc.handle,
                        active_prop: in_use.crtc.active_prop,
                        mode_id_prop: in_use.crtc.mode_id_prop,
                        connector: in_use.connector.handler,
                        connector_crtc_prop: in_use.connector.crtc_id_prop,
                        mode_blob_id,
                        link_status_good: in_use.connector.link_status_reset(),
                    },
                );
            }
            for (handle, fb_id, crtc_id) in stale_non_primary_planes(in_use, true) {
                detach_plane(&mut changes, handle, fb_id, crtc_id);
            }
            if let Some(setting) = max_bpc {
                changes.set(setting.connector, setting.property, setting.bits);
            }
            if let Some(vrr_prop) = in_use.crtc.vrr_enabled_prop {
                changes.set(in_use.crtc.handle, vrr_prop, false);
            }
            append_crtc_color_clear_properties(
                &mut changes,
                in_use.crtc.handle,
                &in_use.crtc.color,
            );
            if let Some(blob_id) = hdr_blob {
                let properties = in_use
                    .connector
                    .hdr
                    .expect("connector HDR properties checked when creating hdr_blob");
                changes.set(in_use.connector.handler, properties.colorspace, properties.bt2020_rgb);
                changes.set(in_use.connector.handler, properties.metadata, blob_id);
            } else if include_hdr_off {
                append_connector_hdr_off_properties(
                    &mut changes,
                    in_use.connector.handler,
                    in_use.connector.hdr,
                );
            }
            changes
        };
        // Test the plane state without replacing the framebuffer already on screen.
        // The first rendered frame commits the same geometry with ALLOW_MODESET.
        let test_flags = AtomicCommitFlags::ALLOW_MODESET | AtomicCommitFlags::TEST_ONLY;
        match drm.kms().atomic_commit(&build_request(true), test_flags, 0) {
            Ok(()) => Ok(ProgrammedScanout {
                buffers,
                geometry,
                max_bpc,
                hdr_blob,
                hdr_off_rejected: false,
            }),
            Err(error)
                if hdr_metadata.is_none()
                    && in_use.connector.hdr.is_some()
                    && error.raw_os_error() == Some(libc::EINVAL) =>
            {
                match drm.kms().atomic_commit(&build_request(false), test_flags, 0) {
                    Ok(()) => {
                        log::warn!(
                            "initial modeset for {} rejected SDR HDR-off normalization (EINVAL); leaving HDR properties untouched",
                            in_use.connector.interface_name
                        );
                        Ok(ProgrammedScanout {
                            buffers,
                            geometry,
                            max_bpc,
                            hdr_blob: None,
                            hdr_off_rejected: true,
                        })
                    }
                    Err(retry_error) => Err(format!(
                        "initial modeset connector={} crtc={:?} mode={}x{} format={fourcc:?}: {retry_error}",
                        in_use.connector.interface_name, in_use.crtc.handle, hdisplay, vdisplay
                    )),
                }
            }
            Err(error) => {
                if let Some(blob_id) = hdr_blob {
                    drm.destroy_blob_u64(blob_id);
                }
                Err(format!(
                    "initial modeset connector={} crtc={:?} mode={}x{} format={fourcc:?}: {error}",
                    in_use.connector.interface_name, in_use.crtc.handle, hdisplay, vdisplay
                ))
            }
        }
    }

    fn make_render_buffer(
        drm: &DrmFd,
        renderer: &mut dyn Renderer,
        gbm: &GbmDevice,
        in_use: &ConnectorInUse,
        fb_size: (u32, u32),
        fourcc: DrmFourcc,
        is_cursor: bool,
    ) -> std::io::Result<RenderBuffer> {
        let Some(plane_modifiers) = in_use.primary_plane_modifiers(fourcc) else {
            return Err(std::io::Error::other(format!("primary plane has no {fourcc:?} format")));
        };
        let Some(renderer_modifiers) = renderer_render_modifiers(renderer, fourcc) else {
            return Err(std::io::Error::other(format!("renderer has no {fourcc:?} render format")));
        };
        let modifiers = intersect_scanout_modifiers(renderer_modifiers, plane_modifiers);
        if modifiers.is_empty() {
            return Err(std::io::Error::other("no modifiers shared by the renderer and the plane"));
        }

        let mut flags = UseFlags::RENDERING | UseFlags::SCANOUT;
        if is_cursor {
            flags |= UseFlags::LINEAR;
        }

        let Some(bo) =
            gbm.try_create_scanout_bo_with_size(fb_size.0, fb_size.1, fourcc, flags, &modifiers)
        else {
            return Err(std::io::Error::other(format!(
                "GBM could not allocate a {fourcc:?} scanout buffer"
            )));
        };
        let Some(dmabuf) = bo.dmabuf() else {
            return Err(std::io::Error::other("GBM buffer did not export a dmabuf"));
        };
        log::debug!(
            "Created scanout GBM buffer: size={}x{} modifier={:?} planes={}",
            dmabuf.width,
            dmabuf.height,
            dmabuf.modifier,
            dmabuf.planes.len()
        );
        let drm_fb = match Self::add_framebuffer(drm, dmabuf) {
            Ok(framebuffer) => framebuffer,
            Err(error) => {
                log::error!(
                    "Failed to create DRM framebuffer: size={}x{} format={} modifier={:?} flags={:?} error={:?}",
                    dmabuf.width,
                    dmabuf.height,
                    dmabuf.format.name,
                    dmabuf.modifier,
                    flags,
                    error
                );
                return Err(error);
            }
        };
        let width = dmabuf.width;
        let height = dmabuf.height;
        let target = renderer.import_output_target(dmabuf).map_err(|error| {
            std::io::Error::other(format!("renderer output import failed: {error}"))
        })?;
        let capture_sampleable =
            !is_cursor && crate::capture_dmabuf::probe_capture_sampleable(renderer, dmabuf);

        Ok(RenderBuffer {
            capture_source: None,
            width,
            height,
            capture_sampleable,
            target: ManuallyDrop::new(target),
            drm_fb: ManuallyDrop::new(drm_fb),
            bo: ManuallyDrop::new(bo),
        })
    }

    fn add_framebuffer(drm: &DrmFd, dmabuf: &DmaBuf) -> std::io::Result<DrmFrameBuffer> {
        if dmabuf.planes.is_empty() || dmabuf.planes.len() > 4 {
            return Err(std::io::Error::other("dmabuf plane count is outside 1..=4"));
        }
        let mut modifier = Modifier::ZERO;
        let mut flags = FbCmd2Flags::empty();
        if dmabuf.modifier != Modifier::INVALID && dmabuf.modifier != Modifier::LINEAR {
            modifier = dmabuf.modifier;
            flags |= FbCmd2Flags::MODIFIERS;
        }

        const N: usize = 4;
        let (mut strides, mut offsets, mut handles, mut modifiers) =
            ([0u32; N], [0u32; N], [0u32; N], [0u64; N]);
        let imported = match import_plane_handles(dmabuf.planes.len(), |index| {
            prime_fd_to_gem_handle(drm, dmabuf.planes[index].fd.as_raw_fd())
        }) {
            Ok(imported) => imported,
            Err((imported, error)) => {
                close_imported_gem_handles(drm, &imported);
                return Err(error);
            }
        };
        for (index, handle) in imported.iter().copied().enumerate() {
            let plane = &dmabuf.planes[index];
            strides[index] = plane.stride;
            offsets[index] = plane.offset;
            modifiers[index] = modifier.0;
            handles[index] = handle;
        }

        let fb_id = match drm.kms().add_framebuffer(&FbParams {
            width: dmabuf.width as u32,
            height: dmabuf.height as u32,
            fourcc: dmabuf.format.drm,
            handles: handles.map(GemHandle::new),
            pitches: strides,
            offsets,
            modifiers: flags.contains(FbCmd2Flags::MODIFIERS).then_some(modifiers),
            flags,
        }) {
            Ok(fb_id) => fb_id,
            Err(error) => {
                close_imported_gem_handles(drm, &imported);
                return Err(error);
            }
        };
        close_imported_gem_handles(drm, &imported);

        Ok(DrmFrameBuffer { drm: drm.clone(), handle: fb_id })
    }

    fn find_valid_connectors(
        connectors: &BTreeMap<ConnectorId, Connector>,
        crtcs: &BTreeMap<CrtcId, Crtc>,
        planes: &BTreeMap<PlaneId, Plane>,
        claimed_planes: &HashSet<PlaneId>,
    ) -> Vec<ConnectorInUse> {
        let plane_id = |handle: PlaneId| handle.raw();
        let has_unclaimed_primary = |crtc: &Crtc| {
            crtc.possible_planes.iter().any(|handle| {
                !claimed_planes.contains(handle)
                    && planes.get(handle).is_some_and(|plane| {
                        let PlaneType::Primary = plane.kind else { return false };
                        plane.formats.contains_key(&DrmFourcc::Xrgb8888)
                    })
            })
        };
        let plane_choice =
            |crtc: &Crtc, kind: PlaneType, fourcc: DrmFourcc, claimed: &HashSet<PlaneId>| {
                let mut candidates: Vec<PlaneId> = crtc
                    .possible_planes
                    .iter()
                    .copied()
                    .filter(|handle| {
                        !claimed.contains(handle)
                            && planes.get(handle).is_some_and(|plane| {
                                plane.kind == kind && plane.formats.contains_key(&fourcc)
                            })
                    })
                    .collect();
                candidates.sort_by_key(|handle| {
                    let plane = &planes[handle];
                    (
                        plane.crtc_handle != Some(crtc.handle),
                        plane.crtc_handle.is_some(),
                        plane_id(*handle),
                    )
                });
                let current = candidates.iter().copied().find(|handle| {
                    planes
                        .get(handle)
                        .is_some_and(|p| p.crtc_handle == Some(crtc.handle))
                });
                CrtcChoice { current, candidates }
            };

        let connected: Vec<&Connector> = connectors
            .values()
            .filter(|connector| matches!(connector.state, ConnectorState::Connected))
            .filter(|connector| {
                if connector.non_desktop {
                    log::info!("Skipping non-desktop connector {}", connector.interface_name);
                    false
                } else {
                    true
                }
            })
            .collect();
        // A CRTC that is off is as good as a lit one: the first commit is then a full
        // modeset. Only a CRTC without an unclaimed usable primary plane is left out.
        let choices: Vec<CrtcChoice<CrtcId>> = connected
            .iter()
            .map(|connector| CrtcChoice {
                current: connector.current_crtc,
                candidates: connector
                    .crtcs
                    .iter()
                    .copied()
                    .filter(|handle| crtcs.get(handle).is_some_and(has_unclaimed_primary))
                    .collect(),
            })
            .collect();

        let matched: Vec<(&Connector, &Crtc)> = connected
            .into_iter()
            .zip(assign_crtcs(&choices))
            .filter_map(|(connector, crtc)| {
                crtc.and_then(|handle| crtcs.get(&handle))
                    .map(|crtc| (connector, crtc))
            })
            .collect();

        // Pass 1: Bipartite primary-plane matching so constrained CRTCs are not starved.
        let primary_choices: Vec<CrtcChoice<PlaneId>> = matched
            .iter()
            .map(|(_, crtc)| {
                plane_choice(crtc, PlaneType::Primary, DrmFourcc::Xrgb8888, claimed_planes)
            })
            .collect();
        let mut claimed = claimed_planes.clone();
        let with_primary: Vec<(&Connector, &Crtc, PlaneId)> = matched
            .into_iter()
            .zip(assign_crtcs(&primary_choices))
            .filter_map(|((connector, crtc), primary)| {
                primary.map(|primary_handle| {
                    claimed.insert(primary_handle);
                    (connector, crtc, primary_handle)
                })
            })
            .collect();

        // Pass 2: Bipartite cursor-plane matching across surviving CRTCs.
        let cursor_choices: Vec<CrtcChoice<PlaneId>> = with_primary
            .iter()
            .map(|(_, crtc, _)| {
                plane_choice(crtc, PlaneType::Cursor, DrmFourcc::Argb8888, &claimed)
            })
            .collect();
        let cursor_assignments = assign_crtcs(&cursor_choices);
        for handle in cursor_assignments.iter().flatten() {
            claimed.insert(*handle);
        }

        // Claim above-primary overlay planes greedily per output before Pass 3 so
        // Pass 3's stale-plane scan does not re-add them or let another CRTC claim them.
        let mut overlay_assignments: Vec<Vec<PlaneId>> = Vec::with_capacity(with_primary.len());
        for (_, crtc, primary_handle) in &with_primary {
            let primary_zpos = planes.get(primary_handle).and_then(|plane| plane.zpos);
            let mut candidates: Vec<PlaneId> = crtc
                .possible_planes
                .iter()
                .copied()
                .filter(|handle| {
                    !claimed.contains(handle)
                        && planes.get(handle).is_some_and(|plane| {
                            plane.kind == PlaneType::Overlay
                                && (plane.crtc_handle.is_none()
                                    || plane.crtc_handle == Some(crtc.handle))
                                && plane
                                    .zpos
                                    .zip(primary_zpos)
                                    .is_none_or(|(overlay_z, primary_z)| overlay_z > primary_z)
                        })
                })
                .collect();
            candidates.sort_by_key(|handle| {
                let plane = &planes[handle];
                (plane.crtc_handle != Some(crtc.handle), plane_id(*handle))
            });
            for &handle in &candidates {
                claimed.insert(handle);
            }
            overlay_assignments.push(candidates);
        }

        // Pass 3: Assemble CRTC-scoped owned + stale attached planes sorted by handle ID.
        let mut outputs = Vec::with_capacity(with_primary.len());
        for (((connector, crtc, primary_handle), cursor_handle), overlay_handles) in with_primary
            .into_iter()
            .zip(cursor_assignments)
            .zip(overlay_assignments)
        {
            let mut plane_handles = vec![primary_handle];
            if let Some(cursor) = cursor_handle {
                plane_handles.push(cursor);
            }
            plane_handles.extend(overlay_handles.iter().copied());
            plane_handles.extend(crtc.possible_planes.iter().copied().filter(|handle| {
                !claimed.contains(handle)
                    && planes
                        .get(handle)
                        .is_some_and(|plane| plane.crtc_handle == Some(crtc.handle))
            }));
            let mut output_planes: Vec<Plane> = plane_handles
                .into_iter()
                .filter_map(|handle| planes.get(&handle).cloned())
                .collect();
            output_planes.sort_by_key(|plane| plane_id(plane.handle));
            let primary_plane_index = output_planes
                .iter()
                .position(|plane| plane.handle == primary_handle)
                .expect("claimed primary plane must be in output planes");
            let cursor_plane_index = cursor_handle.and_then(|handle| {
                output_planes
                    .iter()
                    .position(|plane| plane.handle == handle)
            });
            let overlay_set: HashSet<PlaneId> = overlay_handles.into_iter().collect();
            let overlay_plane_indices = output_planes
                .iter()
                .enumerate()
                .filter_map(|(index, plane)| overlay_set.contains(&plane.handle).then_some(index))
                .collect();
            outputs.push(ConnectorInUse {
                crtc: crtc.clone(),
                connector: connector.clone(),
                planes: output_planes,
                primary_plane_index,
                cursor_plane_index,
                overlay_plane_indices,
            });
        }

        outputs
    }

    /// Switch off the CRTCs `crtcs_to_reset` names, with the connectors and planes still
    /// routed to them, so each output's full modeset starts from a disabled pipeline
    /// whatever order the outputs commit in.
    fn reset_stale_pipelines(
        drm: &DrmFd,
        drm_resources: &mut DrmResources,
        free_crtcs: &BTreeMap<CrtcId, Crtc>,
        selected: &mut [ConnectorInUse],
    ) {
        let reset =
            crtcs_to_reset(selected, free_crtcs, &drm_resources.connectors, &drm_resources.planes);
        if reset.is_empty() {
            return;
        }
        let changes = build_crtc_reset_request(
            &reset,
            &drm_resources.crtcs,
            &drm_resources.connectors,
            &drm_resources.planes,
        );
        match drm
            .kms()
            .atomic_commit(&changes, AtomicCommitFlags::ALLOW_MODESET, 0)
        {
            Ok(()) => {
                mark_crtcs_disabled_in_resources(
                    &mut drm_resources.crtcs,
                    &mut drm_resources.connectors,
                    &mut drm_resources.planes,
                    &reset,
                );
                for in_use in selected {
                    if reset.contains(&in_use.crtc.handle) {
                        in_use.crtc.active = false;
                        in_use.crtc.current_mode = None;
                    }
                }
            }
            Err(error) => {
                log::warn!("could not switch off stale CRTCs {reset:?}: {error}");
            }
        }
    }

    fn make_crtc(
        drm: &DrmFd,
        index: usize,
        crtc: CrtcId,
        planes: &BTreeMap<PlaneId, Plane>,
    ) -> Option<(CrtcId, Crtc)> {
        let possible_planes: HashSet<_> = planes
            .iter()
            .filter(|(_, plane)| plane.possible_crtcs & (1 << index) != 0)
            .map(|(handle, _)| *handle)
            .collect();

        let props = match Self::readable_properties(drm, crtc) {
            Ok(props) => props,
            Err(error) => {
                log::warn!("skipping DRM CRTC {crtc:?}: {error}");
                return None;
            }
        };

        let current_mode = drm.kms().crtc(crtc).ok().and_then(|info| info.mode);
        let handle = crtc;
        let crtc = Crtc {
            handle,
            index,
            possible_planes,
            active: props.get("ACTIVE").map(|(v, _)| *v != 0).unwrap_or(false),
            active_prop: props.get("ACTIVE").map(|(_, info)| info.id),
            current_mode,
            owned_mode_blob_id: None,
            mode_id_prop: props.get("MODE_ID").map(|(_, info)| info.id),
            color: CrtcColorProperties {
                gamma_lut: props.get("GAMMA_LUT").map(|(_, info)| info.id),
                gamma_lut_size: props
                    .get("GAMMA_LUT_SIZE")
                    .map(|(value, _)| *value as u32)
                    .unwrap_or(0),
                degamma_lut: props.get("DEGAMMA_LUT").map(|(_, info)| info.id),
                ctm: props.get("CTM").map(|(_, info)| info.id),
            },
            vrr_enabled_prop: props.get("VRR_ENABLED").map(|(_, info)| info.id),
            vrr_enabled: false,
        };

        Some((handle, crtc))
    }

    fn make_encoder(
        drm: &DrmFd,
        encoder: EncoderId,
        crtcs: &BTreeMap<CrtcId, Crtc>,
    ) -> Option<(EncoderId, Encoder)> {
        let info = drm.kms().encoder(encoder).ok()?;
        let possible_crtcs: HashSet<_> = crtcs
            .iter()
            .filter(|(_, crtc)| info.possible_crtcs & (1 << crtc.index) != 0)
            .map(|(handle, _)| *handle)
            .collect();

        let handle = encoder;
        let encoder = Encoder { handle, possible_crtcs };
        Some((handle, encoder))
    }

    fn make_plane(drm: &DrmFd, plane: PlaneId) -> Option<(PlaneId, Plane)> {
        let get_kind = |props: &BTreeMap<String, (u64, PropertyInfo)>| {
            let Some((value, prop)) = props.get("type") else {
                return None;
            };

            let PropertyValueType::Enum(values) = &prop.value_type else {
                return None;
            };

            values
                .iter()
                .find(|v| v.value == *value)
                .and_then(|value| match value.name.as_str() {
                    "Primary" => Some(PlaneType::Primary),
                    "Cursor" => Some(PlaneType::Cursor),
                    "Overlay" => Some(PlaneType::Overlay),
                    _ => None,
                })
        };

        let info = match drm.kms().plane(plane) {
            Ok(info) => info,
            Err(error) => {
                log::warn!("skipping DRM plane {plane:?}: {error}");
                return None;
            }
        };
        let props = match Self::readable_properties(drm, plane) {
            Ok(props) => props,
            Err(error) => {
                log::warn!("skipping DRM plane {plane:?}: {error}");
                return None;
            }
        };

        let formats = match props.get("IN_FORMATS") {
            Some((prop, _)) => match get_in_formats(drm, *prop) {
                Ok(formats) => formats
                    .into_iter()
                    .filter(|format| !format.modifiers.is_empty())
                    .filter_map(|format| known_format(format.format).map(|our| (format, our)))
                    .map(|(in_format, format)| {
                        let plane_format =
                            PlaneFormat { format: *format, modifiers: in_format.modifiers };
                        (in_format.format, plane_format)
                    })
                    .collect(),
                Err(error) => {
                    log::warn!("skipping DRM plane {plane:?}: {error}");
                    return None;
                }
            },
            None => info
                .formats
                .iter()
                .filter_map(|id| DrmFourcc::try_from(*id).ok())
                .filter_map(|id| known_format(id).map(|format| (id, format)))
                .map(|(id, format)| {
                    let plane_format = PlaneFormat {
                        format: *format,
                        modifiers: [Modifier::INVALID].into_iter().collect(),
                    };
                    (id, plane_format)
                })
                .collect::<HashMap<_, _>>(),
        };

        let get_geometry = |x: &str, y: &str, w: &str, h: &str| -> Option<Geometry> {
            let get_prop =
                |(value, info): &(u64, PropertyInfo)| Property { value: *value, handle: info.id };
            Some(Geometry {
                x: props.get(x).map(get_prop)?,
                y: props.get(y).map(get_prop)?,
                width: props.get(w).map(get_prop)?,
                height: props.get(h).map(get_prop)?,
            })
        };
        let get_handle = |s: &str| props.get(s).map(|(_, info)| info.id);

        let kind = get_kind(&props)?;
        let crtc_geometry = get_geometry("CRTC_X", "CRTC_Y", "CRTC_W", "CRTC_H")?;
        let src_geometry = get_geometry("SRC_X", "SRC_Y", "SRC_W", "SRC_H")?;
        let possible_crtcs = info.possible_crtcs;
        let fb_id = get_handle("FB_ID")?;
        let crtc_id = get_handle("CRTC_ID")?;
        let in_fence_fd = props.get("IN_FENCE_FD").map(|(_, info)| info.id);
        let fb_damage_clips = props.get("FB_DAMAGE_CLIPS").map(|(_, info)| info.id);
        let hotspot_x = props.get("HOTSPOT_X").map(|(_, info)| info.id);
        let hotspot_y = props.get("HOTSPOT_Y").map(|(_, info)| info.id);
        let yuv = {
            let color_encoding_prop = props.get("COLOR_ENCODING");
            let color_range_prop = props.get("COLOR_RANGE");
            YuvPlaneProps {
                color_encoding: color_encoding_prop.map(|(_, info)| info.id),
                encoding_bt601: color_encoding_prop
                    .and_then(|(_, info)| colorspace_enum(info, b"ITU-R BT.601 YCbCr")),
                encoding_bt709: color_encoding_prop
                    .and_then(|(_, info)| colorspace_enum(info, b"ITU-R BT.709 YCbCr")),
                encoding_bt2020: color_encoding_prop
                    .and_then(|(_, info)| colorspace_enum(info, b"ITU-R BT.2020 YCbCr")),
                color_range: color_range_prop.map(|(_, info)| info.id),
                range_limited: color_range_prop
                    .and_then(|(_, info)| colorspace_enum(info, b"YCbCr limited range")),
                range_full: color_range_prop
                    .and_then(|(_, info)| colorspace_enum(info, b"YCbCr full range")),
            }
        };
        let zpos = props.get("zpos").map(|(value, _)| *value);
        let color_pipelines = color_pipeline::probe_plane_color_pipelines(drm, &props);
        let size_hints = match props
            .get("SIZE_HINTS")
            .and_then(|&(blob_id, _)| u32::try_from(blob_id).ok().and_then(BlobId::new))
        {
            Some(id) => match drm.kms().property_blob(id) {
                Ok(blob) => parse_plane_size_hints(&blob),
                Err(error) => {
                    log::debug!(
                        "Failed to read SIZE_HINTS blob {} on DRM plane {plane:?}: {error}",
                        id.raw()
                    );
                    Vec::new()
                }
            },
            None => Vec::new(),
        };

        let handle = plane;
        let plane = Plane {
            handle,
            kind,
            crtc: crtc_geometry,
            src: src_geometry,
            formats,
            possible_crtcs,
            crtc_handle: info.crtc,
            fb_handle: info.fb,
            fb_id,
            crtc_id,
            in_fence_fd,
            fb_damage_clips,
            hotspot_x,
            hotspot_y,
            size_hints,
            yuv,
            zpos,
            color_pipelines,
        };

        Some((handle, plane))
    }

    fn make_connector(
        drm: &DrmFd,
        connector_handle: ConnectorId,
        encoders: &BTreeMap<EncoderId, Encoder>,
    ) -> Option<(ConnectorId, Connector)> {
        let connector = match drm.kms().connector(connector_handle, true) {
            Ok(connector) => connector,
            Err(error) => {
                log::warn!("skipping DRM connector {connector_handle:?}: {error}");
                return None;
            }
        };

        let props = match Self::readable_properties(drm, connector_handle) {
            Ok(props) => props,
            Err(error) => {
                log::warn!("skipping DRM connector {connector_handle:?}: {error}");
                return None;
            }
        };

        let edid_bytes = props
            .get("EDID")
            .and_then(|(value, _)| u32::try_from(*value).ok().and_then(BlobId::new))
            .and_then(|id| drm.kms().property_blob(id).ok());
        let cta = edid_bytes
            .as_deref()
            .map(edid_cta::parse)
            .unwrap_or_default();
        let edid = edid_bytes
            .map(std::io::Cursor::new)
            .and_then(|mut blob| edid_rs::parse(&mut blob).ok());

        let crtcs: BTreeSet<_> = connector
            .encoders
            .iter()
            .filter_map(|encoder| encoders.get(encoder))
            .flat_map(|encoder| encoder.possible_crtcs.iter().copied())
            .collect();

        let (modes, preferred_mode) = filter_supported_connector_modes(&connector.modes);

        let state = connector.state;

        let (mm_width, mm_height) = connector.size.unwrap_or((0, 0));

        // dbg!(&edid);

        let mut manufacturer_id = String::new();
        let mut model_name = None;
        if let Some(edid) = &edid {
            manufacturer_id = edid.product.manufacturer_id.0.iter().collect();

            use edid_rs::MonitorDescriptor::*;
            for desc in &edid.descriptors.0 {
                match desc {
                    MonitorName(name) => {
                        model_name = Some(name.clone());
                    }
                    SerialNumber(_) => (),
                    OtherString(_) => (),
                    RangeLimits { .. } => (),
                    Undefined(_, _) => (),
                    ManufacturerDefined(_, _) => (),
                }
            }
        }

        let interface_name = format!("{}-{}", connector.interface_name(), connector.interface_id);
        let non_desktop = props.get("non-desktop").is_some_and(|(v, _)| *v != 0);
        let panel_orientation = props
            .get("panel orientation")
            .and_then(|(v, info)| decode_enum_property_name(*v, info));
        if let Some(orientation) = panel_orientation.as_deref().filter(|o| *o != "Normal") {
            log::warn!(
                "Connector {} reports panel orientation '{}' (rotated output rendering not yet supported)",
                interface_name,
                orientation
            );
        }

        let connector = Connector {
            handler: connector_handle,
            edid,
            crtcs,
            preferred_mode,
            modes,
            state,
            mm_width,
            mm_height,
            model_name,
            manufacturer_id,
            interface_name,
            non_desktop,
            panel_orientation,
            vrr_capable: props
                .get("vrr_capable")
                .map(|(value, _)| *value != 0)
                .unwrap_or(false),
            crtc_id_prop: props.get("CRTC_ID").map(|(_, info)| info.id),
            current_crtc: props
                .get("CRTC_ID")
                .and_then(|(value, _)| CrtcId::new(*value as u32)),
            max_bpc: props
                .get("max bpc")
                .and_then(|(_, info)| match info.value_type {
                    PropertyValueType::Range(min, max) => {
                        Some(ConnectorMaxBpc { handle: info.id, min, max })
                    }
                    _ => None,
                }),
            cta,
            hdr: connector_hdr_properties(&props),
            content_type_prop: props.get("content type").map(|(_, info)| info.id),
            link_status: connector_link_status(&props),
        };

        Some((connector_handle, connector))
    }
}

/// All supported modes at the connector's preferred (native) resolution, ordered
/// by highest refresh rate first (ties prefer `PREFERRED`, then kernel order).
fn preferred_resolution_modes_by_refresh(modes: &[Mode]) -> Vec<Mode> {
    let supported: Vec<Mode> = modes
        .iter()
        .copied()
        .filter(|mode| drm_mode_is_supported(mode))
        .collect();
    let Some(anchor) = supported
        .iter()
        .find(|mode| mode.mode_type().contains(ModeTypeFlags::PREFERRED))
        .or_else(|| supported.first())
        .copied()
    else {
        return Vec::new();
    };
    let target_size = anchor.size();
    let mut candidates: Vec<(usize, Mode)> = supported
        .into_iter()
        .enumerate()
        .filter(|(_, mode)| mode.size() == target_size)
        .collect();
    candidates.sort_by(|(idx_a, a), (idx_b, b)| {
        let refresh_a = OutputMode::from_drm_mode(a).map_or(0, |m| m.refresh_millihz);
        let refresh_b = OutputMode::from_drm_mode(b).map_or(0, |m| m.refresh_millihz);
        let pref_a = a.mode_type().contains(ModeTypeFlags::PREFERRED);
        let pref_b = b.mode_type().contains(ModeTypeFlags::PREFERRED);
        refresh_b
            .cmp(&refresh_a)
            .then_with(|| pref_b.cmp(&pref_a))
            .then_with(|| idx_a.cmp(idx_b))
    });
    candidates.into_iter().map(|(_, mode)| mode).collect()
}

fn filter_supported_connector_modes(modes: &[Mode]) -> (Vec<Mode>, Option<Mode>) {
    let supported: Vec<Mode> = modes
        .iter()
        .copied()
        .filter(|mode| drm_mode_is_supported(mode))
        .collect();
    let preferred = preferred_resolution_modes_by_refresh(&supported)
        .into_iter()
        .next();
    (supported, preferred)
}

fn connector_hdr_properties(
    props: &BTreeMap<String, (u64, PropertyInfo)>,
) -> Option<ConnectorHdrProperties> {
    let (_, colorspace) = props.get("Colorspace")?;
    let (_, metadata) = props.get("HDR_OUTPUT_METADATA")?;
    Some(ConnectorHdrProperties {
        colorspace: colorspace.id,
        default_colorspace: colorspace_enum(colorspace, b"Default")?,
        bt2020_rgb: colorspace_enum(colorspace, b"BT2020_RGB")?,
        metadata: metadata.id,
    })
}

fn connector_link_status(
    props: &BTreeMap<String, (u64, PropertyInfo)>,
) -> Option<ConnectorLinkStatus> {
    let (value, info) = props.get("link-status")?;
    let good = colorspace_enum(info, b"Good")?;
    let bad = colorspace_enum(info, b"Bad")?;
    Some(ConnectorLinkStatus { handle: info.id, good, bad, is_bad: *value == bad })
}

fn get_in_formats(drm: &DrmFd, prop: u64) -> std::io::Result<Vec<InFormat>> {
    let blob_id = u32::try_from(prop)
        .ok()
        .and_then(BlobId::new)
        .ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid IN_FORMATS blob id")
        })?;
    let blob = drm.kms().property_blob(blob_id)?;
    parse_in_formats_blob(&blob)
}

fn parse_in_formats_blob(blob: &[u8]) -> std::io::Result<Vec<InFormat>> {
    use std::io::ErrorKind::InvalidData;

    if blob.len() < std::mem::size_of::<FormatModifierBlobHeader>() {
        return Err(InvalidData.into());
    }

    let to_u32 = |bytes: &[u8; 4]| u32::from_ne_bytes(*bytes);
    let to_u64 = |bytes: &[u8; 8]| u64::from_ne_bytes(*bytes);

    let mut blob_iter = blob.iter().copied().array_chunks::<4>();
    let mut read_header_u32 = || -> std::io::Result<u32> {
        let chunk = blob_iter
            .next()
            .ok_or_else(|| std::io::Error::from(InvalidData))?;
        Ok(to_u32(&chunk))
    };

    let header = FormatModifierBlobHeader {
        version: read_header_u32()?,
        flags: read_header_u32()?,
        count_formats: read_header_u32()?,
        formats_offset: read_header_u32()?,
        count_modifiers: read_header_u32()?,
        modifiers_offset: read_header_u32()?,
    };

    if header.version != 1 {
        return Err(std::io::Error::new(
            InvalidData,
            format!("unsupported IN_FORMATS blob version {}", header.version),
        ));
    }

    const MODIFIER_BLOB_ENTRY: usize = std::mem::size_of::<FormatModifierEntry>();
    let formats_start = header.formats_offset as usize;
    let formats_bytes = (header.count_formats as usize)
        .checked_mul(4)
        .ok_or_else(|| std::io::Error::from(InvalidData))?;
    let formats_end = formats_start
        .checked_add(formats_bytes)
        .ok_or_else(|| std::io::Error::from(InvalidData))?;

    let modifiers_start = header.modifiers_offset as usize;
    let modifiers_bytes = (header.count_modifiers as usize)
        .checked_mul(MODIFIER_BLOB_ENTRY)
        .ok_or_else(|| std::io::Error::from(InvalidData))?;
    let modifiers_end = modifiers_start
        .checked_add(modifiers_bytes)
        .ok_or_else(|| std::io::Error::from(InvalidData))?;

    let formats_slice = blob
        .get(formats_start..formats_end)
        .ok_or_else(|| std::io::Error::from(InvalidData))?;
    let mut formats_iter = formats_slice.iter().copied().array_chunks::<4>();
    let mut read_u32 = || -> std::io::Result<u32> {
        let chunk = formats_iter
            .next()
            .ok_or_else(|| std::io::Error::from(InvalidData))?;
        Ok(to_u32(&chunk))
    };

    // Preserve slot indices for unknown kernel fourccs so modifier bitmasks stay aligned.
    let mut formats: Vec<Option<InFormat>> = (0..header.count_formats)
        .map(|_| {
            let raw = read_u32()?;
            Ok(DrmFourcc::try_from(raw)
                .ok()
                .map(|format| InFormat { format, modifiers: BTreeSet::new() }))
        })
        .collect::<Result<Vec<_>, std::io::Error>>()?;

    let modifiers_slice = blob
        .get(modifiers_start..modifiers_end)
        .ok_or_else(|| std::io::Error::from(InvalidData))?;
    let mut modifiers_iter = modifiers_slice
        .iter()
        .copied()
        .array_chunks::<MODIFIER_BLOB_ENTRY>();
    let mut read_modifier = || -> std::io::Result<FormatModifierEntry> {
        let bytes = modifiers_iter
            .next()
            .ok_or_else(|| std::io::Error::from(InvalidData))?;
        Ok(FormatModifierEntry {
            formats: to_u64(&bytes[0..8].try_into().unwrap()),
            offset: to_u32(&bytes[8..12].try_into().unwrap()),
            pad: to_u32(&bytes[12..16].try_into().unwrap()),
            modifier: to_u64(&bytes[16..24].try_into().unwrap()),
        })
    };

    for _ in 0..header.count_modifiers {
        let FormatModifierEntry { formats: mut bitfields, offset, pad: _, modifier } =
            read_modifier()?;

        while bitfields != 0 {
            let index = bitfields.trailing_zeros();
            bitfields &= !(1u64 << index);
            let Some(slot_idx) = (offset as usize).checked_add(index as usize) else {
                continue;
            };
            if let Some(Some(in_format)) = formats.get_mut(slot_idx) {
                in_format.modifiers.insert(Modifier(modifier));
            }
        }
    }

    Ok(formats.into_iter().flatten().collect())
}

fn prime_fd_to_gem_handle(fd: &DrmFd, prime: RawFd) -> std::io::Result<u32> {
    let prime = unsafe { std::os::fd::BorrowedFd::borrow_raw(prime) };
    fd.kms().prime_fd_to_handle(prime).map(GemHandle::raw)
}

/// Import each plane independently. On the first failure, the `Vec` contains
/// every handle acquired so far. The caller closes each distinct value once.
fn import_plane_handles(
    count: usize,
    mut import_one: impl FnMut(usize) -> std::io::Result<u32>,
) -> Result<Vec<u32>, (Vec<u32>, std::io::Error)> {
    let mut imported = Vec::with_capacity(count);
    for index in 0..count {
        match import_one(index) {
            Ok(handle) => imported.push(handle),
            Err(error) => return Err((imported, error)),
        }
    }
    Ok(imported)
}

/// A multi-plane dma-buf can import as one GEM handle. amdgpu returns that
/// same handle for every plane, and a second `GEM_CLOSE` fails with `EINVAL`.
/// Close each distinct nonzero handle once, in first-seen order.
fn imported_gem_handles_to_close(handles: &[u32]) -> Vec<u32> {
    let mut closed = Vec::new();
    for handle in handles.iter().copied().filter(|handle| *handle != 0) {
        if !closed.contains(&handle) {
            closed.push(handle);
        }
    }
    closed
}

fn close_imported_gem_handles(fd: &DrmFd, handles: &[u32]) {
    for handle in imported_gem_handles_to_close(handles) {
        if let Some(gem) = GemHandle::new(handle) {
            if let Err(error) = fd.kms().gem_close(gem) {
                log::warn!("failed to close imported GEM handle {handle}: {error}");
            }
        }
    }
}

#[cfg(test)]
mod gem_import_tests {
    use super::{import_plane_handles, imported_gem_handles_to_close};

    #[test]
    fn repeated_plane_imports_close_each_distinct_handle_once() {
        assert_eq!(imported_gem_handles_to_close(&[4, 4, 9, 0]), vec![4, 9]);
        assert_eq!(imported_gem_handles_to_close(&[2, 9, 2]), vec![2, 9]);
    }

    #[test]
    fn a_failed_plane_import_keeps_only_handles_already_acquired() {
        let mut attempts = 0;
        let error = import_plane_handles(3, |_| {
            attempts += 1;
            if attempts == 2 {
                Err(std::io::Error::other("prime import failed"))
            } else {
                Ok(7)
            }
        })
        .unwrap_err();
        assert_eq!(error.0, vec![7]);
        assert_eq!(error.1.to_string(), "prime import failed");
    }
}

/// One scanout buffer. Drop deletes the GPU target, then the DRM framebuffer, then the GBM BO.
#[derive(Debug)]
struct RenderBuffer {
    /// This buffer imported as a texture for capture copies. Dropped first.
    capture_source: Option<Rc<dyn Texture>>,
    width: i32,
    height: i32,
    /// This buffer imports as a sampled texture, so dma-buf captures can copy from it.
    capture_sampleable: bool,
    target: ManuallyDrop<Box<dyn RenderTarget>>,
    drm_fb: ManuallyDrop<DrmFrameBuffer>,
    bo: ManuallyDrop<BufferObject>,
}

impl RenderBuffer {
    fn target(&self) -> &dyn RenderTarget {
        &**self.target
    }

    fn target_mut(&mut self) -> &mut dyn RenderTarget {
        &mut **self.target
    }
}

impl Drop for RenderBuffer {
    fn drop(&mut self) {
        self.capture_source = None;
        unsafe {
            ManuallyDrop::drop(&mut self.target);
            ManuallyDrop::drop(&mut self.drm_fb);
            ManuallyDrop::drop(&mut self.bo);
        }
    }
}

/// Store and reassemble DRM event bytes from `read(2)` / io_uring reads.
struct DrmBuffer {
    data: Vec<u8>,
    pos: usize,
}

#[derive(Debug)]
enum ParsedDrmEvent {
    FlipComplete {
        len: usize,
        sequence: u32,
        tv_sec: u32,
        tv_usec: u32,
        crtc_id: u32,
        user_data: u64,
    },
    Ignored {
        len: usize,
        type_: u32,
    },
}

impl ParsedDrmEvent {
    fn len(&self) -> usize {
        match self {
            Self::FlipComplete { len, .. } | Self::Ignored { len, .. } => *len,
        }
    }
}

impl DrmBuffer {
    fn new() -> Self {
        Self { data: vec![0; 4096], pos: 0 }
    }

    fn clear(&mut self) {
        self.pos = 0;
    }

    fn append(&mut self, buffer: &[u8]) {
        let pos = self.pos;
        let buffer_len = buffer.len();

        if self.data.len() < pos + buffer_len {
            self.data.resize(pos + buffer_len, 0);
        }

        self.data[pos..pos + buffer_len].copy_from_slice(buffer);
        self.pos += buffer_len;
    }

    fn next_event(&self) -> Result<Option<ParsedDrmEvent>, ()> {
        match parse_event(&self.data[..self.pos]) {
            Ok(None) => Ok(None),
            Ok(Some((
                DrmEvent::FlipComplete { sequence, tv_sec, tv_usec, crtc_id, user_data },
                len,
            ))) => Ok(Some(ParsedDrmEvent::FlipComplete {
                len,
                sequence,
                tv_sec,
                tv_usec,
                crtc_id: crtc_id.map_or(0, CrtcId::raw),
                user_data,
            })),
            Ok(Some((DrmEvent::Ignored { event_type }, len))) => {
                Ok(Some(ParsedDrmEvent::Ignored { len, type_: event_type }))
            }
            Err(err) => {
                log::error!(
                    "drm reader invalid event header: event_type={} event_len={}",
                    err.event_type,
                    err.length
                );
                Err(())
            }
        }
    }

    fn consume_event(&mut self, len: usize) {
        if self.pos == len {
            self.pos = 0;
        } else {
            assert!(self.pos > len);
            self.data.copy_within(len..self.pos, 0);
            self.pos -= len;
        }
    }
}

/// Responsible for reading the DRM fd, parsing kernel events, and forwarding to [`DrmModel`].
pub struct DrmReader {
    drm_id: DrmId,
    fd: DrmFd,
    read_buffer: DrmBuffer,
    poll_op_id: Option<RingId>,
    read_op_id: Option<RingId>,
    /// Completions armed under another generation belong to the pre-resume fd session.
    generation: u64,
}

impl ModelInstanceId for DrmId {
    type Model = DrmReader;

    fn into_raw(self) -> u64 {
        self.as_u64()
    }
}

#[derive(Debug)]
pub enum DrmReaderAction {
    Start,
    PollReady {
        generation: u64,
    },
    PollError {
        error: std::io::Error,
        generation: u64,
    },
    ReadChunk {
        buffer: Box<[u8]>,
        generation: u64,
    },
    ReadDrained {
        generation: u64,
    },
    ReadError {
        error: std::io::Error,
        generation: u64,
    },
    /// Drop in-flight reads and ignore events armed before this generation.
    SetGeneration {
        generation: u64,
    },
    Stop,
}

impl ModelAction for DrmReaderAction {}

fn is_terminal_drm_reader_error(error: &std::io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::EBADF | libc::ENODEV | libc::ECANCELED))
}

impl Model for DrmReader {
    type Action = DrmReaderAction;
    const START: Option<Self::Action> = Some(DrmReaderAction::Start);
    const STOP: Option<Self::Action> = Some(DrmReaderAction::Stop);

    fn process(
        &mut self,
        state: &mut crate::state::State,
        action: Self::Action,
        dispatcher: &mut crate::runner::Dispatcher,
    ) -> std::result::Result<(), crate::runner::ModelFailure> {
        use DrmReaderAction::*;

        match action {
            Start => {
                self.dispatch_poll(dispatcher);
            }
            SetGeneration { generation } => {
                self.generation = generation;
                if let Some(poll_op_id) = self.poll_op_id.take() {
                    dispatcher.dispatch(IoUringAction::PollRemove { target: poll_op_id });
                }
                if let Some(read_op_id) = self.read_op_id.take() {
                    dispatcher.dispatch(IoUringAction::Cancel { target: read_op_id });
                }
                self.read_buffer.clear();
                self.dispatch_poll(dispatcher);
            }
            PollReady { generation } => {
                if generation != self.generation || self.read_op_id.is_some() {
                    return Ok(());
                }
                self.dispatch_read_some(dispatcher);
            }
            PollError { error, generation } => {
                if generation != self.generation {
                    return Ok(());
                }
                self.poll_op_id = None;
                if is_terminal_drm_reader_error(&error) {
                    log::warn!("DRM event poll stopped: {:?}", error);
                } else {
                    log::error!("DRM event poll error, re-arming: {:?}", error);
                    self.dispatch_poll(dispatcher);
                }
            }
            ReadChunk { buffer, generation } => {
                if generation != self.generation {
                    return Ok(());
                }
                self.read_op_id = None;
                self.read_buffer.append(&buffer);
                loop {
                    let event = match self.read_buffer.next_event() {
                        Ok(Some(event)) => event,
                        Ok(None) => {
                            self.dispatch_read_some(dispatcher);
                            return Ok(());
                        }
                        Err(()) => {
                            log::error!("Invalid DRM event stream");
                            self.read_buffer.clear();
                            self.dispatch_read_some(dispatcher);
                            return Ok(());
                        }
                    };

                    let len = event.len();
                    match event {
                        ParsedDrmEvent::FlipComplete {
                            sequence,
                            tv_sec,
                            tv_usec,
                            crtc_id,
                            user_data,
                            ..
                        } => {
                            if let Some(output_id) =
                                state.output_id_for_drm_crtc(self.drm_id, crtc_id)
                            {
                                dispatcher.dispatch_to(
                                    output_id,
                                    DrmAction::FlipComplete {
                                        sequence,
                                        tv_sec,
                                        tv_usec,
                                        crtc_id,
                                        submission_token: user_data,
                                        generation,
                                    },
                                );
                            }
                        }
                        ParsedDrmEvent::Ignored { .. } => {}
                    }
                    self.read_buffer.consume_event(len);
                }
            }
            ReadDrained { generation } => {
                if generation == self.generation {
                    self.read_op_id = None;
                }
            }
            ReadError { error, generation } => {
                if generation != self.generation {
                    return Ok(());
                }
                self.read_op_id = None;
                if is_terminal_drm_reader_error(&error) {
                    log::warn!("DRM event read stopped: {:?}", error);
                } else if error.kind() == std::io::ErrorKind::Interrupted {
                    log::debug!("DRM event read interrupted, retrying");
                    self.dispatch_read_some(dispatcher);
                } else {
                    log::error!("Could not read DRM events: {:?}", error);
                    if self.poll_op_id.is_none() {
                        self.dispatch_poll(dispatcher);
                    }
                }
            }
            Stop => {
                if let Some(poll_op_id) = self.poll_op_id.take() {
                    dispatcher.dispatch(IoUringAction::PollRemove { target: poll_op_id });
                }
                if let Some(read_op_id) = self.read_op_id.take() {
                    dispatcher.dispatch(IoUringAction::Cancel { target: read_op_id });
                }
            }
        };

        Ok(())
    }
}

impl DrmReader {
    pub fn new(drm_id: DrmId, fd: DrmFd) -> Self {
        Self {
            drm_id,
            fd,
            read_buffer: DrmBuffer::new(),
            poll_op_id: None,
            read_op_id: None,
            generation: 0,
        }
    }

    fn model_id(&self) -> DrmId {
        self.drm_id
    }

    fn dispatch_poll(&mut self, dispatcher: &mut Dispatcher) {
        use crate::runner::Redispatcher;

        let poll_op_id = RingId::fresh();
        self.poll_op_id = Some(poll_op_id);
        dispatcher.dispatch(IoUringAction::Poll {
            id: Some(poll_op_id),
            fd: self.fd.as_raw_fd(),
            dispatch_to: Redispatcher::to_instance(self.model_id(), {
                let generation = self.generation;
                move |result| match result {
                    Ok(PollCompleted {}) => DrmReaderAction::PollReady { generation },
                    Err(error) => DrmReaderAction::PollError { error, generation },
                }
            }),
        });
    }

    fn dispatch_read_some(&mut self, dispatcher: &mut Dispatcher) {
        use crate::runner::Redispatcher;

        let read_op_id = RingId::fresh();
        self.read_op_id = Some(read_op_id);
        dispatcher.dispatch(IoUringAction::ReadSome {
            id: Some(read_op_id),
            fd: self.fd.as_raw_fd(),
            offset: 0,
            length: 4096,
            dispatch_to: Redispatcher::to_instance(self.model_id(), {
                let generation = self.generation;
                move |result: std::io::Result<ReadWriteCompleted>| match result {
                    Ok(ReadWriteCompleted { buffer, .. }) => {
                        DrmReaderAction::ReadChunk { buffer, generation }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        DrmReaderAction::ReadDrained { generation }
                    }
                    Err(error) => DrmReaderAction::ReadError { error, generation },
                }
            }),
        });
    }
}

/// DRM compositor-side per-output model: scheduling, rendering, and flip completion.
pub struct DrmOutputModel {
    drm_id: DrmId,
    output_id: OutputId,
}

impl ModelInstanceId for OutputId {
    type Model = DrmOutputModel;

    fn into_raw(self) -> u64 {
        self.as_u64()
    }
}

pub enum DrmAction {
    Start,
    RenderFrame {
        decision: ClockDecision,
    },
    FlipComplete {
        sequence: u32,
        tv_sec: u32,
        tv_usec: u32,
        crtc_id: u32,
        submission_token: u64,
        generation: u64,
    },
    FlipWatchdog,
    SessionChanged {
        active: bool,
    },
    /// Make the CRTC match `Output::powered` (DPMS). See `output_power`.
    SyncPower,
    Stop,
}

impl ModelAction for DrmAction {
    fn phase(&self) -> Phase {
        match self {
            Self::RenderFrame { .. } => Phase::Present,
            Self::Start
            | Self::FlipComplete { .. }
            | Self::FlipWatchdog
            | Self::SessionChanged { .. }
            | Self::SyncPower
            | Self::Stop => Phase::EventHandling,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VisualAnimationPumpAction {
    Start,
    Kick,
    KickOutput { output_id: OutputId, sample_at: Option<Instant> },
    Stop,
}

impl ModelAction for VisualAnimationPumpAction {
    fn phase(&self) -> Phase {
        match self {
            Self::Kick | Self::KickOutput { .. } => Phase::Present,
            Self::Start | Self::Stop => Phase::EventHandling,
        }
    }

    fn coalesce(&self) -> bool {
        matches!(self, Self::Kick)
    }
}

pub struct VisualAnimationPump;

pub fn sync_output_nodes_for_backend(state: &mut State, drm_id: DrmId) -> Vec<OutputId> {
    state.refresh_outputs_for_backend(BackendOutputRef::new(drm_id))
}

pub(crate) fn dispatch_output_render_frame(
    state: &State,
    output_id: OutputId,
    decision: ClockDecision,
    dispatcher: &mut Dispatcher,
) {
    match state.outputs.try_get(output_id).map(|o| o.backend) {
        Some(OutputBackend::Drm { .. }) => {
            dispatcher.dispatch_to(output_id, DrmAction::RenderFrame { decision });
        }
        Some(OutputBackend::Virtual { .. }) => {
            dispatcher.dispatch_to(
                crate::virtual_output::virtual_output_model_id(output_id),
                crate::virtual_output::VirtualOutputAction::RenderFrame { decision },
            );
        }
        None => {}
    }
}

pub(crate) fn dispatch_output_session_changed(
    state: &State,
    output_id: OutputId,
    active: bool,
    dispatcher: &mut Dispatcher,
) {
    match state.outputs.try_get(output_id).map(|o| o.backend) {
        Some(OutputBackend::Drm { .. }) => {
            dispatcher.dispatch_to(output_id, DrmAction::SessionChanged { active });
        }
        Some(OutputBackend::Virtual { .. }) => {
            dispatcher.dispatch_to(
                crate::virtual_output::virtual_output_model_id(output_id),
                crate::virtual_output::VirtualOutputAction::SessionChanged { active },
            );
        }
        None => {}
    }
}

pub(crate) fn dispatch_output_flip_watchdog(
    state: &State,
    output_id: OutputId,
    dispatcher: &mut Dispatcher,
) {
    match state.outputs.try_get(output_id).map(|o| o.backend) {
        Some(OutputBackend::Drm { .. }) => {
            dispatcher.dispatch_to(output_id, DrmAction::FlipWatchdog);
        }
        Some(OutputBackend::Virtual { .. }) => {
            dispatcher.dispatch_to(
                crate::virtual_output::virtual_output_model_id(output_id),
                crate::virtual_output::VirtualOutputAction::FlipWatchdog,
            );
        }
        None => {}
    }
}

pub(crate) fn dispatch_output_sync_power(
    state: &State,
    output_id: OutputId,
    dispatcher: &mut Dispatcher,
) {
    match state.outputs.try_get(output_id).map(|o| o.backend) {
        Some(OutputBackend::Drm { .. }) => {
            dispatcher.dispatch_to(output_id, DrmAction::SyncPower);
        }
        Some(OutputBackend::Virtual { .. }) => {
            dispatcher.dispatch_to(
                crate::virtual_output::virtual_output_model_id(output_id),
                crate::virtual_output::VirtualOutputAction::SyncPower,
            );
        }
        None => {}
    }
}

pub fn request_output_frame(
    state: &State,
    output_id: OutputId,
    reason: RequestFrameReason,
    dispatcher: &mut Dispatcher,
) {
    if state.outputs.try_get(output_id).is_none() {
        log::warn!("request_output: invalid logical output {:?}", output_id);
        return;
    }
    dispatcher.dispatch_to(
        output_scheduler_id(output_id),
        OutputSchedulerAction::RequestFrame { reason },
    );
}

pub fn request_output(state: &State, output_id: OutputId, dispatcher: &mut Dispatcher) {
    request_output_frame(state, output_id, RequestFrameReason::Damage, dispatcher);
}

/// `ContentTypeTimer` wakeup: outputs whose rate-limited `content type` write is due
/// redraw in full and get a frame. Returns the earliest write still deferred.
pub(crate) fn flush_deferred_content_types(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    now: Instant,
) -> Option<Instant> {
    let mut due = Vec::new();
    let mut next: Option<Instant> = None;
    for (output_id, output) in state.outputs.iter() {
        let Some((drm_id, crtc_id)) = output.drm_ref() else {
            continue;
        };
        let Some(drm) = state.drm.try_get(drm_id) else {
            continue;
        };
        match drm.output_content_type_write(crtc_id, now) {
            ContentTypeWrite::Idle => {}
            ContentTypeWrite::Now => due.push(output_id),
            ContentTypeWrite::At(at) => next = Some(next.map_or(at, |next| next.min(at))),
        }
    }
    for output_id in due {
        state.force_output_redraw(output_id);
        request_output(state, output_id, dispatcher);
    }
    next
}

pub fn request_active_output(state: &State, dispatcher: &mut Dispatcher) {
    let Some(output_id) = state.active_output_id() else {
        log::warn!("request_active_output: no active logical output");
        return;
    };

    request_output(state, output_id, dispatcher);
}

/// Redraw the output `seat` is acting on (its pointer, else its keyboard focus).
pub fn request_active_output_for_seat(
    state: &State,
    seat: crate::seats::SeatId,
    dispatcher: &mut Dispatcher,
) {
    let Some(output_id) = state.active_output_id_for_seat(seat) else {
        log::warn!("request_active_output_for_seat: no active logical output");
        return;
    };

    request_output(state, output_id, dispatcher);
}

fn dispatch_gamma_control_failed_if_pending(
    drm: &Drm,
    drm_crtc_id: u32,
    output_id: Option<OutputId>,
    dispatcher: &mut Dispatcher,
) {
    let Some(output_id) = output_id else {
        return;
    };
    if drm.output(drm_crtc_id).is_some_and(|output| {
        output.color_state.gamma_dirty && output.color_state.gamma_lut.is_some()
    }) {
        dispatcher.dispatch(ClientManagerAction::GammaControlFailed { output_id });
    }
}

pub fn request_output_color_redraws(state: &mut State, dispatcher: &mut Dispatcher) {
    for output_id in state.take_output_description_changes() {
        dispatcher.dispatch(ClientManagerAction::OutputColorDescriptionChanged { output_id });
    }
    let output_ids = state.take_output_color_redraws();
    request_outputs(state, output_ids, dispatcher);
}

pub fn request_outputs<I>(state: &State, output_ids: I, dispatcher: &mut Dispatcher)
where
    I: IntoIterator<Item = OutputId>,
{
    let mut unique = BTreeSet::new();
    for output_id in output_ids {
        if unique.insert(output_id) {
            request_output_frame(state, output_id, RequestFrameReason::Damage, dispatcher);
        }
    }
}

pub fn request_outputs_for_rect(state: &State, rect: RectI, dispatcher: &mut Dispatcher) {
    let output_ids = state.outputs_intersecting_rect(rect);
    if output_ids.is_empty() {
        if let Some(output_id) = state.primary_output_for_rect(rect, None) {
            request_output(state, output_id, dispatcher);
        }
        return;
    }
    request_outputs(state, output_ids, dispatcher);
}

pub fn request_outputs_for_rects<I>(state: &State, rects: I, dispatcher: &mut Dispatcher)
where
    I: IntoIterator<Item = RectI>,
{
    let mut output_ids = BTreeSet::new();
    for rect in rects {
        let rect_outputs = state.outputs_intersecting_rect(rect);
        if rect_outputs.is_empty() {
            if let Some(output_id) = state.primary_output_for_rect(rect, None) {
                output_ids.insert(output_id);
            }
            continue;
        }
        output_ids.extend(rect_outputs);
    }
    request_outputs(state, output_ids, dispatcher);
}

pub fn request_outputs_for_points(
    state: &State,
    points: impl IntoIterator<Item = (f64, f64)>,
    dispatcher: &mut Dispatcher,
) {
    let output_ids = points.into_iter().filter_map(|(x, y)| {
        let (x, y) = state.clamp_point_to_outputs(x.round() as i32, y.round() as i32)?;
        state.output_at_point(x, y)
    });
    request_outputs(state, output_ids, dispatcher);
}

pub fn kick_visual_animation_pump(dispatcher: &mut Dispatcher) {
    dispatcher.dispatch(VisualAnimationPumpAction::Kick);
}

fn animation_delay_msec_for_output(state: &State, output_id: OutputId) -> Option<u32> {
    let refresh_millihz = state
        .outputs
        .try_get(output_id)
        .map(|output| output.current_mode.refresh_millihz.max(0) as u32)
        .filter(|refresh| *refresh > 0)?;
    let interval_ns = (1_000_000_000_000u64 / u64::from(refresh_millihz)).max(1);
    Some(((interval_ns + 999_999) / 1_000_000).max(1) as u32)
}

fn remember_animation_outputs(state: &State, rect: RectI, output_ids: &mut BTreeSet<OutputId>) {
    let rect_outputs = state.outputs_intersecting_rect(rect);
    if rect_outputs.is_empty() {
        if let Some(output_id) = state.primary_output_for_rect(rect, None) {
            output_ids.insert(output_id);
        }
        return;
    }
    output_ids.extend(rect_outputs);
}

fn active_animation_output_ids(state: &State) -> BTreeSet<OutputId> {
    let mut output_ids = BTreeSet::new();
    let animating = state
        .managed_window_states()
        .filter_map(|(window, managed)| {
            (managed.focus_animation.is_active()
                || managed.lifecycle_animation.is_active()
                || managed.geometry_animation.is_active())
            .then_some(window)
        })
        .collect::<Vec<_>>();
    for window in animating {
        let Some(surface) = state.window_root_surface(window) else {
            continue;
        };
        let Some(rect) = state.root_surface_motion_bounds(surface) else {
            continue;
        };
        remember_animation_outputs(state, rect, &mut output_ids);
    }
    for snapshot in &state.closing_snapshots {
        if snapshot.is_active() {
            remember_animation_outputs(state, snapshot.motion_bounds(), &mut output_ids);
        }
    }
    for (_, group) in state.workspace_groups.iter() {
        if group
            .transition
            .is_some_and(|transition| transition.needs_frames())
        {
            output_ids.extend(group.outputs.iter().copied());
        }
    }
    output_ids
}

pub fn discard_backend_presentation_feedbacks(
    state: &mut State,
    drm_id: DrmId,
    dispatcher: &mut Dispatcher,
) {
    let discarded_damage_blobs = {
        let drm = state.drm.get_mut(drm_id);
        let mut blobs = Vec::with_capacity(drm.outputs.len());
        for output in drm.outputs.values_mut() {
            blobs.push(output.take_in_flight_presentation_feedbacks_for_discard().1);
        }
        blobs
    };
    let output_ids = state.output_ids_for_backend(BackendOutputRef::new(drm_id));
    let mut discarded_feedbacks = Vec::new();
    for output_id in output_ids {
        discarded_feedbacks.extend(state.presentation.discard_timeline(output_id));
    }
    for damage_blob in discarded_damage_blobs {
        if let Some(blob) = damage_blob {
            let drm = state.drm.get(drm_id);
            drm.fd.destroy_blob_u64(blob);
        }
    }
    if !discarded_feedbacks.is_empty() {
        PresentationSubsystem::dispatch_discarded(dispatcher, &discarded_feedbacks);
    }
    state.drain_pending_buffer_releases(dispatcher);
}

impl Model for VisualAnimationPump {
    type Action = VisualAnimationPumpAction;
    const START: Option<Self::Action> = Some(VisualAnimationPumpAction::Start);
    const STOP: Option<Self::Action> = Some(VisualAnimationPumpAction::Stop);

    fn process(
        &mut self,
        state: &mut crate::state::State,
        action: Self::Action,
        dispatcher: &mut crate::runner::Dispatcher,
    ) -> std::result::Result<(), crate::runner::ModelFailure> {
        match action {
            VisualAnimationPumpAction::Start => {}
            VisualAnimationPumpAction::Kick => {
                if dispatcher.shutdown_requested() {
                    return Ok(());
                }
                let sample_at = state.predicted_present_for_kick(Instant::now());
                self.advance_and_schedule(state, dispatcher, sample_at);
            }
            VisualAnimationPumpAction::KickOutput { output_id, sample_at } => {
                if dispatcher.shutdown_requested() {
                    return Ok(());
                }
                let sample_at = sample_at.unwrap_or_else(|| {
                    state.predicted_present_for_output(output_id, Instant::now())
                });
                self.advance_and_schedule_output(state, dispatcher, sample_at, output_id);
            }
            VisualAnimationPumpAction::Stop => {}
        }
        Ok(())
    }
}

impl VisualAnimationPump {
    pub fn new() -> Self {
        Self
    }

    // Sole mutable animation phase. Output completion may call `advance_and_schedule_output`
    // for the same focus track, but neither path arms its own timer: both request
    // `RequestFrameReason::Animation` through the output scheduler. Sampling is absolute-time,
    // so a repeated kick at the same instant does not advance the fade twice. Visual resolution
    // reads the cached sample and must not advance it again.
    pub(crate) fn advance_and_schedule(
        &mut self,
        state: &mut State,
        dispatcher: &mut Dispatcher,
        now: Instant,
    ) {
        let result = state.advance_visual_animations(now);
        let damaged_outputs =
            publish_animation_damage(state, dispatcher, &result.damaged_rects, None);
        if result.has_active_animations {
            for output_id in active_animation_output_ids(state) {
                if !damaged_outputs.contains(&output_id) {
                    schedule_animation_wakeup(state, dispatcher, output_id);
                }
            }
        }
        publish_completed_workspace_transitions(
            state,
            dispatcher,
            &result.completed_transition_outputs,
        );
    }

    fn advance_and_schedule_output(
        &mut self,
        state: &mut State,
        dispatcher: &mut Dispatcher,
        now: Instant,
        output_id: OutputId,
    ) {
        let result = state.advance_visual_animations_for_output(output_id, now);
        let completed_outputs = result.completed_transition_outputs.clone();
        let damaged_outputs =
            publish_animation_damage(state, dispatcher, &result.damaged_rects, Some(output_id));
        if result.has_active_animations && !damaged_outputs.contains(&output_id) {
            schedule_animation_wakeup(state, dispatcher, output_id);
        }
        publish_completed_workspace_transitions(state, dispatcher, &completed_outputs);
    }
}

fn publish_animation_damage(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    rects: &[RectI],
    always_include: Option<OutputId>,
) -> BTreeSet<OutputId> {
    queue_animation_damage(state, rects);
    let mut outputs = BTreeSet::new();
    if rects.is_empty() {
        return outputs;
    }
    if let Some(output_id) = always_include {
        outputs.insert(output_id);
    }
    for rect in rects {
        let output_ids = state.outputs_intersecting_rect(*rect);
        if output_ids.is_empty() {
            if always_include.is_none() {
                if let Some(output_id) = state.primary_output_for_rect(*rect, None) {
                    outputs.insert(output_id);
                }
            }
            continue;
        }
        outputs.extend(output_ids);
    }
    for &output_id in &outputs {
        request_output_frame(state, output_id, RequestFrameReason::Animation, dispatcher);
    }
    outputs
}

fn schedule_animation_wakeup(state: &State, dispatcher: &mut Dispatcher, output_id: OutputId) {
    let delay_msec = animation_delay_msec_for_output(state, output_id);
    dispatcher.dispatch_to(
        output_scheduler_id(output_id),
        OutputSchedulerAction::ScheduleAnimation { delay_msec },
    );
}

fn animation_damage_targets(state: &State, rects: &[RectI]) -> Vec<(OutputId, RectI)> {
    let mut targets = Vec::new();
    for rect in rects {
        for output_id in state.outputs_intersecting_rect(*rect) {
            let Some(bounds) = state.output_bounds(output_id) else {
                continue;
            };
            let Some(local) = rect.intersection(bounds) else {
                continue;
            };
            targets.push((output_id, local.translate(-bounds.x, -bounds.y)));
        }
    }
    targets
}

pub(crate) fn queue_global_damage(state: &mut State, rects: &[RectI]) {
    queue_animation_damage(state, rects);
}

fn queue_animation_damage(state: &mut State, rects: &[RectI]) {
    let targets = animation_damage_targets(state, rects);
    for (output_id, local) in targets {
        let Some(output) = state.outputs.try_get(output_id) else {
            continue;
        };
        let scale = output.scale;
        let Some((drm_id, crtc_id)) = output.drm_ref() else {
            continue;
        };
        let Some(local) = local.scaled_out(scale) else {
            continue;
        };
        let Some(drm) = state.drm.try_get_mut(drm_id) else {
            continue;
        };
        if let Some(drm_output) = drm.output_mut(crtc_id) {
            drm_output.queue_pending_damage(local);
        }
    }
}

fn publish_completed_workspace_transitions(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    outputs: &[OutputId],
) {
    if outputs.is_empty() {
        return;
    }
    state.schedule_workspace_publish(dispatcher, outputs.iter().copied());
}

impl Model for DrmOutputModel {
    type Action = DrmAction;
    const START: Option<Self::Action> = Some(DrmAction::Start);
    const STOP: Option<Self::Action> = Some(DrmAction::Stop);

    fn process(
        &mut self,
        state: &mut crate::state::State,
        action: Self::Action,
        dispatcher: &mut crate::runner::Dispatcher,
    ) -> std::result::Result<(), crate::runner::ModelFailure> {
        match action {
            DrmAction::Start => {}
            DrmAction::RenderFrame { decision } => {
                self.render_frame(state, dispatcher, decision);
            }
            DrmAction::FlipComplete {
                sequence,
                tv_sec,
                tv_usec,
                crtc_id,
                submission_token,
                generation,
            } => {
                let current = state
                    .drm
                    .try_get(self.drm_id)
                    .map(|drm| drm.event_generation);
                if current != Some(generation) {
                    return Ok(());
                }
                self.handle_flip_complete(
                    state,
                    dispatcher,
                    sequence,
                    tv_sec,
                    tv_usec,
                    crtc_id,
                    submission_token,
                );
            }
            DrmAction::FlipWatchdog => {
                self.handle_flip_watchdog(state, dispatcher);
            }
            DrmAction::SessionChanged { active } => {
                self.handle_session_changed(state, dispatcher, active);
            }
            DrmAction::SyncPower => self.sync_power(state, dispatcher),
            DrmAction::Stop => {}
        };
        Ok(())
    }
}

fn resolve_hw_kms_target_size(
    mode_policy: crate::config::SupersampleMode,
    candidate: Option<(i32, i32)>,
    drm_max: (u32, u32),
    gpu_max: u32,
) -> Option<(u32, u32)> {
    if mode_policy != crate::config::SupersampleMode::Auto {
        return None;
    }
    let (w, h) = candidate?;
    if w <= 0 || h <= 0 || gpu_max == 0 {
        return None;
    }
    let w = w as u32;
    let h = h as u32;
    let max_w = drm_max.0.min(gpu_max);
    let max_h = drm_max.1.min(gpu_max);
    (w <= max_w && h <= max_h).then_some((w, h))
}

fn resolve_gpu_supersample_size(
    mode_policy: crate::config::SupersampleMode,
    candidate: Option<(i32, i32)>,
    gpu_max: u32,
    supports_gpu_supersample: bool,
    hw_kms_active: bool,
    hw_kms_deferred: bool,
) -> Option<(i32, i32)> {
    if hw_kms_active || hw_kms_deferred || !supports_gpu_supersample || gpu_max == 0 {
        return None;
    }
    if mode_policy == crate::config::SupersampleMode::Off {
        return None;
    }
    let (w, h) = candidate?;
    if w <= 0 || h <= 0 {
        return None;
    }
    ((w as u32) <= gpu_max && (h as u32) <= gpu_max).then_some((w, h))
}

fn scale_damage_rect_to_crtc(
    rect: RectI,
    buf_size: (i32, i32),
    crtc_size: (i32, i32),
) -> Option<RectI> {
    let (buf_w, buf_h) = buf_size;
    let (crtc_w, crtc_h) = crtc_size;
    if buf_w <= 0 || buf_h <= 0 || crtc_w <= 0 || crtc_h <= 0 {
        return None;
    }
    let x1 = rect.x.max(0);
    let y1 = rect.y.max(0);
    let x2 = rect.x.saturating_add(rect.width).min(buf_w);
    let y2 = rect.y.saturating_add(rect.height).min(buf_h);
    if x2 <= x1 || y2 <= y1 {
        return None;
    }
    let cx1 =
        ((i64::from(x1) * i64::from(crtc_w)) / i64::from(buf_w)).clamp(0, i64::from(crtc_w)) as i32;
    let cx2 = ((i64::from(x2) * i64::from(crtc_w) + i64::from(buf_w) - 1) / i64::from(buf_w))
        .clamp(0, i64::from(crtc_w)) as i32;
    let cy1 =
        ((i64::from(y1) * i64::from(crtc_h)) / i64::from(buf_h)).clamp(0, i64::from(crtc_h)) as i32;
    let cy2 = ((i64::from(y2) * i64::from(crtc_h) + i64::from(buf_h) - 1) / i64::from(buf_h))
        .clamp(0, i64::from(crtc_h)) as i32;
    RectI::new(cx1, cy1, cx2 - cx1, cy2 - cy1).filter(|r| !r.is_empty())
}

#[allow(clippy::too_many_arguments)]
fn downsample_rgba_box(
    src: &[u8],
    src_stride: usize,
    src_w: usize,
    src_h: usize,
    dst: &mut [u8],
    dst_stride: usize,
    dst_w: usize,
    dst_h: usize,
) {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return;
    }
    if src_stride < src_w.saturating_mul(4) || dst_stride < dst_w.saturating_mul(4) {
        return;
    }
    let Some(min_src_len) = src_h
        .checked_sub(1)
        .and_then(|r| r.checked_mul(src_stride))
        .and_then(|base| base.checked_add(src_w.saturating_mul(4)))
    else {
        return;
    };
    let Some(min_dst_len) = dst_h
        .checked_sub(1)
        .and_then(|r| r.checked_mul(dst_stride))
        .and_then(|base| base.checked_add(dst_w.saturating_mul(4)))
    else {
        return;
    };
    if src.len() < min_src_len || dst.len() < min_dst_len {
        return;
    }
    for dy in 0..dst_h {
        let sy0 = (dy * src_h) / dst_h;
        let sy1 = (((dy + 1) * src_h) / dst_h).max(sy0 + 1).min(src_h);
        let dst_row = &mut dst[dy * dst_stride..dy * dst_stride + dst_w * 4];
        for dx in 0..dst_w {
            let sx0 = (dx * src_w) / dst_w;
            let sx1 = (((dx + 1) * src_w) / dst_w).max(sx0 + 1).min(src_w);
            let mut sum = [0u32; 4];
            let mut count = 0u32;
            for sy in sy0..sy1 {
                let src_row = &src[sy * src_stride..sy * src_stride + src_w * 4];
                for sx in sx0..sx1 {
                    let p = &src_row[sx * 4..sx * 4 + 4];
                    sum[0] += u32::from(p[0]);
                    sum[1] += u32::from(p[1]);
                    sum[2] += u32::from(p[2]);
                    sum[3] += u32::from(p[3]);
                    count += 1;
                }
            }
            let half = count / 2;
            let out = &mut dst_row[dx * 4..dx * 4 + 4];
            out[0] = ((sum[0] + half) / count) as u8;
            out[1] = ((sum[1] + half) / count) as u8;
            out[2] = ((sum[2] + half) / count) as u8;
            out[3] = ((sum[3] + half) / count) as u8;
        }
    }
}

fn should_inhibit_overlays(
    capture_pending: bool,
    has_active_mirrors: bool,
    pending_modeset: bool,
    protected: bool,
    live_workspace_transition: bool,
    supersample_active: bool,
) -> bool {
    capture_pending
        || has_active_mirrors
        || pending_modeset
        || protected
        || live_workspace_transition
        || supersample_active
}

fn reconcile_output_supersample(
    state: &mut crate::state::State,
    drm_id: DrmId,
    drm_crtc_id: u32,
    output_id: OutputId,
    dispatcher: &mut Dispatcher,
) {
    let (output_name, is_mirror, candidate, policy) = {
        let Some(output) = state.outputs.try_get(output_id) else {
            return;
        };
        let is_mirror = output.mirror_of.is_some();
        let candidate = if is_mirror { None } else { output.supersample_candidate_size() };
        (
            output.name.clone(),
            is_mirror,
            candidate,
            state.config.output_supersample_2x(&output.name),
        )
    };

    let actual = {
        let drm = state.drm.get_mut(drm_id);
        let drm_max = drm.max_fb_size();
        // Only Apple Silicon's DCP (`apple` KMS driver) reliably supports >4K -> 4K primary-plane
        // hardware downscaling; desktop drivers like `amdgpu` accept `TEST_ONLY` even when DCN
        // hits silent split-pipe / line-buffer scanout glitches.
        let allow_hw_kms = drm.driver.name == "apple";
        let caps = drm.renderer.capabilities();
        let gpu_max = caps.max_render_target_size;
        let supports_gpu_supersample = caps.supports_gpu_supersample;
        let desired = if is_mirror || !allow_hw_kms {
            None
        } else {
            resolve_hw_kms_target_size(policy, candidate, drm_max, gpu_max)
        };
        let Some((
            drm_mode,
            crtc_size,
            cur_size,
            fourcc,
            desired_hdr,
            rejected_matches,
            prev_gpu_supersample_size,
        )) = drm.output(drm_crtc_id).map(|output| {
            let drm_mode = output.drm_mode;
            let (crtc_w, crtc_h) = drm_mode.size();
            let crtc_size = (u32::from(crtc_w), u32::from(crtc_h));
            let cur_buf = output.render_buffer();
            let cur_size = (cur_buf.width.max(0) as u32, cur_buf.height.max(0) as u32);
            let fourcc = cur_buf
                .bo
                .dmabuf()
                .map(|d| d.format.drm)
                .unwrap_or(DrmFourcc::Xrgb8888);
            let rejected_matches = desired.is_some_and(|d| {
                output
                    .hw_kms_rejected_probe
                    .is_some_and(|(m, f, s)| same_drm_mode(&m, &drm_mode) && f == fourcc && s == d)
            });
            (
                drm_mode,
                crtc_size,
                cur_size,
                fourcc,
                output.desired_hdr,
                rejected_matches,
                output.gpu_supersample_size,
            )
        })
        else {
            return;
        };

        if !rejected_matches {
            if let Some(output) = drm.output_mut(drm_crtc_id) {
                output.hw_kms_rejected_probe = None;
            }
        }

        let mut hw_kms_deferred = false;
        let target = desired.unwrap_or(crtc_size);
        if target != cur_size && !rejected_matches {
            match drm.prepare_output_mode_with_fourcc(
                drm_crtc_id,
                drm_mode,
                fourcc,
                desired_hdr.as_ref(),
                target,
            ) {
                Ok(prepared) => {
                    if let Some(output) = drm.output_mut(drm_crtc_id) {
                        output.hw_kms_rejected_probe = None;
                    }
                    drm.stage_output_mode(drm_crtc_id, prepared);
                    drm.install_staged_mode(drm_crtc_id);
                }
                Err(PrepareModeError::PermissionDenied(err)) => {
                    if desired.is_some() {
                        hw_kms_deferred = true;
                    }
                    log::debug!("hw-kms supersample probe deferred on {output_name}: {err}");
                }
                Err(PrepareModeError::Other(err)) => {
                    if let Some(d) = desired {
                        if let Some(output) = drm.output_mut(drm_crtc_id) {
                            let already_logged =
                                output.hw_kms_rejected_probe.is_some_and(|(m, f, s)| {
                                    same_drm_mode(&m, &drm_mode) && f == fourcc && s == d
                                });
                            output.hw_kms_rejected_probe = Some((drm_mode, fourcc, d));
                            if !already_logged {
                                let fallback_target =
                                    if supports_gpu_supersample && d.0 <= gpu_max && d.1 <= gpu_max
                                    {
                                        "gpu-2pass"
                                    } else {
                                        "native fractional scaling"
                                    };
                                log::warn!(
                                    "hw-kms 2x supersampling ({}x{} -> {}x{}) rejected by KMS on {output_name}: {err}; falling back to {fallback_target}",
                                    d.0,
                                    d.1,
                                    crtc_size.0,
                                    crtc_size.1
                                );
                            }
                        }
                        if cur_size != crtc_size {
                            match drm.prepare_output_mode_with_fourcc(
                                drm_crtc_id,
                                drm_mode,
                                fourcc,
                                desired_hdr.as_ref(),
                                crtc_size,
                            ) {
                                Ok(native_prepared) => {
                                    drm.stage_output_mode(drm_crtc_id, native_prepared);
                                    drm.install_staged_mode(drm_crtc_id);
                                }
                                Err(native_err) => {
                                    log::warn!(
                                        "failed to restore native CRTC buffers on {output_name}: {}",
                                        native_err.into_string()
                                    );
                                }
                            }
                        }
                    } else {
                        log::warn!(
                            "failed to revert from hw-kms supersampling to native {}x{} on {output_name}: {err}",
                            crtc_size.0,
                            crtc_size.1
                        );
                    }
                }
            }
        }

        let Some(output) = drm.output_mut(drm_crtc_id) else {
            return;
        };
        let cur_buf = output.render_buffer();
        let cur_buf_w = cur_buf.width.max(0) as u32;
        let cur_buf_h = cur_buf.height.max(0) as u32;
        let (crtc_w_u16, crtc_h_u16) = output.drm_mode.size();
        let crtc_w = u32::from(crtc_w_u16);
        let crtc_h = u32::from(crtc_h_u16);
        let hw_kms_active = (cur_buf_w, cur_buf_h) != (crtc_w, crtc_h);
        let new_gpu_supersample_size = if is_mirror {
            None
        } else {
            resolve_gpu_supersample_size(
                policy,
                candidate,
                gpu_max,
                supports_gpu_supersample,
                hw_kms_active,
                hw_kms_deferred,
            )
        };
        output.gpu_supersample_size = new_gpu_supersample_size;
        if new_gpu_supersample_size != prev_gpu_supersample_size {
            output.pipeline.set_force_full_redraw(true);
        }
        if hw_kms_active {
            Some(crate::state::ActiveSupersample {
                mode: crate::state::ActiveSupersampleMode::HwKms,
                render_width: cur_buf_w as i32,
                render_height: cur_buf_h as i32,
            })
        } else {
            new_gpu_supersample_size.map(|(render_width, render_height)| {
                crate::state::ActiveSupersample {
                    mode: crate::state::ActiveSupersampleMode::GpuTwoPass,
                    render_width,
                    render_height,
                }
            })
        }
    };
    if state.set_output_active_supersample(output_id, actual) {
        dispatcher.dispatch(ClientManagerAction::OutputStateChanged { output_id });
    }
}

fn read_output_capture_rect_with(
    mut readback: impl FnMut(RectI, usize, &mut [u8]) -> bool,
    buf_size: (i32, i32),
    crtc_size: (i32, i32),
    rect: crate::capture::CapturePixelRect,
    stride: usize,
    cursor_mode: crate::capture::CaptureCursor,
    cursor: Option<&crate::capture::CaptureCursorImage>,
) -> (Vec<u8>, bool) {
    let len = stride.saturating_mul(rect.height.max(0) as usize);
    let mut bytes = vec![0u8; len];
    let read_ok = match RectI::new(rect.x, rect.y, rect.width, rect.height) {
        Some(dst_rect) => {
            if buf_size != crtc_size {
                if let Some(src_rect) = scale_damage_rect_to_crtc(dst_rect, crtc_size, buf_size) {
                    let src_stride = (src_rect.width as usize).saturating_mul(4);
                    let mut src_bytes =
                        vec![0u8; src_stride.saturating_mul(src_rect.height as usize)];
                    if readback(src_rect, src_stride, &mut src_bytes) {
                        downsample_rgba_box(
                            &src_bytes,
                            src_stride,
                            src_rect.width as usize,
                            src_rect.height as usize,
                            &mut bytes,
                            stride,
                            dst_rect.width as usize,
                            dst_rect.height as usize,
                        );
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            } else {
                readback(dst_rect, stride, &mut bytes)
            }
        }
        None => false,
    };
    if read_ok && cursor_mode == crate::capture::CaptureCursor::Painted {
        if let Some(cursor) = cursor {
            crate::capture::blend_cursor_into_copy(&mut bytes, stride, rect, cursor);
        }
    }
    (bytes, read_ok)
}

fn read_output_capture_copies(
    drm: &mut Drm,
    drm_crtc_id: u32,
    specs: Vec<crate::capture::OutputCopySpec>,
    cursor: Option<&crate::capture::CaptureCursorImage>,
) -> Vec<crate::capture::RenderedOutputCopy> {
    let Drm { renderer, outputs, .. } = drm;
    let Some(output) = outputs.get(&drm_crtc_id) else {
        return Vec::new();
    };
    let crtc_bounds = output.crtc_bounds();
    let crtc_size = (crtc_bounds.width, crtc_bounds.height);
    let render_buf = output.pipeline.render_buffer();
    let buf_size = (render_buf.width, render_buf.height);
    let target = render_buf.target();
    specs
        .into_iter()
        .map(|spec| {
            let (bytes, read_ok) = read_output_capture_rect_with(
                |rect, stride, dst| renderer.readback(target, rect, stride, dst).is_ok(),
                buf_size,
                crtc_size,
                spec.rect,
                spec.stride,
                spec.cursor,
                cursor,
            );
            crate::capture::RenderedOutputCopy {
                job_id: spec.job_id,
                bytes,
                stride: spec.stride,
                read_ok,
            }
        })
        .collect()
}

/// Texture view of an output render buffer, imported once. Capture copies sample it.
fn render_buffer_capture_source(
    renderer: &mut dyn Renderer,
    buffer: &mut RenderBuffer,
) -> Result<Rc<dyn Texture>, crate::render::RendererError> {
    if let Some(texture) = &buffer.capture_source {
        return Ok(Rc::clone(texture));
    }
    let Some(dmabuf) = buffer.bo.dmabuf() else {
        return Err(crate::render::RendererError::ImportFailed);
    };
    let texture = renderer.import_dmabuf(dmabuf)?;
    buffer.capture_source = Some(Rc::clone(&texture));
    Ok(texture)
}

/// GPU copies of this frame into client dma-bufs, one result per job.
fn copy_output_capture_dmabufs(
    drm: &mut Drm,
    drm_crtc_id: u32,
    output_fence: Option<&std::os::fd::OwnedFd>,
    jobs: Vec<crate::capture::DmabufCopyJob>,
    cursor: Option<&crate::capture::CaptureCursorImage>,
) -> Vec<crate::capture::DmabufCopyResult> {
    let sync_mode = crate::capture_dmabuf::capture_sync_mode(&*drm.renderer);
    let Drm { renderer, outputs, capture_targets, .. } = drm;
    let renderer: &mut dyn Renderer = &mut **renderer;
    let source = match outputs.get_mut(&drm_crtc_id) {
        Some(output) => {
            let crtc = output.crtc_bounds();
            let size = (crtc.width, crtc.height);
            let buffer = output.pipeline.render_buffer_mut();
            render_buffer_capture_source(&mut *renderer, buffer).map(|texture| (texture, size))
        }
        None => Err(crate::render::RendererError::RenderFailed),
    };
    if let Err(error) = &source {
        log::warn!("output buffer cannot be sampled for a dma-buf capture: {error}");
    }
    jobs.into_iter()
        .map(|job| {
            // A source failure is not the client's buffer: report `unknown`.
            let result = match &source {
                Ok((texture, size)) => {
                    let cursor = if job.cursor == crate::capture::CaptureCursor::Painted {
                        cursor
                    } else {
                        None
                    };
                    crate::capture_dmabuf::copy_output_to_dmabuf(
                        &mut *renderer,
                        &mut *capture_targets,
                        Rc::clone(texture),
                        *size,
                        &job.content,
                        job.rect,
                        cursor,
                        sync_mode,
                        output_fence,
                    )
                }
                Err(_) => Err(crate::render::RendererError::RenderFailed),
            };
            crate::capture::DmabufCopyResult { job_id: job.job_id, result }
        })
        .collect()
}

struct PreparedToplevelCapture {
    job_id: crate::capture::CaptureJobId,
    key: crate::capture::ToplevelKey,
    width: i32,
    height: i32,
    bounds: Option<RectI>,
    scale: crate::state::FractionalScale,
    snapshots: Vec<crate::wayland_objects::wl_surface::SurfaceRenderState>,
    visual: Option<RootSurfaceVisualState>,
    /// Client dma-buf of a dma-buf job. `None` for SHM.
    dmabuf: Option<Rc<crate::buffer_content::BufferContent>>,
    /// Painted cursor for a dma-buf job. SHM jobs blend it on the CPU later.
    cursor: Option<crate::capture::CaptureCursorImage>,
}

struct RenderedToplevelCapture {
    key: crate::capture::ToplevelKey,
    bounds_width: i32,
    bounds_height: i32,
    damage: Vec<crate::capture::CapturePixelRect>,
    copy: crate::capture::RenderedOutputCopy,
    /// Result of a GPU copy into a client dma-buf. `None` for the SHM readback path.
    gpu: Option<Result<Option<std::os::fd::OwnedFd>, crate::render::RendererError>>,
}

fn sample_pending_toplevel_captures(
    state: &mut State,
    drm_id: DrmId,
    drm_crtc_id: u32,
    output_id: OutputId,
    frame_time_msec: u32,
    dispatcher: &mut Dispatcher,
) {
    if !crate::capture::toplevel_sample_pending(&state.capture, output_id) {
        return;
    }
    if state.session_lock.input_gated() {
        for job_id in crate::capture::toplevel_jobs_for_output(&state.capture, output_id) {
            crate::capture::fail_capture(state, job_id);
        }
        return;
    }
    let jobs = crate::capture::toplevel_jobs_for_output(&state.capture, output_id);
    let mut prepared = Vec::new();
    for job_id in jobs {
        let Some((key, width, height)) = crate::capture::queued_toplevel_job(state, job_id) else {
            continue;
        };
        let bounds = crate::capture::toplevel_rendered_bounds(state, key);
        let scale = bounds
            .map(|bounds| crate::capture::toplevel_capture_scale(state, bounds))
            .unwrap_or(crate::state::FractionalScale::ONE);
        let snapshots = crate::capture::peek_toplevel_snapshots(state, key);
        let visual = crate::capture::toplevel_root_surface(state, key)
            .and_then(|root| state.root_surface_visual_state(root));
        let dmabuf = crate::capture::job_dmabuf_content(state, job_id);
        let cursor = if dmabuf.is_some()
            && crate::capture::capture_job_cursor(state, job_id)
                == Some(crate::capture::CaptureCursor::Painted)
        {
            crate::capture::toplevel_cursor_image(state, key)
        } else {
            None
        };
        prepared.push(PreparedToplevelCapture {
            job_id,
            key,
            width,
            height,
            bounds,
            scale,
            snapshots,
            visual,
            dmabuf,
            cursor,
        });
    }
    let rendered = {
        let (objects, drm_map) = (&mut state.objects, &mut state.drm);
        let drm = drm_map.get_mut(drm_id);
        render_prepared_toplevels(objects, drm, drm_crtc_id, &prepared)
    };
    let timestamp = crate::capture::capture_timestamp_now();
    for mut item in rendered {
        crate::capture::complete_offscreen_toplevel_frame_callbacks(
            state,
            item.key,
            frame_time_msec,
            dispatcher,
        );
        if let Some(gpu) = item.gpu.take() {
            crate::capture::apply_dmabuf_toplevel(
                &mut state.capture,
                item.key,
                item.bounds_width,
                item.bounds_height,
                &item.damage,
                item.copy.job_id,
                gpu,
                timestamp,
            );
            continue;
        }
        if crate::capture::capture_job_cursor(state, item.copy.job_id)
            == Some(crate::capture::CaptureCursor::Painted)
        {
            crate::capture::paint_toplevel_cursor(
                state,
                item.key,
                &mut item.copy.bytes,
                item.copy.stride,
            );
        }
        crate::capture::apply_rendered_toplevel(
            &mut state.capture,
            &state.objects,
            item.key,
            item.bounds_width,
            item.bounds_height,
            &item.damage,
            item.copy,
            timestamp,
        );
    }
}

/// Snapshot damage of a toplevel in its capture buffer pixels.
fn toplevel_snapshot_damage(
    snapshots: &[crate::wayland_objects::wl_surface::SurfaceRenderState],
    bounds: RectI,
    scale: crate::state::FractionalScale,
) -> Vec<crate::capture::CapturePixelRect> {
    snapshots
        .iter()
        .flat_map(|snapshot| snapshot.damage.rects().iter().copied())
        .filter_map(|rect| {
            let physical = rect.translate(-bounds.x, -bounds.y).scaled_out(scale)?;
            Some(crate::capture::CapturePixelRect {
                x: physical.x,
                y: physical.y,
                width: physical.width,
                height: physical.height,
            })
        })
        .collect()
}

fn render_prepared_toplevels(
    objects: &mut crate::state::IndexMap<ObjectId, Box<dyn Object>>,
    drm: &mut Drm,
    drm_crtc_id: u32,
    prepared: &[PreparedToplevelCapture],
) -> Vec<RenderedToplevelCapture> {
    drm.bind_context();
    prepared
        .iter()
        .map(|item| {
            let failed = |bounds_width, bounds_height| RenderedToplevelCapture {
                key: item.key,
                bounds_width,
                bounds_height,
                damage: Vec::new(),
                copy: crate::capture::RenderedOutputCopy {
                    job_id: item.job_id,
                    bytes: Vec::new(),
                    stride: 0,
                    read_ok: false,
                },
                gpu: None,
            };
            let Some(bounds) = item.bounds else {
                return failed(0, 0);
            };
            let Some((pixel_width, pixel_height)) = bounds.capture_pixel_size(item.scale) else {
                return failed(bounds.width, bounds.height);
            };
            if pixel_width != item.width
                || pixel_height != item.height
                || pixel_width > 16_384
                || pixel_height > 16_384
            {
                return failed(pixel_width, pixel_height);
            }
            let mut items = Vec::new();
            let mut elements = Vec::new();
            let alpha = item
                .visual
                .map(|visual| visual.effects.opacity_alpha)
                .unwrap_or(u8::MAX);
            let effect_start = elements.len();
            push_root_surface_effect_elements(&mut elements, item.visual, FramePhase::UnderWindow);
            push_root_surface_effect_elements(&mut elements, item.visual, FramePhase::OverWindow);
            push_root_surface_effect_elements(&mut elements, item.visual, FramePhase::Overlay);
            let mut window_effects = elements.split_off(effect_start);
            window_effects.retain(|element| {
                !matches!(
                    element,
                    RecordedFrameElement::Effect {
                        element: EffectElement::WindowBlurBackdrop { .. },
                        ..
                    }
                )
            });
            elements.append(&mut window_effects);
            let item_start = items.len();
            push_scene_items_from_snapshots(
                &mut items,
                objects,
                drm,
                drm_crtc_id,
                bounds,
                item.snapshots.clone(),
                false,
                item.visual.and_then(|visual| visual.clip),
                item.visual
                    .is_some_and(|visual| visual.border_covers_clip_edge()),
                alpha,
                None,
                item.scale,
                None,
                false,
                None,
                false,
            );
            push_scene_item_frame_elements(&mut elements, item_start..items.len());
            translate_scene_items(&mut items, -bounds.x, -bounds.y);
            translate_recorded_frame_elements(&mut elements, -bounds.x, -bounds.y);
            scale_scene_items(&mut items, item.scale);
            scale_recorded_frame_elements(&mut elements, item.scale);
            let recipe = build_output_frame_recipe(&items, &elements, None, &[]);
            wait_scene_acquires(drm, &items, &[]);
            let (reference_width, reference_height) = drm
                .output(drm_crtc_id)
                .map(|output| {
                    let buffer = output.render_buffer();
                    (buffer.width, buffer.height)
                })
                .unwrap_or((pixel_width, pixel_height));
            if let Some(content) = item.dmabuf.as_ref() {
                let sync_mode = crate::capture_dmabuf::capture_sync_mode(&*drm.renderer);
                let Drm { renderer, capture_targets, .. } = &mut *drm;
                let gpu = crate::capture_dmabuf::render_toplevel_to_dmabuf(
                    &mut **renderer,
                    &mut *capture_targets,
                    content,
                    recipe,
                    item.cursor.as_ref(),
                    sync_mode,
                    (reference_width, reference_height),
                );
                return RenderedToplevelCapture {
                    key: item.key,
                    bounds_width: pixel_width,
                    bounds_height: pixel_height,
                    damage: toplevel_snapshot_damage(&item.snapshots, bounds, item.scale),
                    copy: crate::capture::RenderedOutputCopy {
                        job_id: item.job_id,
                        bytes: Vec::new(),
                        stride: 0,
                        read_ok: gpu.is_ok(),
                    },
                    gpu: Some(gpu),
                };
            }
            let mut target = match drm
                .renderer
                .create_offscreen_target(pixel_width, pixel_height)
            {
                Ok(target) => target,
                Err(_) => return failed(pixel_width, pixel_height),
            };
            let Some(capture_rect) = RectI::new(0, 0, pixel_width, pixel_height) else {
                return failed(pixel_width, pixel_height);
            };
            let damage = DamageRegion::from_rect(capture_rect);
            if drm
                .renderer
                .render(
                    &mut *target,
                    RenderFrame {
                        recipe: &recipe,
                        damage: &damage,
                        preserve_contents: false,
                        presentation_transform: OutputPresentationTransform::FlipY,
                        sync_mode: RenderSyncMode::BlockingFinishFallback,
                        blur_reference: Some((reference_width, reference_height)),
                        clear_color: None,
                        linear_blend: None,
                        supersample: None,
                    },
                )
                .is_err()
            {
                return failed(pixel_width, pixel_height);
            }
            let stride = (pixel_width as usize).saturating_mul(4);
            let mut bytes = vec![0u8; stride.saturating_mul(pixel_height.max(0) as usize)];
            let read_ok = drm
                .renderer
                .readback(&*target, capture_rect, stride, &mut bytes)
                .is_ok();
            let damage = toplevel_snapshot_damage(&item.snapshots, bounds, item.scale);
            RenderedToplevelCapture {
                key: item.key,
                bounds_width: pixel_width,
                bounds_height: pixel_height,
                damage,
                copy: crate::capture::RenderedOutputCopy {
                    job_id: item.job_id,
                    bytes,
                    stride,
                    read_ok,
                },
                gpu: None,
            }
        })
        .collect()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RenderFailureAction {
    DiscardAndRetry,
    DeviceLostRemoveBackend,
}

fn render_output_failure_decision(error: &crate::render::RendererError) -> RenderFailureAction {
    if matches!(error, crate::render::RendererError::DeviceLost) {
        RenderFailureAction::DeviceLostRemoveBackend
    } else {
        RenderFailureAction::DiscardAndRetry
    }
}

/// Aspect-preserving letterbox/pillarbox destination rectangle `(x, y, w, h)`
/// and uniform scale factor for fitting `(src_w, src_h)` into `(dst_w, dst_h)`.
pub(crate) fn compute_mirror_letterbox(
    src_w: i32,
    src_h: i32,
    dst_w: i32,
    dst_h: i32,
) -> (RectI, f64) {
    if src_w <= 0 || src_h <= 0 || dst_w <= 0 || dst_h <= 0 {
        return (
            RectI::new(0, 0, dst_w.max(0), dst_h.max(0)).expect("non-negative dimensions"),
            1.0,
        );
    }
    let scale = (dst_w as f64 / src_w as f64).min(dst_h as f64 / src_h as f64);
    let fit_w = (src_w as f64 * scale).round().clamp(1.0, dst_w as f64) as i32;
    let fit_h = (src_h as f64 * scale).round().clamp(1.0, dst_h as f64) as i32;
    let x = (dst_w - fit_w) / 2;
    let y = (dst_h - fit_h) / 2;
    (RectI::new(x, y, fit_w, fit_h).expect("letterbox rect must be non-negative"), scale)
}

fn mirror_texture_element(
    texture: Rc<dyn Texture>,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    damage: DamageRegion,
    blend: bool,
) -> FrameElement {
    FrameElement::Texture {
        phase: FramePhase::Content,
        element: TextureElement {
            source: TextureSource::Texture,
            texture,
            x,
            y,
            width,
            height,
            tex_transform: transform::Mat3::identity(),
            damage,
            blend,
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

fn build_mirror_frame_recipe(
    renderer: &mut dyn Renderer,
    source: Option<(Rc<dyn Texture>, (i32, i32))>,
    src_crtc_size: (i32, i32),
    dst_width: i32,
    dst_height: i32,
    cursor_overlay: Option<&crate::capture::CaptureCursorImage>,
) -> OutputFrameRecipe {
    let Some((src_tex, (src_w, src_h))) = source else {
        return OutputFrameRecipe::default();
    };
    if src_w <= 0 || src_h <= 0 || dst_width <= 0 || dst_height <= 0 {
        return OutputFrameRecipe::default();
    }
    let (letterbox_rect, _scale) = compute_mirror_letterbox(src_w, src_h, dst_width, dst_height);
    let (src_crtc_w, src_crtc_h) =
        if src_crtc_size.0 > 0 && src_crtc_size.1 > 0 { src_crtc_size } else { (src_w, src_h) };
    let cursor_scale_x = f64::from(letterbox_rect.width) / f64::from(src_crtc_w);
    let cursor_scale_y = f64::from(letterbox_rect.height) / f64::from(src_crtc_h);
    let full_damage = RectI::new(0, 0, dst_width, dst_height)
        .map(DamageRegion::from_rect)
        .unwrap_or_default();
    let mut elements = vec![mirror_texture_element(
        src_tex,
        letterbox_rect.x,
        letterbox_rect.y,
        letterbox_rect.width,
        letterbox_rect.height,
        full_damage.clone(),
        false,
    )];
    if let Some(cursor) = cursor_overlay {
        if let Some(pixels) = crate::capture::oriented_cursor_pixels(cursor) {
            match renderer.import_shm(ShmImage {
                bytes: &pixels.argb,
                width: pixels.width,
                height: pixels.height,
                stride: pixels.stride,
                fourcc: DrmFourcc::Argb8888,
            }) {
                Ok(cursor_tex) => {
                    let place = pixels.place;
                    let cx =
                        letterbox_rect.x + (f64::from(place.x) * cursor_scale_x).round() as i32;
                    let cy =
                        letterbox_rect.y + (f64::from(place.y) * cursor_scale_y).round() as i32;
                    let cw = (f64::from(place.width) * cursor_scale_x).round().max(1.0) as i32;
                    let ch = (f64::from(place.height) * cursor_scale_y).round().max(1.0) as i32;
                    elements.push(mirror_texture_element(
                        cursor_tex,
                        cx,
                        cy,
                        cw,
                        ch,
                        full_damage,
                        true,
                    ));
                }
                Err(error) => {
                    log::warn!("mirror cursor upload failed: {error}");
                }
            }
        }
    }
    OutputFrameRecipe { elements }
}

fn service_drm_output_capture(
    capture: &mut crate::capture::CaptureRegistry,
    objects: &crate::indexmap::IndexMap<ObjectId, Box<dyn Object>>,
    outputs: &crate::indexmap::IndexMap<OutputId, crate::state::Output>,
    drm: &mut Drm,
    drm_crtc_id: u32,
    output_id: OutputId,
    damage: &DamageRegion,
    render_fence: Option<&OwnedFd>,
    capture_cursor: Option<&crate::capture::CaptureCursorImage>,
) {
    if !crate::capture::output_sample_pending(capture, output_id) {
        return;
    }
    let (mode_width, mode_height, scale, transform) = outputs
        .try_get(output_id)
        .map(|output| {
            (output.current_mode.width, output.current_mode.height, output.scale, output.transform)
        })
        .unwrap_or((0, 0, crate::state::FractionalScale::ONE, 0));
    let src_size = drm
        .output(drm_crtc_id)
        .map(|output| {
            let bounds = output.output_bounds();
            (bounds.width, bounds.height)
        })
        .unwrap_or((mode_width, mode_height));
    let frame_damage: Vec<_> = damage
        .rects()
        .iter()
        .filter_map(|rect| {
            let mapped = if src_size != (mode_width, mode_height) {
                scale_damage_rect_to_crtc(*rect, src_size, (mode_width, mode_height))?
            } else {
                *rect
            };
            Some(crate::capture::CapturePixelRect {
                x: mapped.x,
                y: mapped.y,
                width: mapped.width,
                height: mapped.height,
            })
        })
        .collect();
    let specs = crate::capture::output_copy_specs(capture, objects, output_id);
    let copies = read_output_capture_copies(drm, drm_crtc_id, specs, capture_cursor);
    crate::capture::apply_rendered_output(
        capture,
        objects,
        output_id,
        mode_width,
        mode_height,
        scale,
        transform,
        &frame_damage,
        copies,
        crate::capture::capture_timestamp_now(),
    );
    let dmabuf_jobs = crate::capture::output_dmabuf_jobs(capture, objects, output_id);
    let results = if dmabuf_jobs.is_empty() {
        Vec::new()
    } else {
        copy_output_capture_dmabufs(drm, drm_crtc_id, render_fence, dmabuf_jobs, capture_cursor)
    };
    // Always run: a queued dma-buf job whose buffer is gone is skipped by output_dmabuf_jobs and must still be failed here.
    crate::capture::apply_dmabuf_output_copies(
        capture,
        output_id,
        mode_width,
        mode_height,
        scale,
        transform,
        &frame_damage,
        results,
        crate::capture::capture_timestamp_now(),
    );
}

impl DrmOutputModel {
    fn model_id(&self) -> OutputId {
        self.output_id
    }

    fn handle_device_lost(&self, state: &mut State, dispatcher: &mut Dispatcher) {
        let output_ids = state.output_ids_for_backend(BackendOutputRef::new(self.drm_id));
        for out_id in &output_ids {
            dispatcher.dispatch_to(output_scheduler_id(*out_id), OutputSchedulerAction::Disarm);
        }
        let (already_lost, damage_blobs, drm_fd) =
            if let Some(drm) = state.drm.try_get_mut(self.drm_id) {
                let already_lost = std::mem::replace(&mut drm.device_lost, true);
                let mut damage_blobs = Vec::with_capacity(drm.outputs.len());
                for output in drm.outputs.values_mut() {
                    let (_, b) = output.pipeline.quiesce();
                    if let Some(blob) = b {
                        damage_blobs.push(blob);
                    }
                }
                (already_lost, damage_blobs, Some(drm.fd.clone()))
            } else {
                (true, Vec::new(), None)
            };
        if let Some(drm_fd) = drm_fd {
            for blob in damage_blobs {
                drm_fd.destroy_blob_u64(blob);
            }
        }
        let mut discarded_feedbacks = Vec::new();
        for out_id in &output_ids {
            discarded_feedbacks.extend(state.presentation.discard_timeline(*out_id));
        }
        if !discarded_feedbacks.is_empty() {
            PresentationSubsystem::dispatch_discarded(dispatcher, &discarded_feedbacks);
        }
        if !already_lost {
            dispatcher.dispatch(crate::udev::UdevAction::DrmDeviceLost { drm_id: self.drm_id });
        }
        state.drain_pending_buffer_releases(dispatcher);
    }

    fn render_mirror_frame(
        &mut self,
        state: &mut crate::state::State,
        dispatcher: &mut Dispatcher,
        _decision: ClockDecision,
        drm_crtc_id: u32,
    ) {
        let planner_started_at = Instant::now();
        let protected = state.session_lock.blank().is_some();
        let source_id = state.output_mirror_source(self.output_id);
        let cursor_overlay = if !protected {
            source_id.and_then(|src_id| capture_cursor_overlay(state, src_id))
        } else {
            None
        };
        let source_drm_ref = source_id.and_then(|src_id| state.outputs.try_get(src_id)?.drm_ref());
        let linear_blend = state.outputs.try_get(self.output_id).and_then(|output| {
            let tf = output.color_description.transfer_function();
            (tf == crate::color::TransferFunction::St2084Pq).then_some(tf)
        });
        let scene_build_duration = Instant::now().saturating_duration_since(planner_started_at);

        let (full_damage, render_started_at, render_result) = match source_drm_ref {
            Some((src_drm_id, src_crtc_id)) if src_drm_id != self.drm_id => {
                if let Some([src_drm, mirror_drm]) =
                    state.drm.get_disjoint_mut([src_drm_id, self.drm_id])
                {
                    mirror_drm.bind_context();
                    let dst_bounds = mirror_drm.output(drm_crtc_id).unwrap().output_bounds();
                    let full_damage = DamageRegion::from_rect(dst_bounds);
                    let (source_tex, src_crtc_size) =
                        match src_drm.output(src_crtc_id).and_then(|src_output| {
                            if src_output.pipeline.last_presented_protected() != Some(protected) {
                                return None;
                            }
                            let crtc = src_output.crtc_bounds();
                            let buf = src_output.pipeline.displayed_buffer();
                            let size = (buf.width, buf.height);
                            let dmabuf = buf.bo.dmabuf()?;
                            match mirror_drm.renderer.import_dmabuf(dmabuf) {
                                Ok(tex) => Some(((tex, size), (crtc.width, crtc.height))),
                                Err(error) => {
                                    log::warn!("cross-GPU mirror dmabuf import failed: {error}");
                                    None
                                }
                            }
                        }) {
                            Some((tex_and_size, crtc_size)) => (Some(tex_and_size), crtc_size),
                            None => (None, (0, 0)),
                        };
                    let recipe = build_mirror_frame_recipe(
                        &mut *mirror_drm.renderer,
                        source_tex,
                        src_crtc_size,
                        dst_bounds.width,
                        dst_bounds.height,
                        cursor_overlay.as_ref(),
                    );
                    let render_started_at = Instant::now();
                    let res = mirror_drm.render_output(
                        drm_crtc_id,
                        &recipe,
                        &full_damage,
                        false,
                        Some([0.0, 0.0, 0.0, 1.0]),
                        linear_blend,
                        None,
                    );
                    (full_damage, render_started_at, res)
                } else {
                    let mirror_drm = state.drm.get_mut(self.drm_id);
                    mirror_drm.bind_context();
                    let dst_bounds = mirror_drm.output(drm_crtc_id).unwrap().output_bounds();
                    let full_damage = DamageRegion::from_rect(dst_bounds);
                    let recipe = OutputFrameRecipe::default();
                    let render_started_at = Instant::now();
                    let res = mirror_drm.render_output(
                        drm_crtc_id,
                        &recipe,
                        &full_damage,
                        false,
                        Some([0.0, 0.0, 0.0, 1.0]),
                        linear_blend,
                        None,
                    );
                    (full_damage, render_started_at, res)
                }
            }
            _ => {
                let mirror_drm = state.drm.get_mut(self.drm_id);
                mirror_drm.bind_context();
                let dst_bounds = mirror_drm.output(drm_crtc_id).unwrap().output_bounds();
                let full_damage = DamageRegion::from_rect(dst_bounds);
                let (source_tex, src_crtc_size) =
                    match source_drm_ref.and_then(|(_, src_crtc_id)| {
                        let Drm { renderer, outputs, .. } = mirror_drm;
                        outputs.get_mut(&src_crtc_id).and_then(|src_output| {
                            if src_output.pipeline.last_presented_protected() != Some(protected) {
                                return None;
                            }
                            let crtc = src_output.crtc_bounds();
                            let buf = src_output.pipeline.displayed_buffer_mut();
                            let size = (buf.width, buf.height);
                            match render_buffer_capture_source(&mut **renderer, buf) {
                                Ok(tex) => Some(((tex, size), (crtc.width, crtc.height))),
                                Err(error) => {
                                    log::warn!("mirror source buffer cannot be sampled: {error}");
                                    None
                                }
                            }
                        })
                    }) {
                        Some((tex_and_size, crtc_size)) => (Some(tex_and_size), crtc_size),
                        None => (None, (0, 0)),
                    };
                let recipe = build_mirror_frame_recipe(
                    &mut *mirror_drm.renderer,
                    source_tex,
                    src_crtc_size,
                    dst_bounds.width,
                    dst_bounds.height,
                    cursor_overlay.as_ref(),
                );
                let render_started_at = Instant::now();
                let res = mirror_drm.render_output(
                    drm_crtc_id,
                    &recipe,
                    &full_damage,
                    false,
                    Some([0.0, 0.0, 0.0, 1.0]),
                    linear_blend,
                    None,
                );
                (full_damage, render_started_at, res)
            }
        };

        let drm = state.drm.get_mut(self.drm_id);
        let render_completion = match render_result {
            Ok(completion) => completion,
            Err(error) => {
                drm.output_mut(drm_crtc_id).unwrap().mark_render_failed();
                match render_output_failure_decision(&error) {
                    RenderFailureAction::DeviceLostRemoveBackend => {
                        self.handle_device_lost(state, dispatcher);
                        return;
                    }
                    RenderFailureAction::DiscardAndRetry => {
                        discard_frame_for_timeline(
                            dispatcher,
                            &[],
                            None,
                            |_| {},
                            |dispatcher, completion| {
                                dispatcher.dispatch_to(
                                    output_scheduler_id(self.output_id),
                                    OutputSchedulerAction::FrameCompleted(completion),
                                );
                            },
                        );
                        state.drain_pending_buffer_releases(dispatcher);
                        return;
                    }
                }
            }
        };

        service_drm_output_capture(
            &mut state.capture,
            &state.objects,
            &state.outputs,
            drm,
            drm_crtc_id,
            self.output_id,
            &full_damage,
            render_completion.in_fence_fd.as_ref(),
            None,
        );

        let submit_result = kms_submit::submit_render_buffer(
            drm,
            drm_crtc_id,
            &render_completion,
            &full_damage,
            &full_damage,
            Some(self.output_id),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            None,
            Vec::new(),
            Vec::new(),
            scene_build_duration,
            render_started_at,
            protected,
            false,
            Vec::new(),
        );

        let (rolled_back, hdr_rejected) = match submit_result {
            Ok(registration) => {
                state.presentation.register_submission(
                    self.output_id,
                    crate::scheduler::presentation::SubmissionRecord {
                        submission_id: registration.submission_id,
                        output_id: registration.output_id,
                        feedbacks: registration.presentation_feedbacks,
                        zero_copy: registration.zero_copy,
                        async_flip: registration.async_flip,
                    },
                );
                let watchdog_deadline = flip_watchdog_deadline_for_output(
                    &state.outputs,
                    self.output_id,
                    registration.is_modeset,
                );
                dispatcher.dispatch_to(
                    output_scheduler_id(self.output_id),
                    OutputSchedulerAction::PipelineBlocked { watchdog_deadline },
                );
                (false, registration.hdr_rejected)
            }
            Err(error) => {
                dispatch_gamma_control_failed_if_pending(
                    drm,
                    drm_crtc_id,
                    Some(self.output_id),
                    dispatcher,
                );
                drm.output_mut(drm_crtc_id).unwrap().mark_render_failed();
                if !render_completion.used_blocking_fallback {
                    if let Some(in_fence_fd) = render_completion.in_fence_fd {
                        if let Err(wait_error) = drm.renderer.wait_fence(in_fence_fd) {
                            log::warn!(
                                "failed to wait on compositor render fence after mirror submit failure: {:?}",
                                wait_error
                            );
                            if matches!(wait_error, crate::render::RendererError::DeviceLost) {
                                self.handle_device_lost(state, dispatcher);
                                return;
                            }
                        }
                    }
                }
                let rolled_back = !is_transient_modeset_commit_error(&error)
                    && drm.rollback_failed_modeset(drm_crtc_id);
                discard_frame_for_timeline(
                    dispatcher,
                    &[],
                    None,
                    |_| {},
                    |dispatcher, completion| {
                        dispatcher.dispatch_to(
                            output_scheduler_id(self.output_id),
                            OutputSchedulerAction::FrameCompleted(completion),
                        );
                    },
                );
                log::error!("Could not submit mirror DRM frame: {:?}", error);
                (rolled_back, false)
            }
        };

        if rolled_back {
            log::warn!("rolled back failed modeset on mirror output {:?}", self.output_id);
            let changed_outputs = sync_output_nodes_for_backend(state, self.drm_id);
            for output_id in &changed_outputs {
                crate::capture::output_removed(state, dispatcher, *output_id);
            }
            crate::output_management::publish_output_changes(state, dispatcher, &changed_outputs);
        }
        if rolled_back || hdr_rejected {
            state.refresh_output_color(self.output_id);
            request_output_color_redraws(state, dispatcher);
        }
        crate::capture::start_capture_fence_waiters(state, dispatcher);
        crate::capture::publish_screencopy(state, dispatcher);
        crate::capture::publish_ext_frames(state, dispatcher);
        if !crate::capture::dmabuf_jobs_pending(&state.capture, self.drm_id) {
            state.drm.get_mut(self.drm_id).prune_capture_targets();
        }
        state.drm.get_mut(self.drm_id).prune_scanout_fb_cache();
        state.drain_pending_buffer_releases(dispatcher);
    }

    fn render_frame(
        &mut self,
        state: &mut crate::state::State,
        dispatcher: &mut Dispatcher,
        decision: ClockDecision,
    ) {
        state.drain_pending_texture_invalidations();
        if state
            .drm
            .try_get(self.drm_id)
            .is_none_or(|drm| drm.device_lost)
        {
            return;
        }
        if !state.session_active
            || state
                .drm
                .try_get(self.drm_id)
                .is_some_and(|drm| drm.vt_switch_pending)
        {
            dispatcher.dispatch_to(
                output_scheduler_id(self.output_id),
                OutputSchedulerAction::RenderAttempted {
                    outcome: RenderAttemptOutcome::OutputUnavailable,
                },
            );
            return;
        }
        if !output_lit(state, self.drm_id, self.output_id) {
            dispatcher.dispatch_to(
                output_scheduler_id(self.output_id),
                OutputSchedulerAction::RenderAttempted {
                    outcome: RenderAttemptOutcome::OutputUnavailable,
                },
            );
            return;
        }
        let Some(drm_crtc_id) = state.output_crtc_id(self.output_id) else {
            dispatcher.dispatch_to(
                output_scheduler_id(self.output_id),
                OutputSchedulerAction::RenderAttempted {
                    outcome: RenderAttemptOutcome::OutputUnavailable,
                },
            );
            return;
        };
        let frame_time_msec = crate::utils::monotonic_time_msec();
        let ready = {
            let drm = state.drm.get_mut(self.drm_id);
            let ready = drm
                .output_mut(drm_crtc_id)
                .is_some_and(|output| output.begin_render());
            if ready {
                drm.install_staged_mode(drm_crtc_id);
            }
            ready
        };
        let (rolled_back, hdr_rejected) = {
            if !ready {
                let waiting_for_flip = state
                    .drm
                    .try_get(self.drm_id)
                    .is_some_and(|d| d.output_is_waiting_for_flip(drm_crtc_id));
                let outcome = if waiting_for_flip {
                    RenderAttemptOutcome::PipelineBusy
                } else {
                    RenderAttemptOutcome::OutputUnavailable
                };
                dispatcher.dispatch_to(
                    output_scheduler_id(self.output_id),
                    OutputSchedulerAction::RenderAttempted { outcome },
                );
                return;
            }
            dispatcher.dispatch_to(
                output_scheduler_id(self.output_id),
                OutputSchedulerAction::RenderAttempted { outcome: RenderAttemptOutcome::Started },
            );
            reconcile_output_supersample(
                state,
                self.drm_id,
                drm_crtc_id,
                self.output_id,
                dispatcher,
            );
            if state
                .outputs
                .try_get(self.output_id)
                .is_some_and(|o| o.mirror_of.is_some())
            {
                self.render_mirror_frame(state, dispatcher, decision, drm_crtc_id);
                return;
            }
            let planner_started_at = Instant::now();
            if crate::capture::output_capture_pending(state, self.output_id) {
                let drm = state.drm.get_mut(self.drm_id);
                if let Some(output) = drm.output_mut(drm_crtc_id) {
                    // A capture reads this frame's back buffer, so buffer age must not leave
                    // stale pixels outside the damaged area.
                    output.pipeline.set_force_full_redraw(true);
                }
            }
            let content_type = if state.config.general.send_content_type {
                state.output_fullscreen_content_type(self.output_id)
            } else {
                crate::wayland_objects::wp_content_type_v1::ContentType::None
            };
            {
                let drm = state.drm.get_mut(self.drm_id);
                drm.set_output_content_type(drm_crtc_id, content_type.drm_value());
                // This decision and the one in `submit_render_buffer` read the clock at
                // different instants. The clock only moves forward, so a write forced here
                // is due at submit too. A write that is not due here but is due by submit
                // is written without the forced redraw, which is harmless. Either way the
                // `ContentTypeTimer` armed for a deferred write sweeps the output when it is
                // due, forcing a full redraw and a frame, so no write is lost.
                match drm.output_content_type_write(drm_crtc_id, Instant::now()) {
                    ContentTypeWrite::Idle => {}
                    // Before planning, so a frame with no damage still commits the write.
                    ContentTypeWrite::Now => drm.force_full_redraw(drm_crtc_id),
                    ContentTypeWrite::At(at) => dispatcher
                        .dispatch(crate::content_type_timer::ContentTypeTimerAction::Arm { at }),
                }
            }
            let scene = state.build_scene_model();
            let output_render_plan = render_planner::collect_output_render_plan(
                state,
                self.drm_id,
                Some(self.output_id),
                frame_time_msec,
                &scene,
            );
            let scene_build_duration = Instant::now().saturating_duration_since(planner_started_at);
            let OutputRenderPlan {
                output_id,
                global_bounds: _,
                local_origin: _,
                cursor_animation_delay_msec,
                captured_frame_callbacks,
                frame,
            } = output_render_plan;
            let FramePlan {
                mut items,
                mut software_cursor_items,
                mut frame_elements,
                mut scene,
                mut in_frame_surfaces,
                mut surface_revisions,
                mut presentation_feedbacks,
                culled_presentation_feedbacks,
                mut damage,
                mut history_damage,
                mut effects,
                mut direct_scanout,
                mut scanout_candidate,
                mut cursor_plane,
                mut preserve_contents,
                protected,
                live_workspace_transition,
            } = frame;
            if !culled_presentation_feedbacks.is_empty() {
                PresentationSubsystem::dispatch_discarded(
                    dispatcher,
                    &[crate::scheduler::presentation::DiscardedFeedback {
                        feedbacks: culled_presentation_feedbacks,
                    }],
                );
            }
            let capture_pending = crate::capture::output_capture_pending(state, self.output_id);
            let has_active_mirrors = state.output_has_active_mirrors(self.output_id);
            if capture_pending || has_active_mirrors {
                direct_scanout = None;
                scanout_candidate = None;
            }
            let drm_ids: Vec<_> = state.drm.iter().map(|(drm_id, _)| drm_id).collect();
            let mut formats_changed = false;
            for drm_id in drm_ids {
                if state.drm.get_mut(drm_id).take_scanout_feedback_dirty() {
                    formats_changed = true;
                }
            }
            if formats_changed {
                crate::wayland_objects::zwp_linux_dmabuf_feedback_v1::refresh_dmabuf_feedback(
                    state, dispatcher,
                );
            }
            crate::wayland_objects::zwp_linux_dmabuf_feedback_v1::set_scanout_candidate(
                state,
                dispatcher,
                self.output_id,
                scanout_candidate,
            );
            // The cursor is blended into a painted SHM copy only. A protected frame has no
            // desktop cursor in its composition, so it does not receive one here either.
            let capture_cursor = if protected {
                None
            } else if capture_pending {
                capture_cursor_overlay(state, self.output_id)
            } else {
                None
            };
            let tearing_decision = frame_tearing_decision(
                state,
                self.output_id,
                &scene,
                &frame_elements,
                protected,
                capture_pending,
            );
            let tearing_eligible = tearing_decision.is_ok();
            let effect_color = effect_color_transform(state, self.output_id);
            let drm = state.drm.get_mut(self.drm_id);
            let target_vrr_enabled =
                matches!(decision.mode, crate::scheduler::frame_clock::FrameClockMode::Variable)
                    && drm.output_vrr_capable(drm_crtc_id);
            if let Err(error) = drm.set_output_vrr_enabled(drm_crtc_id, target_vrr_enabled) {
                log::debug!(
                    "failed to update VRR state for output {:?}: {:?}",
                    self.output_id,
                    error
                );
            }
            if let Some(output) = state.outputs.try_get_mut(self.output_id) {
                output.vrr_enabled = drm.output_vrr_enabled(drm_crtc_id);
            }
            drm.output_mut(drm_crtc_id)
                .unwrap()
                .cursor_animation_delay_msec = cursor_animation_delay_msec;

            drm.output_mut(drm_crtc_id)
                .unwrap()
                .scanout_backoff
                .advance_frame();
            if let Some(pending) = direct_scanout {
                let color_pipeline = match pending.color {
                    Some(ref transform) => {
                        let matched = drm
                            .output(drm_crtc_id)
                            .unwrap()
                            .in_use
                            .primary_plane()
                            .0
                            .color_pipelines
                            .match_transform(transform);
                        if matched.is_none() {
                            log::debug!(
                                "skipping direct scanout on {:?}: no matching primary plane color pipeline",
                                self.output_id
                            );
                        }
                        matched.map(Some)
                    }
                    None => Some(None),
                };
                if let (Some(color_pipeline), Some(dmabuf)) =
                    (color_pipeline, pending.buffer.dmabuf())
                {
                    let dmabuf_id = dmabuf.id;
                    if drm
                        .output(drm_crtc_id)
                        .unwrap()
                        .scanout_backoff
                        .is_backed_off(dmabuf_id)
                    {
                        log::debug!(
                            "skipping direct scanout on {:?}: dma-buf {:?} is in rejection backoff",
                            self.output_id,
                            dmabuf_id
                        );
                    } else {
                        match drm.get_or_create_scanout_fb(dmabuf, &pending.buffer) {
                            Err(error) => {
                                log::debug!(
                                    "direct scanout add_framebuffer failed on {:?}: {error:?}",
                                    self.output_id
                                );
                                if !is_transient_scanout_error(&error) {
                                    drm.output_mut(drm_crtc_id)
                                        .unwrap()
                                        .scanout_backoff
                                        .record_rejection(dmabuf_id, &pending.buffer);
                                }
                            }
                            Ok(framebuffer) => {
                                let candidate = DirectScanoutCandidate {
                                    bounds: pending.bounds,
                                    sync: pending.sync,
                                    framebuffer,
                                    release_token: pending.release_token,
                                    color_pipeline,
                                };
                                let submitted_cursor = cursor_plane.is_some();
                                let cursor_release_tokens = software_cursor_items
                                    .iter()
                                    .filter_map(|item| item.release_token.clone())
                                    .collect();
                                let scanout_geometry = primary_plane_geometry(
                                    candidate.bounds.width as u64,
                                    candidate.bounds.height as u64,
                                );
                                let scanout_block = drm.async_flip_block(
                                    drm_crtc_id,
                                    scanout_geometry,
                                    cursor_plane.as_ref(),
                                    false,
                                    candidate.color_pipeline.is_some(),
                                    Instant::now(),
                                );
                                match kms_submit::submit_direct_scanout(
                                    drm,
                                    drm_crtc_id,
                                    candidate,
                                    output_id,
                                    scene.clone(),
                                    in_frame_surfaces.clone(),
                                    surface_revisions.clone(),
                                    presentation_feedbacks.clone(),
                                    &mut cursor_plane,
                                    cursor_release_tokens,
                                    scene_build_duration,
                                    Instant::now(),
                                    tearing_eligible,
                                ) {
                                    Ok(registration) => {
                                        drm.output_mut(drm_crtc_id)
                                            .unwrap()
                                            .scanout_backoff
                                            .record_success(dmabuf_id);
                                        if let Some(output) =
                                            state.outputs.try_get_mut(self.output_id)
                                        {
                                            note_tearing_submission(
                                                output,
                                                registration.async_flip,
                                                sync_stop_reason(tearing_decision, scanout_block),
                                            );
                                        }
                                        state.presentation.register_submission(
                                            self.output_id,
                                            crate::scheduler::presentation::SubmissionRecord {
                                                submission_id: registration.submission_id,
                                                output_id: registration.output_id,
                                                feedbacks: registration.presentation_feedbacks,
                                                zero_copy: registration.zero_copy,
                                                async_flip: registration.async_flip,
                                            },
                                        );
                                        if submitted_cursor {
                                            drm.output_mut(drm_crtc_id)
                                                .unwrap()
                                                .note_cursor_plane_success();
                                        }
                                        dispatch_submission_frame_callbacks(
                                            &captured_frame_callbacks,
                                            frame_time_msec,
                                            dispatcher,
                                        );
                                        crate::commit_gate::note_latched(
                                            &state.commit_gate,
                                            self.output_id,
                                            &registration.in_frame_surfaces,
                                            if registration.async_flip {
                                                crate::commit_gate::LatchKind::Soft
                                            } else {
                                                crate::commit_gate::LatchKind::Hard
                                            },
                                            dispatcher,
                                        );
                                        let watchdog_deadline = flip_watchdog_deadline_for_output(
                                            &state.outputs,
                                            self.output_id,
                                            registration.is_modeset,
                                        );
                                        dispatcher.dispatch_to(
                                            output_scheduler_id(self.output_id),
                                            OutputSchedulerAction::PipelineBlocked {
                                                watchdog_deadline,
                                            },
                                        );
                                        drm.output_mut(drm_crtc_id)
                                            .unwrap()
                                            .pipeline
                                            .set_force_full_redraw(true);
                                        sample_pending_toplevel_captures(
                                            state,
                                            self.drm_id,
                                            drm_crtc_id,
                                            self.output_id,
                                            frame_time_msec,
                                            dispatcher,
                                        );
                                        crate::capture::start_capture_fence_waiters(
                                            state, dispatcher,
                                        );
                                        crate::capture::publish_screencopy(state, dispatcher);
                                        crate::capture::publish_ext_frames(state, dispatcher);
                                        if !crate::capture::dmabuf_jobs_pending(
                                            &state.capture,
                                            self.drm_id,
                                        ) {
                                            state.drm.get_mut(self.drm_id).prune_capture_targets();
                                        }
                                        drop(items);
                                        drop(software_cursor_items);
                                        state.drm.get_mut(self.drm_id).prune_scanout_fb_cache();
                                        state.drain_pending_buffer_releases(dispatcher);
                                        return;
                                    }
                                    Err(DirectScanoutSubmitError::ExportFence(error)) => {
                                        log::debug!(
                                            "direct scanout fence export failed on {:?}, falling back to compositing: {error:?}",
                                            self.output_id
                                        );
                                    }
                                    Err(DirectScanoutSubmitError::Commit(error)) => {
                                        if !is_transient_scanout_error(&error) {
                                            drm.output_mut(drm_crtc_id)
                                                .unwrap()
                                                .scanout_backoff
                                                .record_rejection(dmabuf_id, &pending.buffer);
                                        }
                                        if submitted_cursor {
                                            log::warn!(
                                                "Hardware cursor failed (atomic submission failed: {error:?}); backing off to software cursor"
                                            );
                                            drm.output_mut(drm_crtc_id)
                                                .unwrap()
                                                .note_cursor_plane_failure();
                                        }
                                        if !software_cursor_items.is_empty() || submitted_cursor {
                                            // Plan again with the held cursor so its overlay elements are recorded.
                                            let fallback_plan = render_planner::build_frame_plan(
                                                drm.output_mut(drm_crtc_id).unwrap(),
                                                items,
                                                software_cursor_items,
                                                frame_elements.clone(),
                                                None,
                                                protected,
                                                live_workspace_transition,
                                            );
                                            if !fallback_plan
                                                .culled_presentation_feedbacks
                                                .is_empty()
                                            {
                                                PresentationSubsystem::dispatch_discarded(
                                                    dispatcher,
                                                    &[crate::scheduler::presentation::DiscardedFeedback {
                                                        feedbacks: fallback_plan
                                                            .culled_presentation_feedbacks,
                                                    }],
                                                );
                                            }
                                            items = fallback_plan.items;
                                            software_cursor_items =
                                                fallback_plan.software_cursor_items;
                                            frame_elements = fallback_plan.frame_elements;
                                            scene = fallback_plan.scene;
                                            in_frame_surfaces = fallback_plan.in_frame_surfaces;
                                            surface_revisions = fallback_plan.surface_revisions;
                                            presentation_feedbacks =
                                                fallback_plan.presentation_feedbacks;
                                            damage = fallback_plan.damage;
                                            history_damage = fallback_plan.history_damage;
                                            effects = fallback_plan.effects;
                                            preserve_contents = fallback_plan.preserve_contents;
                                            cursor_plane = None;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            let (pending_modeset, output_bounds, primary_fb, has_overlay_planes) = {
                let output = drm.output(drm_crtc_id).unwrap();
                (
                    output.pending_modeset.is_some(),
                    output.output_bounds(),
                    output.render_buffer().drm_fb.id(),
                    output.in_use.overlay_planes().next().is_some(),
                )
            };
            let active_supersample = state
                .outputs
                .try_get(self.output_id)
                .and_then(|output| output.active_supersample);
            let inhibit_overlays = should_inhibit_overlays(
                capture_pending,
                has_active_mirrors,
                pending_modeset,
                protected,
                live_workspace_transition,
                active_supersample.is_some(),
            );
            let overlays = if !inhibit_overlays && has_overlay_planes {
                let primary_geometry = drm.requested_render_geometry(drm_crtc_id);
                overlay_alloc::allocate_overlay_planes(
                    drm,
                    drm_crtc_id,
                    &items,
                    &frame_elements,
                    output_bounds,
                    inhibit_overlays,
                    primary_fb,
                    primary_geometry,
                    cursor_plane.as_ref(),
                )
            } else {
                Vec::new()
            };
            let new_overlay_keys: Vec<SurfaceKey> =
                overlays.iter().map(|overlay| overlay.surface_key).collect();
            if new_overlay_keys != drm.output(drm_crtc_id).unwrap().last_overlay_surface_keys {
                damage = DamageRegion::from_rect(output_bounds);
                history_damage = DamageRegion::from_rect(output_bounds);
                preserve_contents = false;
                for item in &mut items {
                    item.damage = item
                        .state
                        .bounds
                        .intersection(output_bounds)
                        .map(DamageRegion::from_rect)
                        .unwrap_or_default();
                }
                drm.output_mut(drm_crtc_id)
                    .unwrap()
                    .pipeline
                    .set_force_full_redraw(true);
            }

            if damage.is_empty()
                && cursor_plane.is_none()
                && !drm.output(drm_crtc_id).unwrap().has_displayed_cursor_slot()
            {
                drm.output_mut(drm_crtc_id).unwrap().mark_frame_idle();
                dispatch_submission_frame_callbacks(
                    &captured_frame_callbacks,
                    frame_time_msec,
                    dispatcher,
                );
                crate::commit_gate::note_latched(
                    &state.commit_gate,
                    self.output_id,
                    &in_frame_surfaces,
                    crate::commit_gate::LatchKind::Soft,
                    dispatcher,
                );
                if !presentation_feedbacks.is_empty() {
                    PresentationSubsystem::dispatch_discarded(
                        dispatcher,
                        &[crate::scheduler::presentation::DiscardedFeedback {
                            feedbacks: presentation_feedbacks,
                        }],
                    );
                }
                dispatcher.dispatch_to(
                    output_scheduler_id(self.output_id),
                    OutputSchedulerAction::FrameCompleted(FrameCompletionOutcome::NoPresent),
                );
                if cursor_animation_delay_msec.is_some() {
                    dispatcher.dispatch_to(
                        output_scheduler_id(self.output_id),
                        OutputSchedulerAction::ScheduleAnimation {
                            delay_msec: cursor_animation_delay_msec,
                        },
                    );
                }
                (false, false)
            } else {
                let promoted_indices: Vec<usize> = overlays.iter().map(|o| o.item_index).collect();
                wait_scene_acquires(drm, &items, &promoted_indices);
                let recipe = build_output_frame_recipe(
                    &items,
                    &frame_elements,
                    effect_color,
                    &promoted_indices,
                );
                let render_started_at = Instant::now();
                let output_tf = state
                    .outputs
                    .try_get(self.output_id)
                    .map_or(crate::color::TransferFunction::Gamma22, |output| {
                        output.color_description.transfer_function()
                    });
                let linear_blend =
                    (output_tf == crate::color::TransferFunction::St2084Pq).then_some(output_tf);
                let supersample = drm
                    .output(drm_crtc_id)
                    .and_then(|output| output.gpu_supersample_size)
                    .map(|(render_width, render_height)| crate::render::GpuSupersampleFrame {
                        render_width,
                        render_height,
                        filter: state.config.general.supersample_filter,
                        output_tf,
                    });
                let render_completion = match drm.render_output(
                    drm_crtc_id,
                    &recipe,
                    &damage,
                    preserve_contents,
                    Some(output_clear_color(effect_color)),
                    linear_blend,
                    supersample,
                ) {
                    Ok(completion) => completion,
                    Err(error) => {
                        drm.output_mut(drm_crtc_id).unwrap().mark_render_failed();
                        match render_output_failure_decision(&error) {
                            RenderFailureAction::DeviceLostRemoveBackend => {
                                drop(cursor_plane);
                                if !presentation_feedbacks.is_empty() {
                                    PresentationSubsystem::dispatch_discarded(
                                        dispatcher,
                                        &[crate::scheduler::presentation::DiscardedFeedback {
                                            feedbacks: presentation_feedbacks,
                                        }],
                                    );
                                }
                                restore_plan_frame_callbacks(state, captured_frame_callbacks);
                                self.handle_device_lost(state, dispatcher);
                                return;
                            }
                            RenderFailureAction::DiscardAndRetry => {
                                drm.wait_cursor_render_from(cursor_plane.take());
                                discard_frame_for_timeline(
                                    dispatcher,
                                    &[crate::scheduler::presentation::DiscardedFeedback {
                                        feedbacks: presentation_feedbacks,
                                    }],
                                    None,
                                    |_| {},
                                    |dispatcher, completion| {
                                        dispatcher.dispatch_to(
                                            output_scheduler_id(self.output_id),
                                            OutputSchedulerAction::FrameCompleted(completion),
                                        );
                                    },
                                );
                                drop(items);
                                drop(software_cursor_items);
                                restore_plan_frame_callbacks(state, captured_frame_callbacks);
                                state.drain_pending_buffer_releases(dispatcher);
                                return;
                            }
                        }
                    }
                };
                service_drm_output_capture(
                    &mut state.capture,
                    &state.objects,
                    &state.outputs,
                    drm,
                    drm_crtc_id,
                    self.output_id,
                    &damage,
                    render_completion.in_fence_fd.as_ref(),
                    capture_cursor.as_ref(),
                );
                let submit_had_cursor_plane = cursor_plane.is_some();
                if submit_had_cursor_plane && crate::logger::ENABLE_NOISY_LOG {
                    log::debug!("Submitting DRM frame with cursor plane enabled");
                }
                let render_geometry = drm.requested_render_geometry(drm_crtc_id);
                let render_block = drm.async_flip_block(
                    drm_crtc_id,
                    render_geometry,
                    cursor_plane.as_ref(),
                    !overlays.is_empty(),
                    false,
                    Instant::now(),
                );
                let release_tokens = items
                    .iter()
                    .enumerate()
                    .filter(|(idx, _)| !promoted_indices.contains(idx))
                    .map(|(_, item)| item)
                    .chain(software_cursor_items.iter())
                    .filter_map(|item| item.release_token.clone())
                    .collect();
                let submit_had_overlays = !overlays.is_empty();
                let submit_result = kms_submit::submit_render_buffer(
                    drm,
                    drm_crtc_id,
                    &render_completion,
                    &damage,
                    &history_damage,
                    output_id,
                    scene,
                    in_frame_surfaces,
                    surface_revisions,
                    presentation_feedbacks.clone(),
                    cursor_plane,
                    release_tokens,
                    effects,
                    scene_build_duration,
                    render_started_at,
                    protected,
                    tearing_eligible,
                    overlays,
                );
                if let Err(error) = submit_result {
                    if submit_had_overlays {
                        drm.output_mut(drm_crtc_id)
                            .unwrap()
                            .pipeline
                            .set_force_full_redraw(true);
                    }
                    if submit_had_cursor_plane {
                        if !software_cursor_items.is_empty() {
                            log::warn!(
                                "Hardware cursor failed (atomic submission failed: {error:?}); backing off to software cursor"
                            );
                            let fallback_plan = render_planner::build_frame_plan(
                                drm.output_mut(drm_crtc_id).unwrap(),
                                items,
                                software_cursor_items,
                                frame_elements.clone(),
                                None,
                                protected,
                                live_workspace_transition,
                            );
                            if !fallback_plan.culled_presentation_feedbacks.is_empty() {
                                PresentationSubsystem::dispatch_discarded(
                                    dispatcher,
                                    &[crate::scheduler::presentation::DiscardedFeedback {
                                        feedbacks: fallback_plan.culled_presentation_feedbacks,
                                    }],
                                );
                            }
                            wait_scene_acquires(drm, &fallback_plan.items, &[]);
                            let fallback_recipe = build_output_frame_recipe(
                                &fallback_plan.items,
                                &fallback_plan.frame_elements,
                                effect_color,
                                &[],
                            );
                            let fallback_render_completion = match drm.render_output(
                                drm_crtc_id,
                                &fallback_recipe,
                                &fallback_plan.damage,
                                fallback_plan.preserve_contents,
                                Some(output_clear_color(effect_color)),
                                linear_blend,
                                supersample,
                            ) {
                                Ok(completion) => completion,
                                Err(error) => {
                                    drm.output_mut(drm_crtc_id).unwrap().mark_render_failed();
                                    drm.output_mut(drm_crtc_id)
                                        .unwrap()
                                        .note_cursor_plane_failure();
                                    match render_output_failure_decision(&error) {
                                        RenderFailureAction::DeviceLostRemoveBackend => {
                                            if !fallback_plan.presentation_feedbacks.is_empty() {
                                                PresentationSubsystem::dispatch_discarded(
                                                    dispatcher,
                                                    &[crate::scheduler::presentation::DiscardedFeedback {
                                                        feedbacks: fallback_plan
                                                            .presentation_feedbacks,
                                                    }],
                                                );
                                            }
                                            restore_plan_frame_callbacks(
                                                state,
                                                captured_frame_callbacks,
                                            );
                                            self.handle_device_lost(state, dispatcher);
                                            return;
                                        }
                                        RenderFailureAction::DiscardAndRetry => {
                                            discard_frame_for_timeline(
                                                dispatcher,
                                                &[crate::scheduler::presentation::DiscardedFeedback {
                                                    feedbacks: fallback_plan.presentation_feedbacks,
                                                }],
                                                None,
                                                |_| {},
                                                |dispatcher, completion| {
                                                    dispatcher.dispatch_to(
                                                        output_scheduler_id(self.output_id),
                                                        OutputSchedulerAction::FrameCompleted(
                                                            completion,
                                                        ),
                                                    );
                                                },
                                            );
                                            drop(fallback_plan.items);
                                            drop(fallback_plan.software_cursor_items);
                                            restore_plan_frame_callbacks(
                                                state,
                                                captured_frame_callbacks,
                                            );
                                            state.drain_pending_buffer_releases(dispatcher);
                                            return;
                                        }
                                    }
                                }
                            };
                            let fallback_geometry = drm.requested_render_geometry(drm_crtc_id);
                            let fallback_block = drm.async_flip_block(
                                drm_crtc_id,
                                fallback_geometry,
                                None,
                                false,
                                false,
                                Instant::now(),
                            );
                            let fallback_release_tokens = fallback_plan
                                .items
                                .iter()
                                .chain(fallback_plan.software_cursor_items.iter())
                                .filter_map(|item| item.release_token.clone())
                                .collect();
                            match kms_submit::submit_render_buffer(
                                drm,
                                drm_crtc_id,
                                &fallback_render_completion,
                                &fallback_plan.damage,
                                &fallback_plan.history_damage,
                                output_id,
                                fallback_plan.scene,
                                fallback_plan.in_frame_surfaces,
                                fallback_plan.surface_revisions,
                                fallback_plan.presentation_feedbacks.clone(),
                                None,
                                fallback_release_tokens,
                                fallback_plan.effects,
                                scene_build_duration,
                                render_started_at,
                                protected,
                                tearing_eligible,
                                Vec::new(),
                            ) {
                                Ok(registration) => {
                                    if let Some(output) = state.outputs.try_get_mut(self.output_id)
                                    {
                                        note_tearing_submission(
                                            output,
                                            registration.async_flip,
                                            sync_stop_reason(tearing_decision, fallback_block),
                                        );
                                    }
                                    state.presentation.register_submission(
                                        self.output_id,
                                        crate::scheduler::presentation::SubmissionRecord {
                                            submission_id: registration.submission_id,
                                            output_id: registration.output_id,
                                            feedbacks: registration.presentation_feedbacks,
                                            zero_copy: registration.zero_copy,
                                            async_flip: registration.async_flip,
                                        },
                                    );
                                    drm.output_mut(drm_crtc_id)
                                        .unwrap()
                                        .note_cursor_plane_failure();
                                    dispatch_submission_frame_callbacks(
                                        &captured_frame_callbacks,
                                        frame_time_msec,
                                        dispatcher,
                                    );
                                    crate::commit_gate::note_latched(
                                        &state.commit_gate,
                                        self.output_id,
                                        &registration.in_frame_surfaces,
                                        if registration.async_flip {
                                            crate::commit_gate::LatchKind::Soft
                                        } else {
                                            crate::commit_gate::LatchKind::Hard
                                        },
                                        dispatcher,
                                    );
                                    let watchdog_deadline = flip_watchdog_deadline_for_output(
                                        &state.outputs,
                                        self.output_id,
                                        registration.is_modeset,
                                    );
                                    dispatcher.dispatch_to(
                                        output_scheduler_id(self.output_id),
                                        OutputSchedulerAction::PipelineBlocked {
                                            watchdog_deadline,
                                        },
                                    );
                                    (false, registration.hdr_rejected)
                                }
                                Err(fallback_error) => {
                                    dispatch_gamma_control_failed_if_pending(
                                        drm,
                                        drm_crtc_id,
                                        output_id,
                                        dispatcher,
                                    );
                                    drm.output_mut(drm_crtc_id)
                                        .unwrap()
                                        .note_cursor_plane_failure();
                                    drm.output_mut(drm_crtc_id).unwrap().mark_render_failed();
                                    if !fallback_render_completion.used_blocking_fallback {
                                        if let Some(in_fence_fd) =
                                            fallback_render_completion.in_fence_fd
                                        {
                                            if let Err(wait_error) =
                                                drm.renderer.wait_fence(in_fence_fd)
                                            {
                                                log::warn!(
                                                    "failed to wait on compositor render fence after fallback submit failure: {:?}",
                                                    wait_error
                                                );
                                                if matches!(
                                                    wait_error,
                                                    crate::render::RendererError::DeviceLost
                                                ) {
                                                    if !fallback_plan
                                                        .presentation_feedbacks
                                                        .is_empty()
                                                    {
                                                        PresentationSubsystem::dispatch_discarded(
                                                            dispatcher,
                                                            &[crate::scheduler::presentation::DiscardedFeedback {
                                                                feedbacks: fallback_plan
                                                                    .presentation_feedbacks,
                                                            }],
                                                        );
                                                    }
                                                    restore_plan_frame_callbacks(
                                                        state,
                                                        captured_frame_callbacks,
                                                    );
                                                    self.handle_device_lost(state, dispatcher);
                                                    return;
                                                }
                                            }
                                        }
                                    }
                                    let rolled_back =
                                        !is_transient_modeset_commit_error(&fallback_error)
                                            && drm.rollback_failed_modeset(drm_crtc_id);
                                    restore_plan_frame_callbacks(state, captured_frame_callbacks);
                                    discard_frame_for_timeline(
                                        dispatcher,
                                        &[crate::scheduler::presentation::DiscardedFeedback {
                                            feedbacks: fallback_plan.presentation_feedbacks.clone(),
                                        }],
                                        None,
                                        |_| {},
                                        |dispatcher, completion| {
                                            dispatcher.dispatch_to(
                                                output_scheduler_id(self.output_id),
                                                OutputSchedulerAction::FrameCompleted(completion),
                                            );
                                        },
                                    );
                                    log::error!(
                                        "Could not submit DRM frame after software cursor fallback: {:?}",
                                        fallback_error
                                    );
                                    (rolled_back, false)
                                }
                            }
                        } else {
                            dispatch_gamma_control_failed_if_pending(
                                drm,
                                drm_crtc_id,
                                output_id,
                                dispatcher,
                            );
                            log::warn!(
                                "Hardware cursor failed (atomic submission failed: {error:?}); backing off to software cursor"
                            );
                            drm.output_mut(drm_crtc_id)
                                .unwrap()
                                .note_cursor_plane_failure();
                            drm.output_mut(drm_crtc_id).unwrap().mark_render_failed();
                            if !render_completion.used_blocking_fallback {
                                if let Some(in_fence_fd) = render_completion.in_fence_fd {
                                    if let Err(wait_error) = drm.renderer.wait_fence(in_fence_fd) {
                                        log::warn!(
                                            "failed to wait on compositor render fence after submit failure: {:?}",
                                            wait_error
                                        );
                                        if matches!(
                                            wait_error,
                                            crate::render::RendererError::DeviceLost
                                        ) {
                                            if !presentation_feedbacks.is_empty() {
                                                PresentationSubsystem::dispatch_discarded(
                                                    dispatcher,
                                                    &[crate::scheduler::presentation::DiscardedFeedback {
                                                        feedbacks: presentation_feedbacks,
                                                    }],
                                                );
                                            }
                                            restore_plan_frame_callbacks(
                                                state,
                                                captured_frame_callbacks,
                                            );
                                            self.handle_device_lost(state, dispatcher);
                                            return;
                                        }
                                    }
                                }
                            }
                            let rolled_back = !is_transient_modeset_commit_error(&error)
                                && drm.rollback_failed_modeset(drm_crtc_id);
                            restore_plan_frame_callbacks(state, captured_frame_callbacks);
                            discard_frame_for_timeline(
                                dispatcher,
                                &[crate::scheduler::presentation::DiscardedFeedback {
                                    feedbacks: presentation_feedbacks.clone(),
                                }],
                                None,
                                |_| {},
                                |dispatcher, completion| {
                                    dispatcher.dispatch_to(
                                        output_scheduler_id(self.output_id),
                                        OutputSchedulerAction::FrameCompleted(completion),
                                    );
                                },
                            );
                            log::error!("Could not submit DRM frame: {:?}", error);
                            (rolled_back, false)
                        }
                    } else {
                        dispatch_gamma_control_failed_if_pending(
                            drm,
                            drm_crtc_id,
                            output_id,
                            dispatcher,
                        );
                        drm.output_mut(drm_crtc_id).unwrap().mark_render_failed();
                        if !render_completion.used_blocking_fallback {
                            if let Some(in_fence_fd) = render_completion.in_fence_fd {
                                if let Err(wait_error) = drm.renderer.wait_fence(in_fence_fd) {
                                    log::warn!(
                                    "failed to wait on compositor render fence after submit failure: {:?}",
                                    wait_error
                                );
                                    if matches!(
                                        wait_error,
                                        crate::render::RendererError::DeviceLost
                                    ) {
                                        if !presentation_feedbacks.is_empty() {
                                            PresentationSubsystem::dispatch_discarded(
                                                dispatcher,
                                                &[crate::scheduler::presentation::DiscardedFeedback {
                                                    feedbacks: presentation_feedbacks,
                                                }],
                                            );
                                        }
                                        restore_plan_frame_callbacks(
                                            state,
                                            captured_frame_callbacks,
                                        );
                                        self.handle_device_lost(state, dispatcher);
                                        return;
                                    }
                                }
                            }
                        }
                        let rolled_back = !is_transient_modeset_commit_error(&error)
                            && drm.rollback_failed_modeset(drm_crtc_id);
                        restore_plan_frame_callbacks(state, captured_frame_callbacks);
                        discard_frame_for_timeline(
                            dispatcher,
                            &[crate::scheduler::presentation::DiscardedFeedback {
                                feedbacks: presentation_feedbacks.clone(),
                            }],
                            None,
                            |_| {},
                            |dispatcher, completion| {
                                dispatcher.dispatch_to(
                                    output_scheduler_id(self.output_id),
                                    OutputSchedulerAction::FrameCompleted(completion),
                                );
                            },
                        );
                        log::error!("Could not submit DRM frame: {:?}", error);
                        (rolled_back, false)
                    }
                } else {
                    let registration = submit_result.expect("submit result already checked");
                    if let Some(output) = state.outputs.try_get_mut(self.output_id) {
                        note_tearing_submission(
                            output,
                            registration.async_flip,
                            sync_stop_reason(tearing_decision, render_block),
                        );
                    }
                    state.presentation.register_submission(
                        self.output_id,
                        crate::scheduler::presentation::SubmissionRecord {
                            submission_id: registration.submission_id,
                            output_id: registration.output_id,
                            feedbacks: registration.presentation_feedbacks,
                            zero_copy: registration.zero_copy,
                            async_flip: registration.async_flip,
                        },
                    );
                    if submit_had_cursor_plane {
                        drm.output_mut(drm_crtc_id)
                            .unwrap()
                            .note_cursor_plane_success();
                    }
                    dispatch_submission_frame_callbacks(
                        &captured_frame_callbacks,
                        frame_time_msec,
                        dispatcher,
                    );
                    crate::commit_gate::note_latched(
                        &state.commit_gate,
                        self.output_id,
                        &registration.in_frame_surfaces,
                        if registration.async_flip {
                            crate::commit_gate::LatchKind::Soft
                        } else {
                            crate::commit_gate::LatchKind::Hard
                        },
                        dispatcher,
                    );
                    let watchdog_deadline = flip_watchdog_deadline_for_output(
                        &state.outputs,
                        self.output_id,
                        registration.is_modeset,
                    );
                    dispatcher.dispatch_to(
                        output_scheduler_id(self.output_id),
                        OutputSchedulerAction::PipelineBlocked { watchdog_deadline },
                    );
                    (false, registration.hdr_rejected)
                }
            }
        };

        if rolled_back {
            log::warn!("rolled back failed modeset on output {:?}", self.output_id);
            let changed_outputs = sync_output_nodes_for_backend(state, self.drm_id);
            for output_id in &changed_outputs {
                crate::capture::output_removed(state, dispatcher, *output_id);
            }
            crate::output_management::publish_output_changes(state, dispatcher, &changed_outputs);
        }
        if rolled_back || hdr_rejected {
            state.refresh_output_color(self.output_id);
            request_output_color_redraws(state, dispatcher);
        }
        sample_pending_toplevel_captures(
            state,
            self.drm_id,
            drm_crtc_id,
            self.output_id,
            frame_time_msec,
            dispatcher,
        );
        crate::capture::start_capture_fence_waiters(state, dispatcher);
        crate::capture::publish_screencopy(state, dispatcher);
        crate::capture::publish_ext_frames(state, dispatcher);
        if !crate::capture::dmabuf_jobs_pending(&state.capture, self.drm_id) {
            state.drm.get_mut(self.drm_id).prune_capture_targets();
        }
        state.drm.get_mut(self.drm_id).prune_scanout_fb_cache();
        state.drain_pending_buffer_releases(dispatcher);
    }

    fn handle_flip_complete(
        &mut self,
        state: &mut crate::state::State,
        dispatcher: &mut Dispatcher,
        sequence: u32,
        tv_sec: u32,
        tv_usec: u32,
        crtc_id: u32,
        submission_token: u64,
    ) {
        let Some(drm_crtc_id) = state.output_crtc_id(self.output_id) else {
            return;
        };
        if drm_crtc_id != crtc_id {
            return;
        }
        let expected_token = state
            .drm
            .try_get(self.drm_id)
            .and_then(|drm| drm.output(drm_crtc_id))
            .and_then(|o| o.in_flight_submission_id());
        let matches_in_flight = expected_token == Some(submission_token);
        if !matches_in_flight {
            log::debug!(
                "ignoring flip event with mismatched submission token on {:?} (crtc {}): got {}, expected {:?}",
                self.output_id,
                crtc_id,
                submission_token,
                expected_token,
            );
            return;
        }
        let cursor_animation_delay_msec = state
            .drm
            .get(self.drm_id)
            .output(drm_crtc_id)
            .unwrap()
            .cursor_animation_delay_msec;
        let refresh_is_constant = state
            .outputs
            .try_get(self.output_id)
            .map(|output| !output.vrr_enabled)
            .unwrap_or(true);
        let nominal_refresh_millihz = state
            .outputs
            .try_get(self.output_id)
            .map(|output| output.current_mode.refresh_millihz)
            .unwrap_or(0);
        let drm_fd = state.drm.get(self.drm_id).fd.clone();
        let mut presentation = std::mem::take(&mut state.presentation);
        let mut protected_presented = false;
        let outcome = complete_frame_for_timeline(
            dispatcher,
            &mut presentation,
            crate::scheduler::completion::TimelinePresentInfo {
                timeline: self.output_id,
                nominal_refresh_millihz,
                refresh_is_constant,
                tv_sec,
                tv_usec,
                sequence,
            },
            || {
                let drm = state.drm.get_mut(self.drm_id);
                drm.output_mut(drm_crtc_id)
                    .unwrap()
                    .finish_page_flip(submission_token)
                    .map(|completed_submission| {
                        protected_presented = completed_submission.submission.protected;
                        crate::scheduler::completion::TimelineCompletedSubmission {
                            submission_id: completed_submission.submission.id,
                            output_id: completed_submission.submission.output_id,
                            zero_copy: completed_submission.submission.zero_copy,
                            damage_blob: completed_submission.damage_blob,
                            scene_build_duration: completed_submission
                                .submission
                                .scene_build_duration,
                            render_submit_duration: completed_submission
                                .submission
                                .render_submit_duration,
                            commit_duration: completed_submission.submission.commit_duration,
                            submitted_at: completed_submission.submission.submitted_at,
                        }
                    })
            },
            |blob| {
                drm_fd.destroy_blob_u64(blob);
            },
            |dispatcher, completion| {
                dispatcher.dispatch_to(
                    output_scheduler_id(self.output_id),
                    OutputSchedulerAction::FrameCompleted(completion),
                );
            },
        );
        state.presentation = presentation;
        if !matches!(outcome, FrameCompletionOutcome::NoPresent) {
            let drm = state.drm.get_mut(self.drm_id);
            let retiring = drm
                .output_mut(drm_crtc_id)
                .and_then(|o| o.retiring_mode_buffers.take());
            if retiring.is_some() {
                drm.renderer.make_current();
                drop(retiring);
            }
        }
        if protected_presented {
            crate::wayland_objects::ext_session_lock_v1::on_protected_frame_presented(
                state,
                self.output_id,
                dispatcher,
            );
        }
        for mirror_id in state.output_mirrors_of(self.output_id) {
            request_output(state, mirror_id, dispatcher);
        }
        sync_output_nodes_for_backend(state, self.drm_id);
        request_output_color_redraws(state, dispatcher);
        dispatcher.dispatch_to(
            output_scheduler_id(self.output_id),
            OutputSchedulerAction::ScheduleAnimation { delay_msec: cursor_animation_delay_msec },
        );
        resync_power_after_flip(state, dispatcher, self.drm_id, self.output_id);
        state.drain_pending_buffer_releases(dispatcher);
    }

    fn handle_flip_watchdog(&mut self, state: &mut State, dispatcher: &mut Dispatcher) {
        let Some(drm_crtc_id) = state.output_crtc_id(self.output_id) else {
            return;
        };
        let Some(output) = state
            .drm
            .try_get(self.drm_id)
            .and_then(|drm| drm.output(drm_crtc_id))
        else {
            return;
        };
        if !output.pipeline.is_waiting_for_flip() {
            return;
        }
        let submission_id = output.in_flight_submission_id();
        let elapsed = output
            .pipeline
            .waiting_for_flip_since()
            .map(|t| t.elapsed());
        log::warn!(
            "flip watchdog fired for output {:?} (submission {:?}, elapsed {:?}); flip still pending, keeping pipeline blocked waiting for KMS completion",
            self.output_id,
            submission_id,
            elapsed,
        );
        dispatcher.dispatch_to(
            output_scheduler_id(self.output_id),
            OutputSchedulerAction::PipelineBlocked {
                watchdog_deadline: Instant::now() + MODESET_FLIP_WATCHDOG_FLOOR,
            },
        );
    }

    /// Make the CRTC match `Output::powered`. See `output_power::power_step`.
    fn sync_power(&mut self, state: &mut crate::state::State, dispatcher: &mut Dispatcher) {
        let Some(drm_crtc_id) = state.output_crtc_id(self.output_id) else {
            return;
        };
        let Some((crtc_powered, waiting)) = state
            .drm
            .try_get(self.drm_id)
            .and_then(|drm| drm.output(drm_crtc_id))
            .map(|output| (output.crtc_powered, output.pipeline.is_waiting_for_flip()))
        else {
            return;
        };
        let step = crate::output_power::power_step(
            state.session_active,
            state.output_wants_crtc(self.output_id),
            crtc_powered,
            waiting,
        );
        match step {
            crate::output_power::PowerStep::Nothing
            | crate::output_power::PowerStep::WaitForFlip => {}
            crate::output_power::PowerStep::ResumeClock => {
                dispatcher.dispatch_to(
                    output_scheduler_id(self.output_id),
                    OutputSchedulerAction::Restored,
                );
            }
            crate::output_power::PowerStep::TurnOn => {
                let result = state.drm.get_mut(self.drm_id).arm_crtc_restore(drm_crtc_id);
                match result {
                    Ok((feedbacks, damage_blob)) => {
                        settle_pipeline_reset(
                            state,
                            dispatcher,
                            self.drm_id,
                            self.output_id,
                            feedbacks,
                            damage_blob,
                        );
                        log::info!("output {:?}: CRTC power on armed", self.output_id);
                        dispatcher.dispatch_to(
                            output_scheduler_id(self.output_id),
                            OutputSchedulerAction::Restored,
                        );
                    }
                    Err(error) => {
                        log::warn!("output {:?}: power on failed: {error}", self.output_id);
                        crate::output_power::power_on_failed(state, dispatcher, self.output_id);
                    }
                }
            }
            crate::output_power::PowerStep::TurnOff => {
                dispatcher.dispatch_to(
                    output_scheduler_id(self.output_id),
                    OutputSchedulerAction::Disarm,
                );
                let result = state.drm.get_mut(self.drm_id).power_off_output(drm_crtc_id);
                match result {
                    Ok(()) => {
                        state.drain_pending_buffer_releases(dispatcher);
                        log::info!("output {:?}: CRTC powered off", self.output_id);
                    }
                    Err(error) => {
                        log::warn!("output {:?}: power off failed: {error}", self.output_id);
                        crate::output_power::set_output_power(
                            state,
                            dispatcher,
                            self.output_id,
                            true,
                        );
                        dispatcher.dispatch_to(
                            output_scheduler_id(self.output_id),
                            OutputSchedulerAction::Restored,
                        );
                        // The scheduler was disarmed above. Ask for a frame after the
                        // restore so the output repaints (the lock scene, if one is
                        // active) at once.
                        crate::drm::request_output(state, self.output_id, dispatcher);
                    }
                }
            }
        }
    }

    fn handle_session_changed(
        &mut self,
        state: &mut State,
        dispatcher: &mut Dispatcher,
        active: bool,
    ) {
        if !active {
            quiesce_output(state, dispatcher, self.drm_id, self.output_id);
        }
    }
}

/// Modeset retained outputs on the current DRM fd and ignore flips from the previous generation.
#[derive(Debug)]
pub(crate) enum OutputRestoreError {
    Refresh(String),
    Modeset(String),
}

impl OutputRestoreError {
    fn fault(&self) -> SessionFault {
        match self {
            Self::Refresh(_) => SessionFault::KmsRefresh,
            Self::Modeset(_) => SessionFault::Modeset,
        }
    }
}

impl std::fmt::Display for OutputRestoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refresh(detail) | Self::Modeset(detail) => f.write_str(detail),
        }
    }
}

pub(crate) fn resume_drm_backend(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    drm_id: DrmId,
) -> Vec<u32> {
    let generation = {
        let drm = state.drm.get_mut(drm_id);
        drm.event_generation = drm.event_generation.wrapping_add(1);
        drm.event_generation
    };
    dispatcher.dispatch_to(drm_id, DrmReaderAction::SetGeneration { generation });
    let results = state.drm.get_mut(drm_id).restore_outputs_in_place();
    let mut restored_outputs = Vec::new();
    let mut failed = Vec::new();
    for (crtc_id, result) in results {
        match result {
            Ok((feedbacks, damage_blob)) => {
                let Some(output_id) = state.output_id_for_drm_crtc(drm_id, crtc_id) else {
                    continue;
                };
                settle_pipeline_reset(state, dispatcher, drm_id, output_id, feedbacks, damage_blob);
                // The restore above already armed this CRTC, so the output is lit.
                // Set the wanted state directly: a SyncPower here could resume the
                // frame clock before the DRM fd is confirmed. confirm_ready_outputs
                // sends Restored once it is.
                if let Some(output) = state.outputs.try_get_mut(output_id) {
                    output.powered = true;
                }
                restored_outputs.push(output_id);
            }
            Err(error) => {
                isolate_session_fault(error.fault(), format!("CRTC {crtc_id}: {error}"));
                failed.push(crtc_id);
            }
        }
    }
    for output_id in restored_outputs {
        state.refresh_output_color(output_id);
    }
    for output_id in state.take_output_description_changes() {
        dispatcher.dispatch(ClientManagerAction::OutputColorDescriptionChanged { output_id });
    }
    let _ = state.take_output_color_redraws();
    failed
}

pub(crate) fn quiesce_backend(state: &mut State, dispatcher: &mut Dispatcher, drm_id: DrmId) {
    let output_ids = state.output_ids_for_backend(BackendOutputRef::new(drm_id));
    for output_id in output_ids {
        quiesce_output(state, dispatcher, drm_id, output_id);
    }
    if let Some(drm) = state.drm.try_get_mut(drm_id) {
        drm.best_effort_reset_outputs_for_pause();
    }
}

pub(crate) fn reset_outputs_for_vt_switch(state: &mut State) {
    let drm_ids: Vec<DrmId> = state.drm.iter().map(|(id, _)| id).collect();
    for drm_id in drm_ids {
        if let Some(drm) = state.drm.try_get_mut(drm_id) {
            drm.best_effort_reset_outputs_for_vt_switch();
        }
    }
}

pub(crate) fn rearm_outputs_after_vt_switch_error(state: &mut State, dispatcher: &mut Dispatcher) {
    let drm_ids: Vec<DrmId> = state.drm.iter().map(|(id, _)| id).collect();
    for drm_id in drm_ids {
        if let Some(drm) = state.drm.try_get_mut(drm_id) {
            drm.vt_switch_pending = false;
            drm.arm_outputs_for_restore();
        }
    }
    let output_ids: Vec<OutputId> = state.outputs.iter().map(|(id, _)| id).collect();
    request_outputs(state, output_ids, dispatcher);
}

pub(crate) fn quiesce_output(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    drm_id: DrmId,
    output_id: OutputId,
) {
    let Some(drm_crtc_id) = state.output_crtc_id(output_id) else {
        return;
    };
    let (feedbacks, damage_blob) = {
        let Some(output) = state
            .drm
            .try_get_mut(drm_id)
            .and_then(|drm| drm.output_mut(drm_crtc_id))
        else {
            return;
        };
        output.pipeline.quiesce()
    };
    settle_pipeline_reset(state, dispatcher, drm_id, output_id, feedbacks, damage_blob);
}

/// The user wants this output on and its CRTC is on (or turns on with the next commit).
fn output_lit(state: &State, drm_id: DrmId, output_id: OutputId) -> bool {
    if !state.output_powered(output_id) {
        return false;
    }
    let Some(drm_crtc_id) = state.output_crtc_id(output_id) else {
        return false;
    };
    state
        .drm
        .try_get(drm_id)
        .and_then(|drm| drm.output(drm_crtc_id))
        .is_some_and(|output| output.crtc_powered)
}

/// After a flip completed or was given up: retry a power change that waited for it.
fn resync_power_after_flip(
    state: &State,
    dispatcher: &mut Dispatcher,
    drm_id: DrmId,
    output_id: OutputId,
) {
    let Some(drm_crtc_id) = state.output_crtc_id(output_id) else {
        return;
    };
    let crtc_powered = state
        .drm
        .try_get(drm_id)
        .and_then(|drm| drm.output(drm_crtc_id))
        .is_some_and(|output| output.crtc_powered);
    if crtc_powered != state.output_wants_crtc(output_id) {
        dispatcher.dispatch_to(output_id, DrmAction::SyncPower);
    }
}

fn output_drm(state: &State, output_id: OutputId) -> Result<(DrmId, u32), String> {
    state
        .output_drm_ref(output_id)
        .ok_or_else(|| "output disappeared".to_string())
}

/// TEST_ONLY a re-enable. The blob goes to `reactivate_output` or `discard_reactivation`.
pub(crate) fn test_output_reactivation(
    state: &mut State,
    output_id: OutputId,
) -> Result<u64, String> {
    let (drm_id, drm_crtc_id) = output_drm(state, output_id)?;
    state
        .drm
        .try_get_mut(drm_id)
        .ok_or_else(|| "backend disappeared".to_string())?
        .test_crtc_restore(drm_crtc_id)
        .map_err(|error| error.to_string())
}

pub(crate) fn discard_reactivation(state: &State, output_id: OutputId, mode_blob_id: u64) {
    if let Ok((drm_id, _)) = output_drm(state, output_id) {
        if let Some(drm) = state.drm.try_get(drm_id) {
            drm.destroy_mode_blob(mode_blob_id);
        }
    }
}

pub(crate) fn prepare_output_mode(
    state: &mut State,
    output_id: OutputId,
    mode: &OutputMode,
) -> Result<PreparedOutputMode, String> {
    let (drm_id, drm_crtc_id) = output_drm(state, output_id)?;
    let drm = state
        .drm
        .try_get_mut(drm_id)
        .ok_or_else(|| "backend disappeared".to_string())?;
    let drm_mode = drm
        .drm_mode_for(drm_crtc_id, mode)
        .ok_or_else(|| "connector does not advertise this mode".to_string())?;
    drm.prepare_output_mode(drm_crtc_id, drm_mode)
}

pub(crate) fn discard_output_mode(
    state: &mut State,
    output_id: OutputId,
    prepared: PreparedOutputMode,
) {
    if let Ok((drm_id, _)) = output_drm(state, output_id) {
        if let Some(drm) = state.drm.try_get_mut(drm_id) {
            drm.discard_prepared_mode(prepared);
        }
    }
}

pub(crate) fn keep_tested_mode(
    state: &mut State,
    output_id: OutputId,
    prepared: PreparedOutputMode,
) {
    match output_drm(state, output_id) {
        Ok((drm_id, drm_crtc_id)) => match state.drm.try_get_mut(drm_id) {
            Some(drm) => drm.keep_tested_mode(drm_crtc_id, prepared),
            None => drop(prepared),
        },
        Err(_) => drop(prepared),
    }
}

pub(crate) fn stage_output_mode(
    state: &mut State,
    output_id: OutputId,
    prepared: PreparedOutputMode,
) {
    match output_drm(state, output_id) {
        Ok((drm_id, drm_crtc_id)) => match state.drm.try_get_mut(drm_id) {
            Some(drm) => drm.stage_output_mode(drm_crtc_id, prepared),
            None => drop(prepared),
        },
        Err(_) => drop(prepared),
    }
}

/// Arm a tested re-enable for the next frame and let the scheduler paint it.
pub(crate) fn reactivate_output(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    output_id: OutputId,
    mode_blob_id: u64,
) -> Result<(), String> {
    // Every early error before `arm_tested_crtc_restore` runs leaves the blob to us.
    let (drm_id, drm_crtc_id) = match output_drm(state, output_id) {
        Ok(ids) => ids,
        Err(error) => {
            discard_reactivation(state, output_id, mode_blob_id);
            return Err(error);
        }
    };
    if state.drm.try_get(drm_id).is_none() {
        discard_reactivation(state, output_id, mode_blob_id);
        return Err("backend disappeared".to_string());
    }
    let (feedbacks, damage_blob) = {
        // `arm_tested_crtc_restore` destroys the blob itself on its own errors.
        let drm = state
            .drm
            .try_get_mut(drm_id)
            .ok_or_else(|| "backend disappeared".to_string())?;
        let reset = drm
            .arm_tested_crtc_restore(drm_crtc_id, mode_blob_id)
            .map_err(|error| error.to_string())?;
        if let Some(output) = drm.output_mut(drm_crtc_id) {
            output.layout_disabled = false;
        }
        reset
    };
    settle_pipeline_reset(state, dispatcher, drm_id, output_id, feedbacks, damage_blob);
    dispatcher.dispatch_to(output_scheduler_id(output_id), OutputSchedulerAction::Restored);
    Ok(())
}

/// Stop rendering and fully turn off an output a client disables.
pub(crate) fn deactivate_output(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    output_id: OutputId,
) -> Result<(), String> {
    let (drm_id, drm_crtc_id) = output_drm(state, output_id)?;
    // quiesce_output uses `state.drm.get_mut`, which panics on a missing backend.
    if state.drm.try_get(drm_id).is_none() {
        return Err("backend disappeared".to_string());
    }
    dispatcher.dispatch_to(output_scheduler_id(output_id), OutputSchedulerAction::Disarm);
    quiesce_output(state, dispatcher, drm_id, output_id);
    state
        .drm
        .try_get_mut(drm_id)
        .ok_or_else(|| "backend disappeared".to_string())?
        .deactivate_output_crtc(drm_crtc_id)?;
    state.drain_pending_buffer_releases(dispatcher);
    Ok(())
}

/// Rollback of a disable (the output is still enabled in `State`): relight it now,
/// or hand it to the power path, which retries on input when its TEST_ONLY fails.
pub(crate) fn relight_output(state: &mut State, dispatcher: &mut Dispatcher, output_id: OutputId) {
    if state
        .outputs
        .try_get(output_id)
        .is_some_and(|output| output.backend.is_virtual())
    {
        if state.output_powered(output_id) {
            dispatcher.dispatch_to(output_scheduler_id(output_id), OutputSchedulerAction::Restored);
        } else {
            dispatch_output_sync_power(state, output_id, dispatcher);
        }
        return;
    }
    if let Ok((drm_id, drm_crtc_id)) = output_drm(state, output_id) {
        if let Some(output) = state
            .drm
            .try_get_mut(drm_id)
            .and_then(|drm| drm.output_mut(drm_crtc_id))
        {
            output.layout_disabled = false;
        }
    }
    // A powered-off output stays dark: the power path relights it on the next wish.
    if !state.output_powered(output_id) {
        dispatch_output_sync_power(state, output_id, dispatcher);
        return;
    }
    let result = test_output_reactivation(state, output_id)
        .and_then(|blob| reactivate_output(state, dispatcher, output_id, blob));
    if let Err(error) = result {
        log::warn!("output {output_id:?}: relight after a failed configuration: {error}");
        dispatch_output_sync_power(state, output_id, dispatcher);
    }
}

fn settle_pipeline_reset(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    drm_id: DrmId,
    output_id: OutputId,
    feedbacks: Vec<SubmissionPresentationFeedback>,
    damage_blob: Option<u64>,
) {
    state.drain_pending_buffer_releases(dispatcher);
    if feedbacks.is_empty() && damage_blob.is_none() {
        return;
    }
    log::info!("clearing in-flight pipeline state for output {output_id:?}");
    discard_frame_for_timeline(
        dispatcher,
        &[crate::scheduler::presentation::DiscardedFeedback { feedbacks }],
        damage_blob,
        |blob| {
            let drm = state.drm.get(drm_id);
            drm.fd.destroy_blob_u64(blob);
        },
        |dispatcher, completion| {
            dispatcher.dispatch_to(
                output_scheduler_id(output_id),
                OutputSchedulerAction::FrameCompleted(completion),
            );
        },
    );
}

fn collect_protected_scene(
    state: &mut crate::state::State,
    drm_id: DrmId,
    drm_crtc_id: u32,
    output_id: OutputId,
    global_bounds: RectI,
) -> (Vec<SceneItem>, Vec<RecordedFrameElement>) {
    let red = matches!(state.session_lock.blank(), Some(crate::session_lock::LockBlank::Red));
    let output_color = output_color_description(state, output_id);
    let night_light = output_shader_night_light_matrix(state, output_id);
    let srgb_id = state.color_manager.srgb_gamma22().id();
    let blank_color = srgb_output_color(state, &output_color, night_light)
        .transform()
        .map(Rc::new);
    let blank = {
        let drm = state.drm.get_mut(drm_id);
        lock_blank_item(
            &mut drm.single_pixel_textures,
            drm.renderer.as_mut(),
            global_bounds,
            red,
            srgb_id,
            blank_color,
        )
    };
    let mut snapshots = Vec::new();
    if state.session_lock.shows_lock_surface(output_id) {
        if let Some(root) = state
            .session_lock
            .surface_for_output(output_id)
            .and_then(|surface| surface.try_ref(state))
            .map(|surface| surface.wl_surface())
        {
            collect_lock_surface_snapshots(
                state,
                root,
                global_bounds.x,
                global_bounds.y,
                &mut snapshots,
            );
        }
    }
    let mut items = Vec::new();
    let mut frame_elements = Vec::new();
    if let Some(blank) = blank {
        items.push(blank);
        push_scene_item_frame_elements(&mut frame_elements, 0..1);
    } else {
        log::error!("session lock blank texture is unavailable; desktop content stays hidden");
    }
    let surface_start = items.len();
    let output_scale = output_fractional_scale(state, output_id);
    {
        let (objects, drm_map) = (&mut state.objects, &mut state.drm);
        let drm = drm_map.get_mut(drm_id);
        push_scene_items_from_snapshots(
            &mut items,
            objects,
            drm,
            drm_crtc_id,
            global_bounds,
            snapshots,
            false,
            None,
            false,
            u8::MAX,
            None,
            output_scale,
            Some(&output_color),
            true,
            night_light,
            false,
        );
    }
    push_scene_item_frame_elements(&mut frame_elements, surface_start..items.len());
    (items, frame_elements)
}

fn lock_blank_item(
    single_pixel_textures: &mut crate::render::single_pixel::SinglePixelTextures,
    renderer: &mut dyn Renderer,
    bounds: RectI,
    red: bool,
    color_description_id: u64,
    color: Option<Rc<ColorTransform>>,
) -> Option<SceneItem> {
    let bgra: [u8; 4] = if red { [0, 0, 255, 255] } else { [0, 0, 0, 255] };
    let texture = single_pixel_textures.get_or_upload(renderer, bgra).ok()?;
    Some(SceneItem {
        state: SceneItemState {
            key: SceneItemKey::LockBlank,
            surface_key: None,
            content_key: SceneItemContentKey::LockBlank { red },
            bounds,
            tex_transform: transform::Mat3::identity(),
            alpha: u8::MAX,
            alpha_multiplier: u32::MAX,
            mask: SceneItemMask::None,
            color_description_id,
            render_intent: crate::color::RenderIntent::Perceptual,
            representation: crate::color::ColorRepresentation::default(),
            anr_dim: false,
        },
        mask: SceneItemMask::None,
        texture,
        damage: DamageRegion::new(),
        sample_damage_padding: 0,
        state_has_alpha: false,
        alpha: u8::MAX,
        alpha_multiplier: u32::MAX,
        opaque_region: DamageRegion::from_rect(bounds),
        opaque: true,
        sync: crate::sync::SurfaceSyncState::default(),
        scanout_buffer: None,
        overlay_buffer: None,
        color,
        scanout_candidate: false,
        content_revision: 0,
        presentation_feedbacks: Vec::new(),
        release_token: None,
    })
}

fn collect_lock_surface_snapshots(
    state: &mut crate::state::State,
    surface: Resolved<WlSurfaceId>,
    base_x: i32,
    base_y: i32,
    snapshots: &mut Vec<crate::wayland_objects::wl_surface::SurfaceRenderState>,
) {
    collect_lock_surface_snapshots_bounded(state, surface, base_x, base_y, snapshots, 0);
}

fn collect_lock_surface_snapshots_bounded(
    state: &mut crate::state::State,
    surface: Resolved<WlSurfaceId>,
    base_x: i32,
    base_y: i32,
    snapshots: &mut Vec<crate::wayland_objects::wl_surface::SurfaceRenderState>,
    depth: usize,
) {
    if depth > crate::wayland_objects::wl_surface::MAX_SURFACE_TREE_DEPTH {
        log::warn!(
            "truncating surface tree traversal past depth {}",
            crate::wayland_objects::wl_surface::MAX_SURFACE_TREE_DEPTH
        );
        return;
    }
    let (stack, mut surface_state) = {
        let Some(surface_obj) = surface.try_ref(state) else {
            return;
        };
        let Some(mut surface_state) = surface_obj.render_state_at(base_x, base_y) else {
            return;
        };
        surface_state.surface = Some(surface);
        (surface_obj.current_stack().to_vec(), surface_state)
    };
    surface_state.inherit_root_clip = false;
    for entry in &stack {
        if let StackEntry::Child(child_surface_id) = *entry {
            let child_base = {
                let Some(child_surface) = child_surface_id.try_ref(state) else {
                    continue;
                };
                let (x, y) = child_surface.current_subsurface_position();
                (surface_state.x.saturating_add(x), surface_state.y.saturating_add(y))
            };
            collect_lock_surface_snapshots_bounded(
                state,
                child_surface_id,
                child_base.0,
                child_base.1,
                snapshots,
                depth + 1,
            );
        } else {
            snapshots.push(surface_state.clone());
        }
    }
}

fn collect_surface_snapshots(
    state: &mut crate::state::State,
    surface: Resolved<WlSurfaceId>,
    base_x: i32,
    base_y: i32,
    inherit_root_clip: bool,
    snapshots: &mut Vec<crate::wayland_objects::wl_surface::SurfaceRenderState>,
) {
    collect_surface_snapshots_bounded(
        state,
        surface,
        base_x,
        base_y,
        inherit_root_clip,
        snapshots,
        0,
    );
}

fn collect_surface_snapshots_bounded(
    state: &mut crate::state::State,
    surface: Resolved<WlSurfaceId>,
    base_x: i32,
    base_y: i32,
    inherit_root_clip: bool,
    snapshots: &mut Vec<crate::wayland_objects::wl_surface::SurfaceRenderState>,
    depth: usize,
) {
    if depth > crate::wayland_objects::wl_surface::MAX_SURFACE_TREE_DEPTH {
        log::warn!(
            "truncating surface tree traversal past depth {}",
            crate::wayland_objects::wl_surface::MAX_SURFACE_TREE_DEPTH
        );
        return;
    }
    let (stack, mut surface_state) = {
        let Some(surface_obj) = surface.try_ref(state) else {
            return;
        };
        let Some(mut surface_state) = surface_obj.render_state_at(base_x, base_y) else {
            return;
        };
        surface_state.surface = Some(surface);
        (surface_obj.current_stack().to_vec(), surface_state)
    };
    surface_state.inherit_root_clip = inherit_root_clip;

    for entry in &stack {
        if let StackEntry::Child(child_surface_id) = *entry {
            let child_base = {
                let Some(child_surface) = child_surface_id.try_ref(state) else {
                    continue;
                };
                let (x, y) = child_surface.current_subsurface_position();
                (surface_state.x.saturating_add(x), surface_state.y.saturating_add(y))
            };
            collect_surface_snapshots_bounded(
                state,
                child_surface_id,
                child_base.0,
                child_base.1,
                inherit_root_clip,
                snapshots,
                depth + 1,
            );
        } else {
            snapshots.push(surface_state.clone());
        }
    }
    for popup_surface in state.popup_child_surfaces(surface) {
        let Some((popup_x, popup_y)) = state.surface_scene_origin(popup_surface) else {
            continue;
        };
        collect_surface_snapshots_bounded(
            state,
            popup_surface,
            popup_x,
            popup_y,
            false,
            snapshots,
            depth + 1,
        );
    }
}

fn scene_order(scene: &[SceneItemState]) -> Vec<SceneItemKey> {
    scene.iter().map(|item| item.key).collect()
}

const MODESET_FLIP_WATCHDOG_FLOOR: Duration = Duration::from_millis(2_000);

fn flip_watchdog_duration(refresh_millihz: u64, is_modeset: bool) -> Duration {
    let interval_ns =
        if refresh_millihz == 0 { 16_666_667 } else { 1_000_000_000_000u64 / refresh_millihz };
    let base = Duration::from_nanos(interval_ns.saturating_mul(4)).max(Duration::from_millis(50));
    if is_modeset {
        base.max(MODESET_FLIP_WATCHDOG_FLOOR)
    } else {
        base
    }
}

fn flip_watchdog_deadline_for_output(
    outputs: &crate::indexmap::IndexMap<OutputId, crate::state::Output>,
    output_id: OutputId,
    is_modeset: bool,
) -> Instant {
    let refresh_millihz = outputs
        .try_get(output_id)
        .map(|output| output.current_mode.refresh_millihz.max(0) as u64)
        .unwrap_or(60_000);
    Instant::now() + flip_watchdog_duration(refresh_millihz, is_modeset)
}

fn classify_cursor_output_visibility(
    bounds: RectI,
    output_bounds: RectI,
) -> CursorOutputVisibility {
    if !bounds.intersects(output_bounds) {
        return CursorOutputVisibility::Hidden;
    }
    if bounds.x >= output_bounds.x
        && bounds.y >= output_bounds.y
        && bounds.x2() <= output_bounds.x2()
        && bounds.y2() <= output_bounds.y2()
    {
        CursorOutputVisibility::FullyVisible
    } else {
        CursorOutputVisibility::PartiallyVisible
    }
}

fn advance_cursor_plane_state(state: CursorPlaneState) -> (CursorPlaneState, bool) {
    match state {
        CursorPlaneState::Ready => (CursorPlaneState::Ready, true),
        CursorPlaneState::Backoff { remaining_frames, consecutive_failures }
            if remaining_frames > 0 =>
        {
            (
                CursorPlaneState::Backoff {
                    remaining_frames: remaining_frames - 1,
                    consecutive_failures,
                },
                false,
            )
        }
        CursorPlaneState::Backoff { consecutive_failures, .. } => {
            (CursorPlaneState::Backoff { remaining_frames: 0, consecutive_failures }, true)
        }
    }
}

fn next_cursor_plane_backoff_state(state: CursorPlaneState) -> CursorPlaneState {
    let consecutive_failures = match state {
        CursorPlaneState::Ready => 1,
        CursorPlaneState::Backoff { consecutive_failures, .. } => {
            consecutive_failures.saturating_add(1)
        }
    };
    let shift = u32::from(consecutive_failures.saturating_sub(1).min(5));
    let remaining_frames = 1u8.checked_shl(shift).unwrap_or(32).min(32);
    CursorPlaneState::Backoff { remaining_frames, consecutive_failures }
}

fn surface_frame_callbacks_owned_by_output(
    active_output: Option<OutputId>,
    presenting_output: OutputId,
    active_output_wants_crtc: bool,
) -> bool {
    match active_output {
        Some(active) if active == presenting_output => true,
        None => true,
        Some(_) => !active_output_wants_crtc,
    }
}

fn take_plan_frame_callbacks(
    state: &mut State,
    output_id: OutputId,
    in_frame_surfaces: &[SurfaceKey],
) -> Vec<(SurfaceKey, Vec<Resolved<WlCallbackId>>)> {
    let mut captured = Vec::new();
    for &surface_key in in_frame_surfaces {
        let active_output = surface_key
            .try_ref(state)
            .and_then(|surface| surface.active_output_id());
        let active_wants_crtc = active_output.is_some_and(|id| state.output_wants_crtc(id));
        if surface_frame_callbacks_owned_by_output(active_output, output_id, active_wants_crtc) {
            let callbacks = surface_key
                .try_ref_mut(state)
                .map(|surface| surface.take_frame_callbacks())
                .unwrap_or_default();
            if !callbacks.is_empty() {
                captured.push((surface_key, callbacks));
            }
        }
    }
    captured
}

fn restore_plan_frame_callbacks(
    state: &mut State,
    captured: Vec<(SurfaceKey, Vec<Resolved<WlCallbackId>>)>,
) {
    for (surface_key, callbacks) in captured {
        if let Some(surface) = surface_key.try_ref_mut(state) {
            surface.restore_frame_callbacks(callbacks);
        }
    }
}

fn dispatch_submission_frame_callbacks(
    captured_callbacks: &[(SurfaceKey, Vec<Resolved<WlCallbackId>>)],
    frame_time_msec: u32,
    dispatcher: &mut Dispatcher,
) {
    let mut per_client = BTreeMap::<ClientId, Vec<Resolved<WlCallbackId>>>::new();
    for (_, callbacks) in captured_callbacks {
        for &callback in callbacks {
            per_client
                .entry(callback.client_id())
                .or_default()
                .push(callback);
        }
    }
    for (client_id, callbacks) in per_client {
        dispatcher.dispatch_to(
            client_id,
            ClientAction::CompleteFrameCallbacks { callbacks, time_msec: frame_time_msec },
        );
    }
}

pub(crate) fn dispatch_virtual_output_frame_callbacks(
    state: &mut State,
    output_id: OutputId,
    frame_time_msec: u32,
    dispatcher: &mut Dispatcher,
) {
    let surfaces: Vec<SurfaceKey> = state
        .objects
        .iter()
        .filter_map(|(object_id, object)| {
            let surface = object.downcast_ref::<WlSurface>()?;
            let active_output = surface.active_output_id();
            let active_wants_crtc = active_output.is_some_and(|id| state.output_wants_crtc(id));
            surface_frame_callbacks_owned_by_output(active_output, output_id, active_wants_crtc)
                .then(|| Resolved::new(surface.client_id(), surface.surface_id(), object_id))
        })
        .collect();
    let captured = take_plan_frame_callbacks(state, output_id, &surfaces);
    if !captured.is_empty() {
        dispatch_submission_frame_callbacks(&captured, frame_time_msec, dispatcher);
    }
}

pub(crate) fn render_virtual_output_capture(
    state: &mut State,
    output_id: OutputId,
    frame_time_msec: u32,
    dispatcher: &mut Dispatcher,
) {
    let Some((mode_width, mode_height, scale, transform, linear_blend, is_mirror)) =
        state.outputs.try_get(output_id).map(|output| {
            let tf = output.color_description.transfer_function();
            let linear_blend = (tf == crate::color::TransferFunction::St2084Pq).then_some(tf);
            (
                output.current_mode.width,
                output.current_mode.height,
                output.scale,
                output.transform,
                linear_blend,
                output.mirror_of.is_some(),
            )
        })
    else {
        return;
    };
    let global_bounds = state.output_bounds(output_id).or_else(|| {
        state
            .outputs
            .try_get(output_id)
            .and_then(|output| output.logical_bounds())
    });
    let mirror_source_id = is_mirror
        .then(|| state.output_mirror_source(output_id))
        .flatten();
    let mirror_source_drm_ref =
        mirror_source_id.and_then(|src_id| state.outputs.try_get(src_id)?.drm_ref());
    let drm_id = mirror_source_drm_ref
        .map(|(src_drm_id, _)| src_drm_id)
        .or_else(|| state.drm.iter().next().map(|(drm_id, _)| drm_id));
    let specs = crate::capture::output_copy_specs(&state.capture, &state.objects, output_id);
    let (Some(drm_id), Some(global_bounds), Some(capture_rect)) =
        (drm_id, global_bounds, RectI::new(0, 0, mode_width, mode_height))
    else {
        let failed_copies = specs
            .into_iter()
            .map(|spec| crate::capture::RenderedOutputCopy {
                job_id: spec.job_id,
                bytes: Vec::new(),
                stride: spec.stride,
                read_ok: false,
            })
            .collect();
        let now = crate::capture::capture_timestamp_now();
        crate::capture::apply_rendered_output(
            &mut state.capture,
            &state.objects,
            output_id,
            mode_width,
            mode_height,
            scale,
            transform,
            &[],
            failed_copies,
            now,
        );
        crate::capture::apply_dmabuf_output_copies(
            &mut state.capture,
            output_id,
            mode_width,
            mode_height,
            scale,
            transform,
            &[],
            Vec::new(),
            now,
        );
        return;
    };

    let virtual_crtc_id = u32::MAX;
    let protected = state.session_lock.blank().is_some();
    let (recipe, capture_cursor, clear_color, blur_reference) = if is_mirror {
        let cursor_overlay = if !protected {
            mirror_source_id.and_then(|src_id| capture_cursor_overlay(state, src_id))
        } else {
            None
        };
        let drm = state.drm.get_mut(drm_id);
        drm.bind_context();
        let (source_tex, src_crtc_size) =
            match mirror_source_drm_ref.and_then(|(_, src_crtc_id)| {
                let Drm { renderer, outputs, .. } = drm;
                outputs.get_mut(&src_crtc_id).and_then(|src_output| {
                    if src_output.pipeline.last_presented_protected() != Some(protected) {
                        return None;
                    }
                    let crtc = src_output.crtc_bounds();
                    let buf = src_output.pipeline.displayed_buffer_mut();
                    let size = (buf.width, buf.height);
                    match render_buffer_capture_source(&mut **renderer, buf) {
                        Ok(tex) => Some(((tex, size), (crtc.width, crtc.height))),
                        Err(error) => {
                            log::warn!("virtual mirror source buffer cannot be sampled: {error}");
                            None
                        }
                    }
                })
            }) {
                Some((tex_and_size, crtc_size)) => (Some(tex_and_size), crtc_size),
                None => (None, (0, 0)),
            };
        let recipe = build_mirror_frame_recipe(
            &mut *drm.renderer,
            source_tex,
            src_crtc_size,
            mode_width,
            mode_height,
            cursor_overlay.as_ref(),
        );
        (recipe, None, [0.0, 0.0, 0.0, 1.0], None)
    } else {
        let (mut items, software_cursor_items, mut frame_elements) = if protected {
            let (items, frame_elements) =
                collect_protected_scene(state, drm_id, virtual_crtc_id, output_id, global_bounds);
            (items, Vec::new(), frame_elements)
        } else {
            let scene = state.build_scene_model();
            let view = state.compose_output_view(&scene, output_id, None);
            let (items, software_cursor_items, frame_elements, _, _) =
                collect_render_items_for_output_view(
                    state,
                    drm_id,
                    virtual_crtc_id,
                    output_id,
                    global_bounds,
                    frame_time_msec,
                    &view,
                );
            (items, software_cursor_items, frame_elements)
        };
        let (_, _, feedbacks, _) = collect_submission_metadata(&items, &software_cursor_items);
        if !feedbacks.is_empty() {
            PresentationSubsystem::dispatch_discarded(
                dispatcher,
                &[crate::scheduler::presentation::DiscardedFeedback { feedbacks }],
            );
        }
        translate_scene_items(&mut items, -global_bounds.x, -global_bounds.y);
        translate_recorded_frame_elements(&mut frame_elements, -global_bounds.x, -global_bounds.y);
        scale_scene_items(&mut items, scale);
        scale_recorded_frame_elements(&mut frame_elements, scale);

        let capture_cursor =
            if protected { None } else { capture_cursor_overlay(state, output_id) };
        let effect_color = effect_color_transform(state, output_id);
        let recipe = build_output_frame_recipe(&items, &frame_elements, effect_color, &[]);
        let drm = state.drm.get_mut(drm_id);
        drm.bind_context();
        wait_scene_acquires(drm, &items, &[]);
        (recipe, capture_cursor, output_clear_color(effect_color), Some((mode_width, mode_height)))
    };
    let drm = state.drm.get_mut(drm_id);

    let offscreen_target = drm
        .renderer
        .create_offscreen_target(mode_width, mode_height)
        .ok()
        .and_then(|mut target| {
            let damage = DamageRegion::from_rect(capture_rect);
            drm.renderer
                .render(
                    &mut *target,
                    RenderFrame {
                        recipe: &recipe,
                        damage: &damage,
                        preserve_contents: false,
                        presentation_transform: OutputPresentationTransform::FlipY,
                        sync_mode: crate::render::RenderSyncMode::BlockingFinishFallback,
                        blur_reference,
                        clear_color: Some(clear_color),
                        linear_blend,
                        supersample: None,
                    },
                )
                .ok()
                .map(|_| target)
        });

    let copies = specs
        .into_iter()
        .map(|spec| {
            let len = spec.stride.saturating_mul(spec.rect.height.max(0) as usize);
            let mut bytes = vec![0u8; len];
            let read_ok = match (
                &offscreen_target,
                RectI::new(spec.rect.x, spec.rect.y, spec.rect.width, spec.rect.height),
            ) {
                (Some(target), Some(rect)) => drm
                    .renderer
                    .readback(&**target, rect, spec.stride, &mut bytes)
                    .is_ok(),
                _ => false,
            };
            if read_ok && spec.cursor == crate::capture::CaptureCursor::Painted {
                if let Some(cursor) = capture_cursor.as_ref() {
                    crate::capture::blend_cursor_into_copy(
                        &mut bytes,
                        spec.stride,
                        spec.rect,
                        cursor,
                    );
                }
            }
            crate::capture::RenderedOutputCopy {
                job_id: spec.job_id,
                bytes,
                stride: spec.stride,
                read_ok,
            }
        })
        .collect();

    let frame_damage =
        [crate::capture::CapturePixelRect { x: 0, y: 0, width: mode_width, height: mode_height }];
    let now = crate::capture::capture_timestamp_now();
    crate::capture::apply_rendered_output(
        &mut state.capture,
        &state.objects,
        output_id,
        mode_width,
        mode_height,
        scale,
        transform,
        &frame_damage,
        copies,
        now,
    );
    crate::capture::apply_dmabuf_output_copies(
        &mut state.capture,
        output_id,
        mode_width,
        mode_height,
        scale,
        transform,
        &frame_damage,
        Vec::new(),
        now,
    );
}

fn scene_item_requires_non_color_compositing(item: &SceneItem) -> bool {
    item.alpha < u8::MAX
        || item.alpha_multiplier < u32::MAX
        || !matches!(item.mask, SceneItemMask::None)
}

fn scene_item_requires_compositor_compositing(item: &SceneItem) -> bool {
    item.color.is_some() || scene_item_requires_non_color_compositing(item)
}

fn surface_allows_direct_scanout(
    root_clip: Option<WindowClip>,
    alpha: u8,
    alpha_multiplier: u32,
) -> bool {
    root_clip.is_none() && alpha == u8::MAX && alpha_multiplier == u32::MAX
}

fn opacity_hides_opaque_region(
    opaque_region: DamageRegion,
    opaque: bool,
    alpha: u8,
    alpha_multiplier: u32,
) -> (DamageRegion, bool) {
    if alpha < u8::MAX || alpha_multiplier < u32::MAX {
        (DamageRegion::new(), false)
    } else {
        (opaque_region, opaque)
    }
}

fn named_cursor_scene_item(
    texture: Rc<dyn Texture>,
    content_key: crate::cursor::CursorImageContentKey,
    bounds: RectI,
    color_description_id: u64,
    color: Option<Rc<ColorTransform>>,
) -> SceneItem {
    SceneItem {
        state: SceneItemState {
            key: SceneItemKey::Cursor,
            surface_key: None,
            content_key: SceneItemContentKey::NamedCursor(content_key),
            bounds,
            tex_transform: transform::Mat3::identity(),
            alpha: u8::MAX,
            alpha_multiplier: u32::MAX,
            mask: SceneItemMask::None,
            color_description_id,
            render_intent: crate::color::RenderIntent::Perceptual,
            representation: crate::color::ColorRepresentation::default(),
            anr_dim: false,
        },
        mask: SceneItemMask::None,
        texture,
        damage: DamageRegion::from_rect(bounds),
        sample_damage_padding: 0,
        state_has_alpha: true,
        alpha: u8::MAX,
        alpha_multiplier: u32::MAX,
        opaque_region: DamageRegion::new(),
        opaque: false,
        sync: crate::sync::SurfaceSyncState::default(),
        scanout_buffer: None,
        overlay_buffer: None,
        color,
        scanout_candidate: false,
        content_revision: 0,
        presentation_feedbacks: Vec::new(),
        release_token: None,
    }
}
fn collect_named_cursor_render_item(
    state: &mut crate::state::State,
    seat: crate::seats::SeatId,
    drm_id: DrmId,
    output_bounds: RectI,
    output_scale: crate::state::FractionalScale,
    now_msec: u32,
    output_color: &ImageDescription,
    night_light: Option<[[f64; 3]; 3]>,
) -> Option<(SceneItem, Option<u32>)> {
    let (pointer_x, pointer_y) = state.seats[seat].pointer_position();
    let pixels = cursor_theme_pixels(state.seats[seat].theme_cursor_size(), output_scale);
    match state.seats[seat].named_cursor_frame_at(pixels, now_msec) {
        Some((image, next_frame_in_msec)) => {
            let hotspot_x = logical_from_pixels(output_scale, image.hotspot_x);
            let hotspot_y = logical_from_pixels(output_scale, image.hotspot_y);
            let x = pointer_x.round() as i32 - hotspot_x;
            let y = pointer_y.round() as i32 - hotspot_y;
            let bounds = RectI::new(
                x,
                y,
                logical_from_pixels(output_scale, image.width),
                logical_from_pixels(output_scale, image.height),
            )?;
            if classify_cursor_output_visibility(bounds, output_bounds)
                == CursorOutputVisibility::Hidden
            {
                return None;
            }

            let srgb_id = state.color_manager.srgb_gamma22().id();
            let color = srgb_output_color(state, output_color, night_light)
                .transform()
                .map(Rc::new);
            let content_key = image.content_key();
            let drm = state.drm.get_mut(drm_id);
            let cache_key = seat_cursor_cache_key(seat, output_scale);
            let cached = drm
                .seat_cursor_textures
                .get(&cache_key)
                .filter(|(key, _)| *key == content_key)
                .map(|(_, texture)| Rc::clone(texture));
            let texture = match cached {
                Some(texture) => texture,
                None => {
                    let texture = drm
                        .renderer
                        .upload_rgba(&image.pixels_rgba, image.width, image.height)
                        .ok()?;
                    drm.seat_cursor_textures
                        .insert(cache_key, (content_key, Rc::clone(&texture)));
                    texture
                }
            };
            Some((
                named_cursor_scene_item(texture, content_key, bounds, srgb_id, color),
                next_frame_in_msec,
            ))
        }
        None => None,
    }
}

fn commit_visible_scene_state(items: &mut [SceneItem]) {
    for item in items {
        item.state.alpha = item.alpha;
        item.state.alpha_multiplier = item.alpha_multiplier;
        item.state.mask = item.mask;
    }
}

// Frame callbacks and presentation feedback follow the items actually submitted for this frame.
// Interactive participation and logical workspace activity do not create a second pacing path.
fn collect_submission_metadata(
    items: &[SceneItem],
    software_cursor_items: &[SceneItem],
) -> (
    Vec<SceneItemState>,
    Vec<SurfaceKey>,
    Vec<SubmissionPresentationFeedback>,
    Vec<(SurfaceKey, u64)>,
) {
    let scene: Vec<_> = items.iter().map(|item| item.state.clone()).collect();
    let mut in_frame_surfaces = Vec::new();
    let mut surface_revisions = Vec::new();
    let mut presentation_feedbacks = Vec::new();
    let mut seen_callbacks = BTreeSet::new();
    for item in items.iter().chain(software_cursor_items.iter()) {
        let Some(surface_key) = item.state.surface_key else {
            continue;
        };
        if seen_callbacks.insert(surface_key) {
            in_frame_surfaces.push(surface_key);
            surface_revisions.push((surface_key, item.content_revision));
        }
        presentation_feedbacks.extend(item.presentation_feedbacks.iter().copied().map(
            |feedback| SubmissionPresentationFeedback {
                feedback: feedback.feedback,
                version: feedback.version,
                surface: item.state.surface_key,
            },
        ));
    }
    (scene, in_frame_surfaces, presentation_feedbacks, surface_revisions)
}

/// Seats whose cursor is composited into frames (never on the cursor plane):
/// every live seat except seat0 that has a pointer device or a virtual
/// pointer and a visible cursor.
pub(crate) fn secondary_cursor_seats(state: &crate::state::State) -> Vec<SeatId> {
    state
        .seats
        .iter()
        .filter(|(seat, seat_state)| {
            *seat != SeatId::SEAT0 && seat_state.has_pointer() && seat_state.cursor_is_visible()
        })
        .map(|(seat, _)| seat)
        .collect()
}

/// seat0 draws its cursor (plane or software) unless it has neither a
/// pointer device nor a virtual pointer while some libinput pointer device
/// exists (all mice were moved to other seats). With no pointer device at
/// all (nested sessions, tests) it draws as today.
pub(crate) fn seat0_draws_cursor(state: &crate::state::State) -> bool {
    state.seats[SeatId::SEAT0].has_pointer()
        || !state.inputs.iter().any(|(_, input)| input.has_pointer())
}

/// Give every item of a secondary seat's cursor that seat's key, indexed so
/// that keys stay unique across seats and across subsurfaces.
fn assign_seat_cursor_keys(seat: SeatId, items: &mut [SceneItem]) {
    for (index, item) in items.iter_mut().enumerate() {
        item.state.key = SceneItemKey::SeatCursor(seat.as_u32(), index as u32);
    }
}

/// Cache key of a seat's named-cursor texture.
fn seat_cursor_cache_key(seat: SeatId, scale: crate::state::FractionalScale) -> (u32, u32) {
    (seat.as_u32(), scale.as_v120())
}

/// Whether the cache holds any entry of `seat`.
fn seat_cursor_cache_has_seat<V>(cache: &BTreeMap<(u32, u32), V>, seat: SeatId) -> bool {
    cache.keys().any(|(id, _)| *id == seat.as_u32())
}

/// Drop every cache entry of `seat`, keeping the other seats' entries.
fn seat_cursor_cache_drop_seat<V>(cache: &mut BTreeMap<(u32, u32), V>, seat: SeatId) {
    cache.retain(|(id, _), _| *id != seat.as_u32());
}

/// The seat0 cursor plane request for an output, `None` while seat0 does not
/// draw a cursor (see `seat0_draws_cursor`).
fn seat0_cursor_plane_request(
    state: &mut crate::state::State,
    output_id: OutputId,
    frame_time_msec: u32,
) -> Option<CursorPlaneRequest> {
    if !seat0_draws_cursor(state) {
        return None;
    }
    build_cursor_plane_request(state, SeatId::SEAT0, output_id, frame_time_msec)
}

fn lock_cursor_allowed_for_seat(
    lock_owner: Option<ClientId>,
    shows_lock_surface: bool,
    pointer_focus_client: Option<ClientId>,
    cursor_is_visible: bool,
    cursor_owner: Option<ClientId>,
) -> bool {
    let Some(lock_owner) = lock_owner else {
        return false;
    };
    if !shows_lock_surface || pointer_focus_client != Some(lock_owner) {
        return false;
    }
    cursor_is_visible && (cursor_owner == Some(lock_owner) || cursor_owner.is_none())
}

fn seat0_lock_cursor_allowed(state: &State, output_id: OutputId) -> bool {
    let lock_owner = state.session_lock.owner();
    let shows_lock_surface = state.session_lock.shows_lock_surface(output_id);
    let seat0 = &state.seats[SeatId::SEAT0];
    let pointer_focus_client = seat0
        .pointer_focus
        .map(|focus| focus.target.surface.client_id());
    let cursor_is_visible = seat0.cursor_is_visible();
    let cursor_owner = seat0.cursor_owner_client_id();
    lock_cursor_allowed_for_seat(
        lock_owner,
        shows_lock_surface,
        pointer_focus_client,
        cursor_is_visible,
        cursor_owner,
    )
}

fn collect_seat0_lock_cursor(
    state: &mut State,
    drm_id: DrmId,
    drm_crtc_id: u32,
    output_id: OutputId,
    output_bounds: RectI,
    frame_time_msec: u32,
    output_scale: crate::state::FractionalScale,
) -> (Vec<SceneItem>, Option<CursorPlaneCandidate>, Option<u32>) {
    if !seat0_draws_cursor(state) {
        return (Vec::new(), None, None);
    }
    let output_color = output_color_description(state, output_id);
    let night_light = output_shader_night_light_matrix(state, output_id);
    let mut cursor_animation_delay_msec = None;
    let cursor_plane = {
        let cursor_request = seat0_cursor_plane_request(state, output_id, frame_time_msec);
        let allow_cursor_plane = {
            let drm = state.drm.get_mut(drm_id);
            cursor_request.is_some()
                && drm
                    .output_mut(drm_crtc_id)
                    .is_some_and(DrmOutput::cursor_plane_available)
        };
        if allow_cursor_plane {
            let request = cursor_request.as_ref().unwrap();
            let cursor_plane = state
                .drm
                .get_mut(drm_id)
                .collect_cursor_plane_candidate(drm_crtc_id, request);
            if cursor_plane.is_some() {
                cursor_animation_delay_msec = request.next_frame_in_msec;
            }
            cursor_plane
        } else {
            None
        }
    };
    let (software_cursor_items, software_cursor_animation_delay_msec) =
        collect_software_cursor_items(
            state,
            SeatId::SEAT0,
            drm_id,
            drm_crtc_id,
            output_bounds,
            frame_time_msec,
            output_scale,
            &output_color,
            night_light,
        );
    if cursor_animation_delay_msec.is_none() {
        cursor_animation_delay_msec = software_cursor_animation_delay_msec;
    }
    (software_cursor_items, cursor_plane, cursor_animation_delay_msec)
}

/// Cursors of seats other than seat0, composited as overlay items.
///
/// Consequences: on an output showing another seat's cursor, tearing is off
/// and direct scanout is not used (an overlay item sits above the content),
/// and a cursor appearing or disappearing changes the scene's key order,
/// which `scene_change_damage` treats as a full redraw of that output.
/// Their items are not drawn on the protected lock-blank frame, because that
/// path does not call the output-view function.
fn append_secondary_seat_cursors(
    state: &mut crate::state::State,
    drm_id: DrmId,
    drm_crtc_id: u32,
    output_bounds: RectI,
    frame_time_msec: u32,
    output_scale: crate::state::FractionalScale,
    output_color: &ImageDescription,
    night_light: Option<[[f64; 3]; 3]>,
    items: &mut Vec<SceneItem>,
    frame_elements: &mut Vec<RecordedFrameElement>,
) -> Option<u32> {
    let mut next_frame_in_msec: Option<u32> = None;
    for seat in secondary_cursor_seats(state) {
        let (mut seat_items, delay) = collect_software_cursor_items(
            state,
            seat,
            drm_id,
            drm_crtc_id,
            output_bounds,
            frame_time_msec,
            output_scale,
            output_color,
            night_light,
        );
        // Every item of another seat's cursor gets that seat's key: a named
        // cursor (key `Cursor`) and a client cursor surface (key
        // `Surface(..)`) alike, so two seats showing the same cursor
        // `wl_surface` never produce duplicate keys.
        // The index keeps keys unique when a cursor surface has subsurfaces.
        assign_seat_cursor_keys(seat, &mut seat_items);
        append_overlay_items(items, frame_elements, |items| items.extend(seat_items));
        next_frame_in_msec = match (next_frame_in_msec, delay) {
            (Some(current), Some(delay)) => Some(current.min(delay)),
            (current, delay) => current.or(delay),
        };
    }
    next_frame_in_msec
}

fn capture_cursor_overlay(
    state: &mut crate::state::State,
    output_id: OutputId,
) -> Option<crate::capture::CaptureCursorImage> {
    let request =
        seat0_cursor_plane_request(state, output_id, crate::utils::monotonic_time_msec())?;
    let output = state.outputs.try_get(output_id)?;
    let (argb, stride, pixel_width, pixel_height) = match &request.upload {
        CursorPlaneUploadSource::Named { image } => {
            let width = image.width.max(0) as usize;
            let height = image.height.max(0) as usize;
            if width == 0 || height == 0 {
                return None;
            }
            let stride = width.saturating_mul(4);
            let argb = rgba_to_drm_argb8888(&image.pixels_rgba, width, height, stride, height);
            (argb, stride, image.width, image.height)
        }
        CursorPlaneUploadSource::SurfaceShm { buffer } => {
            let argb = buffer.argb_bytes();
            if argb.is_empty() {
                return None;
            }
            (argb, buffer.stride(), buffer.width(), buffer.height())
        }
    };
    Some(crate::capture::CaptureCursorImage {
        local_x: request.x.saturating_sub(output.x),
        local_y: request.y.saturating_sub(output.y),
        width: request.width,
        height: request.height,
        pixel_width,
        pixel_height,
        stride,
        argb,
        mode_width: output.current_mode.width,
        mode_height: output.current_mode.height,
        scale: output.scale,
        transform: output.transform,
    })
}

fn rgba_to_drm_argb8888(
    src: &[u8],
    width: usize,
    height: usize,
    pitch: usize,
    output_height: usize,
) -> Vec<u8> {
    let mut dst = vec![0; pitch.saturating_mul(output_height)];
    let src_stride = width.saturating_mul(4);
    for row in 0..height {
        let src_row = &src[row * src_stride..(row + 1) * src_stride];
        let dst_row = &mut dst[row * pitch..row * pitch + src_stride];
        for (src_px, dst_px) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
            dst_px[0] = src_px[2];
            dst_px[1] = src_px[1];
            dst_px[2] = src_px[0];
            dst_px[3] = src_px[3];
        }
    }
    dst
}

fn import_client_texture_parts(
    single_pixel_textures: &mut crate::render::single_pixel::SinglePixelTextures,
    renderer: &mut dyn Renderer,
    buffer: &crate::buffer_content::BufferContent,
    surface: Option<&WlSurface>,
) -> Option<Rc<dyn Texture>> {
    if buffer.import_rejected() {
        log::warn!("skipping dma-buf wl_buffer rejected at creation");
        return None;
    }
    if let Some(bgra) = buffer.single_pixel_bgra() {
        return match single_pixel_textures.get_or_upload(renderer, bgra) {
            Ok(texture) => Some(texture),
            Err(error) => {
                log::warn!("failed to upload single-pixel wl_buffer: {error}");
                None
            }
        };
    }
    if let Some(dmabuf) = buffer.dmabuf() {
        return match renderer.import_dmabuf(dmabuf) {
            Ok(texture) => Some(texture),
            Err(error) => {
                log::warn!("failed to import dma-buf wl_buffer: {error}");
                None
            }
        };
    }
    // TODO(async-shm): For *visible* large wl_shm surfaces (software-rendered apps),
    // synchronous CPU->GPU upload here still runs on the compositor's main render thread.
    // Move SHM uploads onto an async staging-buffer transfer path gated on the surface
    // commit timeline (similar to jay's `async_shmem_texture`) so visible SHM commits
    // never stall frame pacing.
    let Some(sample) = buffer.shm_buffer_sample() else {
        log::warn!("shm wl_buffer has no readable pixels");
        return None;
    };
    let image = ShmImage {
        bytes: sample.bytes,
        width: sample.width,
        height: sample.height,
        stride: sample.stride,
        fourcc: sample.fourcc,
    };
    let result = if let Some(wl) = surface {
        let key = wl.shm_texture_key();
        let last_rev = renderer.cached_shm_revision(key);
        let (rev, plan) = wl.shm_upload_plan(last_rev);
        let damage = match &plan {
            crate::wayland_objects::wl_surface::ShmUploadPlan::None => {
                crate::render::ShmUploadDamage::None
            }
            crate::wayland_objects::wl_surface::ShmUploadPlan::Partial(region) => {
                crate::render::ShmUploadDamage::Partial(region.rects())
            }
            crate::wayland_objects::wl_surface::ShmUploadPlan::Full => {
                crate::render::ShmUploadDamage::Full
            }
        };
        renderer.import_shm_cached(key, rev, image, damage)
    } else {
        renderer.import_shm(image)
    };
    match result {
        Ok(texture) => Some(texture),
        Err(error) => {
            log::warn!("failed to upload shm wl_buffer: {error}");
            None
        }
    }
}

fn import_client_texture(
    drm: &mut Drm,
    buffer: &crate::buffer_content::BufferContent,
) -> Option<Rc<dyn Texture>> {
    import_client_texture_parts(&mut drm.single_pixel_textures, drm.renderer.as_mut(), buffer, None)
}

fn wait_scene_acquires(drm: &mut Drm, items: &[SceneItem], skipped_items: &[usize]) {
    for (idx, item) in items.iter().enumerate() {
        if skipped_items.contains(&idx) {
            continue;
        }
        let _ = drm.renderer.wait_acquire(&item.sync.acquire);
    }
}

fn output_fractional_scale(state: &State, output_id: OutputId) -> crate::state::FractionalScale {
    state
        .outputs
        .try_get(output_id)
        .map(|output| output.scale)
        .unwrap_or(crate::state::FractionalScale::ONE)
}

/// Physical size of `bounds` after the output-local translation and [`scale_scene_items`].
///
/// Scaling the global rect would change the width at a fractional scale when the output
/// is not at the origin. Direct scanout and sample padding both need this destination.
fn scaled_destination_size(
    bounds: RectI,
    output_bounds: RectI,
    scale: crate::state::FractionalScale,
) -> Option<(i32, i32)> {
    let local = bounds.translate(-output_bounds.x, -output_bounds.y);
    let physical = local.scaled(scale)?;
    Some((physical.width, physical.height))
}

fn sample_damage_padding_for(
    tex_transform: transform::Mat3,
    bounds: RectI,
    output_bounds: RectI,
    buffer_width: i32,
    buffer_height: i32,
    scale: crate::state::FractionalScale,
) -> i32 {
    let matches_destination = scaled_destination_size(bounds, output_bounds, scale)
        == Some((buffer_width, buffer_height));
    if tex_transform != transform::Mat3::identity() || !matches_destination {
        1
    } else {
        0
    }
}

fn push_scene_items_from_snapshots(
    items: &mut Vec<SceneItem>,
    objects: &mut crate::state::IndexMap<ObjectId, Box<dyn Object>>,
    drm: &mut Drm,
    drm_crtc_id: u32,
    output_bounds: RectI,
    snapshots: Vec<crate::wayland_objects::wl_surface::SurfaceRenderState>,
    allow_direct_scanout: bool,
    root_clip: Option<WindowClip>,
    root_clip_under_border: bool,
    alpha: u8,
    content_mapping: Option<crate::render::RectMapping>,
    output_scale: crate::state::FractionalScale,
    output_color: Option<&ImageDescription>,
    consume_for_output: bool,
    night_light: Option<[[f64; 3]; 3]>,
    anr_dim: bool,
) {
    let Drm { outputs, single_pixel_textures, renderer, .. } = drm;
    let output = outputs.get(&drm_crtc_id);
    let primary_allows_in_fence_fd = output.is_some_and(|output| {
        output.in_use.primary_plane().0.in_fence_fd.is_some() && output.allow_in_fence_fd
    });
    let has_overlay_color_pipelines = output.is_some_and(|output| {
        output
            .in_use
            .overlay_planes()
            .any(|plane| !plane.color_pipelines.pipelines.is_empty())
    });
    let render_scale = if output.is_some_and(|o| o.output_bounds() != o.crtc_bounds()) {
        crate::state::FractionalScale::TWO
    } else {
        output_scale
    };
    push_scene_items_from_snapshots_with(
        items,
        objects,
        output_bounds,
        snapshots,
        allow_direct_scanout,
        root_clip,
        root_clip_under_border,
        alpha,
        content_mapping,
        output_scale,
        render_scale,
        output_color,
        consume_for_output,
        night_light,
        anr_dim,
        primary_allows_in_fence_fd,
        |surface| output.and_then(|output| output.pipeline.last_surface_revision(surface)),
        |buffer, wl| {
            import_client_texture_parts(single_pixel_textures, renderer.as_mut(), buffer, wl)
        },
        |dmabuf| {
            output.is_some_and(|output| {
                primary_plane_supports_dmabuf(output.in_use.primary_plane().0, dmabuf)
            })
        },
        |transform| {
            output.is_some_and(|output| {
                output
                    .in_use
                    .primary_plane()
                    .0
                    .color_pipelines
                    .match_transform(transform)
                    .is_some()
            })
        },
        has_overlay_color_pipelines,
    );
}

/// Walk a single window's back-to-front surface snapshots in reverse (front-to-back) and mark
/// any surface whose bounds are completely covered by opaque surfaces stacked above it in the
/// same tree. Skipping these before `import_texture` avoids uploading invisible buffers (such as
/// Firefox's 27 MB GTK3 `wl_shm` parent surface sitting completely behind its opaque WebRender
/// DMABUF subsurface) and eliminates GPU overdraw.
fn occluded_snapshot_indices(
    snapshots: &[crate::wayland_objects::wl_surface::SurfaceRenderState],
    output_bounds: RectI,
    content_mapping: Option<crate::render::RectMapping>,
) -> Vec<bool> {
    let mut occluded = vec![false; snapshots.len()];
    if snapshots.len() <= 1 {
        return occluded;
    }
    let mut covering_opaque = DamageRegion::new();
    for (idx, surface_state) in snapshots.iter().enumerate().rev() {
        let Some(bounds) =
            RectI::new(surface_state.x, surface_state.y, surface_state.width, surface_state.height)
        else {
            continue;
        };
        if !bounds_visible_on_output(bounds, output_bounds, content_mapping) {
            continue;
        }
        let mut visible = DamageRegion::from_rect(bounds);
        if content_mapping.is_none() {
            visible.intersect_rect(output_bounds);
        }
        visible.subtract_region(&covering_opaque);
        if visible.is_empty() {
            occluded[idx] = true;
            continue;
        }
        if surface_state.alpha_multiplier == u32::MAX {
            let mut surface_opaque = if surface_state.buffer.content.format().has_alpha {
                surface_state.opaque_region.clone()
            } else {
                DamageRegion::from_rect(bounds)
            };
            surface_opaque.intersect_rect(bounds);
            if content_mapping.is_none() {
                surface_opaque.intersect_rect(output_bounds);
            }
            covering_opaque.add_region(&surface_opaque);
        }
    }
    occluded
}

fn push_scene_items_from_snapshots_with(
    items: &mut Vec<SceneItem>,
    objects: &mut crate::state::IndexMap<ObjectId, Box<dyn Object>>,
    output_bounds: RectI,
    snapshots: Vec<crate::wayland_objects::wl_surface::SurfaceRenderState>,
    allow_direct_scanout: bool,
    root_clip: Option<WindowClip>,
    root_clip_under_border: bool,
    alpha: u8,
    content_mapping: Option<crate::render::RectMapping>,
    output_scale: crate::state::FractionalScale,
    render_scale: crate::state::FractionalScale,
    output_color: Option<&ImageDescription>,
    consume_for_output: bool,
    night_light: Option<[[f64; 3]; 3]>,
    anr_dim: bool,
    primary_allows_in_fence_fd: bool,
    mut last_surface_revision: impl FnMut(SurfaceKey) -> Option<u64>,
    mut import_texture: impl FnMut(
        &crate::buffer_content::BufferContent,
        Option<&WlSurface>,
    ) -> Option<Rc<dyn Texture>>,
    mut supports_direct_scanout: impl FnMut(&crate::dmabuf::DmaBuf) -> bool,
    mut supports_primary_color_transform: impl FnMut(&ColorTransform) -> bool,
    has_overlay_color_pipelines: bool,
) {
    let occluded = occluded_snapshot_indices(&snapshots, output_bounds, content_mapping);
    for (idx, surface_state) in snapshots.into_iter().enumerate() {
        if occluded[idx] {
            continue;
        }
        let buffer = &surface_state.buffer.content;
        let Some(bounds) =
            RectI::new(surface_state.x, surface_state.y, surface_state.width, surface_state.height)
        else {
            continue;
        };
        if !bounds_visible_on_output(bounds, output_bounds, content_mapping) {
            continue;
        }
        let wl = surface_state
            .surface
            .and_then(|s| objects.try_ref_object::<WlSurface>(s.object_id()));
        let Some(texture) = import_texture(buffer, wl) else {
            log::warn!(
                "collect_render_items: no prepared texture for buffer={:?}",
                surface_state.buffer
            );
            continue;
        };
        let surface = surface_state
            .surface
            .expect("rendered surface snapshots carry their object id");
        let (damage, presentation_feedbacks) = if consume_for_output {
            let last_rev = last_surface_revision(surface);
            let mut damage = objects
                .try_ref_object::<WlSurface>(surface.object_id())
                .map(|wl| wl.damage_since_at_origin(last_rev, surface_state.x, surface_state.y))
                .unwrap_or_else(|| DamageRegion::from_rect(bounds));
            damage.intersect_rect(bounds);
            if content_mapping.is_none() {
                damage.intersect_rect(output_bounds);
            }
            let presentation_feedbacks = objects
                .try_ref_object_mut::<WlSurface>(surface.object_id())
                .map(|wl| wl.take_presentation_feedbacks())
                .unwrap_or_default();
            (damage, presentation_feedbacks)
        } else {
            let mut damage = DamageRegion::from_rect(bounds);
            if content_mapping.is_none() {
                damage.intersect_rect(output_bounds);
            }
            (damage, Vec::new())
        };
        let mut opaque_region = if buffer.format().has_alpha {
            surface_state.opaque_region.clone()
        } else {
            DamageRegion::from_rect(bounds)
        };
        opaque_region.intersect_rect(bounds);
        if content_mapping.is_none() {
            opaque_region.intersect_rect(output_bounds);
        }
        let tex_transform = buffer.base_tex_transform().mul(surface_state.tex_transform);
        let (buffer_width, buffer_height) = buffer.dimensions();
        let destination_matches_buffer =
            scaled_destination_size(bounds, output_bounds, output_scale)
                == Some((buffer_width, buffer_height));
        let sample_damage_padding = sample_damage_padding_for(
            surface_state.tex_transform,
            content_mapping.map_or(bounds, |m| m.map_rect(bounds)),
            output_bounds,
            buffer_width,
            buffer_height,
            render_scale,
        );
        let scanout_sync_ok =
            scanout_sync_is_supported(&surface_state.sync.acquire, primary_allows_in_fence_fd);
        let color_result = surface_output_color(
            &surface_state.color_description,
            output_color,
            surface_state.render_intent,
            night_light,
        );
        let color_result = if anr_dim {
            color_result.with_post_linear_matrix(
                output_color
                    .map_or(crate::color::TransferFunction::Gamma22, |o| o.transfer_function()),
                Some(crate::anr::ANR_DIM_DESAT_MATRIX),
            )
        } else {
            color_result
        };
        let color = color_result.transform().map(Rc::new);
        // A singular transform has to stay off scanout; a non-identity transform requires
        // a matching hardware plane color pipeline (otherwise it runs in the GPU shader).
        // YUV needs COLOR_ENCODING and COLOR_RANGE on the primary plane; keep it in the shader.
        let scanout_candidate = (color_result.is_identity()
            || color_result
                .transform()
                .as_ref()
                .is_some_and(&mut supports_primary_color_transform))
            && surface_state
                .representation
                .allows_direct_scanout(buffer.format().has_alpha)
            && !matches!(buffer.format().kind, FormatKind::Yuv { .. })
            && surface_allows_direct_scanout(root_clip, alpha, surface_state.alpha_multiplier)
            && allow_direct_scanout
            && buffer.dmabuf().is_some()
            && !buffer.y_inverted()
            && bounds == output_bounds
            && destination_matches_buffer
            && tex_transform == transform::Mat3::identity()
            && scanout_sync_ok;
        let scanout_buffer = if scanout_candidate
            && !buffer.format().has_alpha
            && buffer.dmabuf().is_some_and(&mut supports_direct_scanout)
        {
            Some(Rc::clone(buffer))
        } else {
            None
        };
        let overlay_buffer = if (color_result.is_identity()
            || (color_result.transform().is_some() && has_overlay_color_pipelines))
            && allow_direct_scanout
            && !buffer.format().has_alpha
            && surface_state
                .representation
                .allows_direct_scanout(buffer.format().has_alpha)
            && surface_allows_direct_scanout(root_clip, alpha, surface_state.alpha_multiplier)
            && !buffer.y_inverted()
            && tex_transform == transform::Mat3::identity()
            && buffer.dmabuf().is_some()
        {
            Some(Rc::clone(buffer))
        } else {
            None
        };
        let surface_key = surface;
        let (mask, opaque_region, opaque) = if surface_state.inherit_root_clip {
            if let Some(window_clip) = root_clip {
                let mask = match window_clip {
                    WindowClip::Frame(clip) if root_clip_under_border => {
                        SceneItemMask::RoundedClipUnderBorder { clip }
                    }
                    WindowClip::Frame(clip) => SceneItemMask::RoundedClip { clip },
                    WindowClip::Corners(clip) => SceneItemMask::CornerRoundedClip { clip },
                };
                (mask, DamageRegion::new(), false)
            } else {
                let opaque = !opaque_region.is_empty();
                (SceneItemMask::None, opaque_region, opaque)
            }
        } else {
            let opaque = !opaque_region.is_empty();
            (SceneItemMask::None, opaque_region, opaque)
        };
        let (opaque_region, opaque) = opacity_hides_opaque_region(
            opaque_region,
            opaque,
            alpha,
            surface_state.alpha_multiplier,
        );
        items.push(SceneItem {
            state: SceneItemState {
                key: SceneItemKey::Surface(surface_key),
                surface_key: Some(surface_key),
                content_key: SceneItemContentKey::Buffer(surface_state.buffer.object),
                bounds,
                tex_transform,
                alpha,
                alpha_multiplier: surface_state.alpha_multiplier,
                mask,
                color_description_id: surface_state.color_description.id(),
                render_intent: surface_state.render_intent,
                representation: surface_state.representation,
                anr_dim,
            },
            mask,
            texture,
            damage,
            sample_damage_padding,
            state_has_alpha: buffer.format().has_alpha
                || alpha < u8::MAX
                || surface_state.alpha_multiplier < u32::MAX,
            alpha,
            alpha_multiplier: surface_state.alpha_multiplier,
            opaque_region,
            opaque,
            sync: surface_state.sync,
            scanout_buffer,
            overlay_buffer,
            color,
            scanout_candidate,
            content_revision: surface_state.content_revision,
            presentation_feedbacks,
            release_token: surface_state.release_token,
        });
    }
}

fn push_root_surface_effect_elements(
    frame_elements: &mut Vec<RecordedFrameElement>,
    visual_state: Option<RootSurfaceVisualState>,
    phase: FramePhase,
) {
    let Some(visual_state) = visual_state else {
        return;
    };
    let inner_radius = visual_state
        .clip
        .map(|clip| clip.clip().corner_radius)
        .unwrap_or(0);
    let ring = crate::render::RoundedRing {
        outer: visual_state.frame_clip,
        inner: RootSurfaceClip::new(
            visual_state.content_rect,
            inner_radius,
            visual_state.frame_clip.rounding_power,
        ),
    };
    let shadow_clip = visual_state.shadow_clip();
    let dim_clip = visual_state.frame_clip;
    if phase == FramePhase::UnderWindow {
        if let Some(blur) = visual_state.effects.blur {
            frame_elements.push(RecordedFrameElement::Effect {
                phase: FramePhase::UnderWindow,
                element: EffectElement::WindowBlurBackdrop {
                    ring,
                    style: blur,
                    alpha: visual_state.effects.opacity_alpha,
                },
            });
        }
    }
    if phase == FramePhase::UnderWindow {
        if let Some(shadow) = visual_state.shadow {
            frame_elements.push(RecordedFrameElement::Effect {
                phase: FramePhase::UnderWindow,
                element: EffectElement::WindowShadow {
                    clip: shadow_clip,
                    style: shadow,
                    alpha: visual_state.shadow_alpha,
                },
            });
        }
    }
    if phase == FramePhase::OverWindow {
        if let Some(border) = visual_state.border {
            frame_elements.push(RecordedFrameElement::Effect {
                phase: FramePhase::OverWindow,
                element: EffectElement::WindowBorder {
                    ring,
                    gradient: border.gradient,
                    alpha: visual_state.border_alpha,
                },
            });
        }
    }
    if phase == FramePhase::Overlay && visual_state.effects.dim_alpha > 0 {
        frame_elements.push(RecordedFrameElement::Effect {
            phase: FramePhase::Overlay,
            element: EffectElement::DimOverlay {
                clip: dim_clip,
                alpha: visual_state.effects.dim_alpha,
            },
        });
    }
}

struct ClientBlur {
    region: BlurRegion,
    style: BlurVisualStyle,
    alpha: u8,
}

fn client_blur_alpha(opacity: u8, alpha_multiplier: u32) -> u8 {
    let factor = crate::render::effective_alpha(opacity, alpha_multiplier);
    (factor * 255.0).round().clamp(0.0, 255.0) as u8
}

fn client_blur_for_snapshots(
    state: &State,
    snapshots: &[crate::wayland_objects::wl_surface::SurfaceRenderState],
    visual_state: Option<RootSurfaceVisualState>,
) -> BTreeMap<SurfaceKey, ClientBlur> {
    let style = BlurVisualStyle {
        radius: state.config.effects.blur.radius,
        passes: state.config.effects.blur.passes,
    };
    let opacity = visual_state
        .map(|visual| visual.effects.opacity_alpha)
        .unwrap_or(u8::MAX);
    let mut blur = BTreeMap::new();
    for snapshot in snapshots {
        let Some(surface) = snapshot.surface else {
            continue;
        };
        let Some(region) = state.root_surface_blur_region(surface) else {
            continue;
        };
        blur.insert(
            surface,
            ClientBlur {
                region,
                style,
                alpha: client_blur_alpha(opacity, snapshot.alpha_multiplier),
            },
        );
    }
    blur
}

/// Record each root texture, with that root's client blur immediately before
/// it. Subsurfaces and other roles are absent from `client_blur`.
fn push_scene_items_with_client_blur(
    frame_elements: &mut Vec<RecordedFrameElement>,
    items: &[SceneItem],
    item_indices: std::ops::Range<usize>,
    client_blur: &BTreeMap<SurfaceKey, ClientBlur>,
    content_mapping: Option<crate::render::RectMapping>,
) {
    for item_index in item_indices {
        if let Some(surface) = items
            .get(item_index)
            .and_then(|item| item.state.surface_key)
        {
            if let Some(prepared) = client_blur.get(&surface) {
                let region = match content_mapping {
                    Some(mapping) => prepared.region.mapped(mapping),
                    None => Some(prepared.region.clone()),
                };
                if let Some(region) = region {
                    frame_elements.push(RecordedFrameElement::Effect {
                        phase: FramePhase::UnderWindow,
                        element: EffectElement::SurfaceBlurBackdrop {
                            region,
                            style: prepared.style,
                            alpha: prepared.alpha,
                        },
                    });
                }
            }
        }
        frame_elements
            .push(RecordedFrameElement::Texture { phase: FramePhase::Content, item_index });
    }
}

fn push_scene_item_frame_elements(
    frame_elements: &mut Vec<RecordedFrameElement>,
    item_indices: std::ops::Range<usize>,
) {
    frame_elements.extend(item_indices.map(|item_index| RecordedFrameElement::Texture {
        phase: FramePhase::Content,
        item_index,
    }));
}

/// Run `append`, then record every item it added as an overlay texture, in
/// order. Overlays (IME popups, the drag icon) are painted above windows and
/// layers and below the software cursor, which `incorporate_software_cursor`
/// adds later.
fn append_overlay_items(
    items: &mut Vec<SceneItem>,
    frame_elements: &mut Vec<RecordedFrameElement>,
    append: impl FnOnce(&mut Vec<SceneItem>),
) {
    let start = items.len();
    append(items);
    frame_elements.extend((start..items.len()).map(|item_index| RecordedFrameElement::Texture {
        phase: FramePhase::Overlay,
        item_index,
    }));
}

fn collect_cursor_surface_snapshots(
    state: &mut crate::state::State,
    seat: crate::seats::SeatId,
) -> Vec<crate::wayland_objects::wl_surface::SurfaceRenderState> {
    let (pointer_x, pointer_y) = state.seats[seat].pointer_position();
    let Some(CursorSourceRef::Surface { cursor, .. }) = state.seats[seat].visible_cursor_source()
    else {
        return Vec::new();
    };
    let Some(surface) = state
        .objects
        .try_ref_object::<WlSurface>(cursor.surface.object_id())
    else {
        return Vec::new();
    };
    let (root_x, root_y) = surface.root_position();
    let base_x = pointer_x.round() as i32 - cursor.hotspot_x - root_x;
    let base_y = pointer_y.round() as i32 - cursor.hotspot_y - root_y;
    let mut snapshots = Vec::new();
    collect_surface_snapshots(state, cursor.surface, base_x, base_y, true, &mut snapshots);
    snapshots
}

fn collect_software_cursor_items(
    state: &mut crate::state::State,
    seat: crate::seats::SeatId,
    drm_id: DrmId,
    drm_crtc_id: u32,
    output_bounds: RectI,
    frame_time_msec: u32,
    output_scale: crate::state::FractionalScale,
    output_color: &ImageDescription,
    night_light: Option<[[f64; 3]; 3]>,
) -> (Vec<SceneItem>, Option<u32>) {
    if let Some((item, next_frame_in_msec)) = collect_named_cursor_render_item(
        state,
        seat,
        drm_id,
        output_bounds,
        output_scale,
        frame_time_msec,
        output_color,
        night_light,
    ) {
        return (vec![item], next_frame_in_msec);
    }
    if !matches!(state.seats[seat].visible_cursor_source(), Some(CursorSourceRef::Surface { .. })) {
        return (Vec::new(), None);
    }
    let cursor_snapshots = collect_cursor_surface_snapshots(state, seat);
    let (objects, drm_map) = (&mut state.objects, &mut state.drm);
    let drm = drm_map.get_mut(drm_id);
    let mut items = Vec::new();
    push_scene_items_from_snapshots(
        &mut items,
        objects,
        drm,
        drm_crtc_id,
        output_bounds,
        cursor_snapshots,
        false,
        None,
        false,
        u8::MAX,
        None,
        output_scale,
        Some(output_color),
        true,
        night_light,
        false,
    );
    (items, None)
}

fn build_named_cursor_plane_request(
    pointer_position: (f64, f64),
    output_origin: (i32, i32),
    scale: crate::state::FractionalScale,
    image: CursorImage,
    next_frame_in_msec: Option<u32>,
) -> CursorPlaneRequest {
    let logical_hotspot_x = logical_from_pixels(scale, image.hotspot_x);
    let logical_hotspot_y = logical_from_pixels(scale, image.hotspot_y);
    let logical_width = logical_from_pixels(scale, image.width);
    let logical_height = logical_from_pixels(scale, image.height);
    let x = pointer_position.0.round() as i32 - logical_hotspot_x;
    let y = pointer_position.1.round() as i32 - logical_hotspot_y;
    let pixel_hotspot_x = image.hotspot_x;
    let pixel_hotspot_y = image.hotspot_y;
    CursorPlaneRequest {
        x,
        y,
        width: logical_width,
        height: logical_height,
        hotspot_x: logical_hotspot_x,
        hotspot_y: logical_hotspot_y,
        plane_x: scale.scale_coord(pointer_position.0 - f64::from(output_origin.0))
            - pixel_hotspot_x,
        plane_y: scale.scale_coord(pointer_position.1 - f64::from(output_origin.1))
            - pixel_hotspot_y,
        pixel_width: image.width,
        pixel_height: image.height,
        pixel_hotspot_x,
        pixel_hotspot_y,
        content_key: CursorPlaneContentKey::Named(image.content_key()),
        upload: CursorPlaneUploadSource::Named { image },
        next_frame_in_msec,
    }
}

fn build_surface_cursor_plane_request(
    state: &crate::state::State,
    seat: crate::seats::SeatId,
    cursor: &crate::cursor::CursorSurface,
    output_origin: (i32, i32),
    output_bounds: RectI,
    scale: crate::state::FractionalScale,
    output_color: &ImageDescription,
    night_light: Option<[[f64; 3]; 3]>,
) -> Option<CursorPlaneRequest> {
    let (pointer_x, pointer_y) = state.seats[seat].pointer_position();
    let surface = state
        .objects
        .try_ref_object::<WlSurface>(cursor.surface.object_id())?;
    if !matches!(surface.current_stack(), [StackEntry::Parent]) {
        return None;
    }
    let (root_x, root_y) = surface.root_position();
    let base_x = pointer_x.round() as i32 - cursor.hotspot_x - root_x;
    let base_y = pointer_y.round() as i32 - cursor.hotspot_y - root_y;
    let render_state = surface.render_state_at(base_x, base_y)?;
    if render_state.alpha_multiplier < u32::MAX {
        return None;
    }
    if !surface_output_color(
        &render_state.color_description,
        Some(output_color),
        render_state.render_intent,
        night_light,
    )
    .is_identity()
    {
        return None;
    }
    if render_state.tex_transform != transform::Mat3::identity() {
        return None;
    }
    let content_revision = surface.content_revision();
    let Some(buffer) = render_state.buffer.content.shm_cursor_argb8888() else {
        return None;
    };
    let bounds =
        RectI::new(render_state.x, render_state.y, render_state.width, render_state.height)?;
    let (pixel_width, pixel_height) = scaled_destination_size(bounds, output_bounds, scale)?;
    let extra_x = render_state.x - (pointer_x.round() as i32 - cursor.hotspot_x);
    let extra_y = render_state.y - (pointer_y.round() as i32 - cursor.hotspot_y);
    let pixel_hotspot_x = scale
        .scale_length(cursor.hotspot_x)
        .saturating_sub(scale.scale_edge(extra_x));
    let pixel_hotspot_y = scale
        .scale_length(cursor.hotspot_y)
        .saturating_sub(scale.scale_edge(extra_y));
    Some(CursorPlaneRequest {
        x: render_state.x,
        y: render_state.y,
        width: render_state.width,
        height: render_state.height,
        hotspot_x: cursor.hotspot_x,
        hotspot_y: cursor.hotspot_y,
        plane_x: scale.scale_coord(pointer_x - f64::from(output_origin.0)) - pixel_hotspot_x,
        plane_y: scale.scale_coord(pointer_y - f64::from(output_origin.1)) - pixel_hotspot_y,
        pixel_width,
        pixel_height,
        pixel_hotspot_x,
        pixel_hotspot_y,
        content_key: CursorPlaneContentKey::Surface(CursorSurfaceContentKey {
            surface: cursor.surface,
            buffer: render_state.buffer.object,
            content_revision,
            width: pixel_width,
            height: pixel_height,
            scale_v120: scale.as_v120(),
        }),
        upload: CursorPlaneUploadSource::SurfaceShm { buffer },
        next_frame_in_msec: None,
    })
}

fn build_cursor_plane_request(
    state: &mut crate::state::State,
    seat: crate::seats::SeatId,
    output_id: OutputId,
    frame_time_msec: u32,
) -> Option<CursorPlaneRequest> {
    let night_light = output_shader_night_light_matrix(state, output_id);
    let (scale, output_origin, output_bounds, output_color) = {
        let output = state.outputs.try_get(output_id)?;
        (
            output.scale,
            (output.x, output.y),
            output.logical_bounds()?,
            Rc::clone(&output.color_description),
        )
    };
    let named = matches!(
        state.seats[seat].visible_cursor_source_at(frame_time_msec),
        Some(CursorSourceRef::Named { .. })
    );
    if named {
        if !srgb_output_color(state, &output_color, night_light).is_identity() {
            return None;
        }
        let pixels = cursor_theme_pixels(state.seats[seat].theme_cursor_size(), scale);
        let (image, next_frame_in_msec) =
            state.seats[seat].named_cursor_frame_at(pixels, frame_time_msec)?;
        return Some(build_named_cursor_plane_request(
            state.seats[seat].pointer_position(),
            output_origin,
            scale,
            image,
            next_frame_in_msec,
        ));
    }
    let cursor = match state.seats[seat].visible_cursor_source_at(frame_time_msec)? {
        CursorSourceRef::Surface { cursor } => cursor.clone(),
        CursorSourceRef::Named { .. } => return None,
    };
    build_surface_cursor_plane_request(
        state,
        seat,
        &cursor,
        output_origin,
        output_bounds,
        scale,
        &output_color,
        night_light,
    )
}

/// Pixel size of the theme cursor on an output: `ceil(theme_size · scale)`, at least 1.
pub(crate) fn cursor_theme_pixels(theme_size: u32, scale: crate::state::FractionalScale) -> u32 {
    let logical = i64::from(theme_size.min(i32::MAX as u32));
    let denominator = i64::from(crate::state::FractionalScale::DENOMINATOR);
    let scaled = logical.saturating_mul(i64::from(scale.as_v120()));
    let pixels = scaled.saturating_add(denominator - 1) / denominator;
    u32::try_from(pixels.max(1)).unwrap_or(u32::MAX)
}

/// Logical length of a cursor pixel count. A positive count stays at least one logical pixel.
pub(crate) fn logical_from_pixels(scale: crate::state::FractionalScale, pixels: i32) -> i32 {
    let magnitude = i32::try_from(pixels.unsigned_abs()).unwrap_or(i32::MAX);
    let logical = scale.logical_length(magnitude);
    if pixels < 0 {
        -logical
    } else {
        logical
    }
}

struct ClosingRootPeek {
    render: SurfaceRenderState,
    stack: Vec<StackEntry>,
    role: Role,
    xdg_surface: Option<Resolved<XdgSurfaceId>>,
    has_buffer: bool,
    active_output: Option<OutputId>,
}

impl ClosingRootPeek {
    fn from_surface(surface: &WlSurface) -> Option<Self> {
        Some(Self {
            render: surface.render_state_at(0, 0)?,
            stack: surface.current_stack().to_vec(),
            role: surface.role(),
            xdg_surface: surface.xdg_surface(),
            has_buffer: surface.has_committed_buffer(),
            active_output: surface.active_output_id(),
        })
    }
}

pub(crate) struct PlannedClosingSurface {
    pub buffer: crate::buffer_content::AttachedBuffer,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub tex_transform: transform::Mat3,
    pub sync: crate::sync::SurfaceSyncState,
    pub inherit_root_clip: bool,
    pub alpha_multiplier: u32,
    pub color_description: Rc<ImageDescription>,
    pub render_intent: RenderIntent,
    pub representation: crate::color::ColorRepresentation,
}

pub(crate) struct PlannedClosingEffect {
    pub phase: FramePhase,
    pub element: EffectElement,
}

// Window-local frozen image of one closing toplevel. This is the only close-animation source:
// geometry and effects are copied before teardown, the pump fades the texture, and dropping the
// realized snapshot releases it. Unsupported capture returns no plan. This is not an output
// capture, a debug view of the CRTC, or a `zwlr_screencopy` source. Output-sized capture must use
// `collect_output_render_plan` so both live workspace participants and the same frame-plan
// participation are visible.
pub(crate) struct ClosingCapturePlan {
    pub source: Resolved<WlSurfaceId>,
    pub drm_id: DrmId,
    pub output_id: OutputId,
    pub crtc_id: u32,
    pub bounds: RectI,
    pub frame_rect: RectI,
    pub output_origin: (i32, i32),
    pub presentation_transform: OutputPresentationTransform,
    pub surfaces: Vec<PlannedClosingSurface>,
    pub effects: Vec<PlannedClosingEffect>,
    pub blur: Option<FrozenClosingBlur>,
    pub content_alpha: u8,
    pub root_clip: Option<WindowClip>,
    pub root_clip_under_border: bool,
}

impl ClosingCapturePlan {
    /// Physical capture rect in output-local physical pixels, matching live `scale_scene_items`
    /// edge-based fractional rounding so the captured texture never mismatches by 1px.
    fn capture_pixel_bounds(&self, scale: crate::state::FractionalScale) -> Option<RectI> {
        self.bounds
            .translate(self.output_origin.0.saturating_neg(), self.output_origin.1.saturating_neg())
            .scaled(scale)
            .filter(|rect| !rect.is_empty())
    }
}

pub(crate) fn begin_managed_toplevel_close_id(
    state: &mut State,
    window: crate::window::WindowId,
    surface_id: Resolved<WlSurfaceId>,
    decoration_mode: Option<
        crate::wayland_objects::xdg_surface::xdg_toplevel::ToplevelDecorationMode,
    >,
    dispatcher: &mut Dispatcher,
) {
    let Some(surface) = surface_id.try_ref(state) else {
        return;
    };
    let Some(peek) = ClosingRootPeek::from_surface(&surface) else {
        return;
    };
    if !closing_snapshot_eligible(state, window, surface_id, &peek) {
        return;
    }
    state.refresh_root_geometry_for_closing(surface_id, &surface, decoration_mode);
    let peek = ClosingRootPeek::from_surface(&surface);
    let Some(peek) = peek else {
        return;
    };
    begin_closing_from_peek(state, window, surface_id, peek, dispatcher);
}

fn closing_snapshot_eligible(
    state: &State,
    window: crate::window::WindowId,
    surface_id: Resolved<WlSurfaceId>,
    peek: &ClosingRootPeek,
) -> bool {
    if state
        .closing_snapshots
        .iter()
        .any(|snapshot| snapshot.source() == surface_id)
    {
        return false;
    }
    if !state.session_active
        || state.session_lock.blank().is_some()
        || state.config.animations.fade_out().duration().is_zero()
    {
        return false;
    }
    if state.window_root_surface(window) != Some(surface_id) {
        return false;
    }
    let Some(managed) = state.managed_window_state(window) else {
        return false;
    };
    if !managed.mapped || !peek.has_buffer || peek.role != Role::XdgSurface {
        return false;
    }
    if !crate::scene::visibility::workspace_root_visible_for_closing(
        state,
        managed.workspace_id,
        surface_id,
    ) {
        return false;
    }
    peek.xdg_surface.is_some()
}

fn begin_closing_from_peek(
    state: &mut State,
    window: crate::window::WindowId,
    surface_id: Resolved<WlSurfaceId>,
    peek: ClosingRootPeek,
    dispatcher: &mut Dispatcher,
) {
    if !closing_snapshot_eligible(state, window, surface_id, &peek) {
        return;
    }
    let Some(plan) = plan_closing_from_peek(state, surface_id, &peek) else {
        return;
    };
    let Some(snapshot) = realize_closing_capture(state, window, plan) else {
        return;
    };
    state.closing_snapshots.push(snapshot);
    kick_visual_animation_pump(dispatcher);
}

pub(crate) fn plan_closing_capture(
    state: &State,
    surface_id: Resolved<WlSurfaceId>,
) -> Option<ClosingCapturePlan> {
    let peek = {
        let surface = surface_id.try_ref(state)?;
        ClosingRootPeek::from_surface(surface)?
    };
    plan_closing_from_peek(state, surface_id, &peek)
}

fn plan_closing_from_peek(
    state: &State,
    surface_id: Resolved<WlSurfaceId>,
    peek: &ClosingRootPeek,
) -> Option<ClosingCapturePlan> {
    let mut renders = Vec::new();
    collect_peeked_root(state, peek, &mut renders);
    if renders.is_empty() {
        return None;
    }
    let mapping = state.window_render_mapping(surface_id);
    let mut visual = state.root_surface_visual_state(surface_id);
    if let (Some(visual), Some(frame)) = (visual.as_mut(), mapping.frame) {
        crate::render::place_visual_frame(visual, frame.logical, frame.visual);
    }
    if let Some(content) = mapping.content {
        renders.retain_mut(|render| {
            let Some(rect) = RectI::new(render.x, render.y, render.width, render.height) else {
                return false;
            };
            let mapped = content.map_rect(rect);
            if mapped.width <= 0 || mapped.height <= 0 {
                return false;
            }
            render.x = mapped.x;
            render.y = mapped.y;
            render.width = mapped.width;
            render.height = mapped.height;
            true
        });
        if renders.is_empty() {
            return None;
        }
    }
    let mut rects = Vec::new();
    if let Some(influence) = visual.as_ref().map(|visual| visual.influence_bounds()) {
        rects.push(influence);
    }
    for render in &renders {
        rects.push(RectI::new(render.x, render.y, render.width, render.height)?);
    }
    let bounds = union_rects(rects)?;
    if bounds.is_empty() {
        return None;
    }
    let frame_rect = visual
        .map(|v| v.frame_clip.outer_rect)
        .filter(|r| !r.is_empty())
        .or_else(|| mapping.frame.map(|f| f.visual).filter(|r| !r.is_empty()))
        .unwrap_or(bounds);
    let outputs = state.outputs_intersecting_rect(bounds);
    if outputs.is_empty() {
        return None;
    }
    let mut drm_ids = Vec::new();
    for output_id in &outputs {
        let backend = state.backend_for_output(*output_id)?;
        if !drm_ids.contains(&backend.drm_id) {
            drm_ids.push(backend.drm_id);
        }
    }
    if drm_ids.len() != 1 {
        return None;
    }
    let drm_id = drm_ids[0];
    let preferred = peek
        .active_output
        .filter(|output_id| outputs.contains(output_id));
    let output_id = state.primary_output_for_rect(bounds, preferred)?;
    let backend = state.backend_for_output(output_id)?;
    if backend.drm_id != drm_id {
        return None;
    }
    let crtc_id = state.output_crtc_id(output_id)?;
    let presentation_transform = state
        .drm
        .try_get(drm_id)
        .and_then(|drm| drm.output(crtc_id))
        .map(|output| output.presentation_transform)
        .unwrap_or(OutputPresentationTransform::FlipY);
    let (blur, mut effects) = split_closing_effects(visual);
    let content_alpha = visual
        .map(|visual| visual.effects.opacity_alpha)
        .unwrap_or(u8::MAX);
    if content_alpha == 0
        && blur.as_ref().is_none_or(|b| b.alpha == 0)
        && effects
            .iter()
            .all(|e| effect_element_alpha(&e.element) == 0)
    {
        return None;
    }
    let dx = bounds.x.saturating_neg();
    let dy = bounds.y.saturating_neg();
    for effect in &mut effects {
        translate_effect_element(&mut effect.element, dx, dy);
    }
    let root_clip = visual.and_then(|visual| visual.clip);
    let root_clip_under_border = visual.is_some_and(|visual| visual.border_covers_clip_edge());
    let output_origin = state
        .output_bounds(output_id)
        .map(|b| (b.x, b.y))
        .unwrap_or((bounds.x, bounds.y));
    let surfaces = renders
        .into_iter()
        .map(|render| PlannedClosingSurface {
            buffer: render.buffer,
            x: render.x.saturating_add(dx),
            y: render.y.saturating_add(dy),
            width: render.width,
            height: render.height,
            tex_transform: render.tex_transform,
            sync: render.sync,
            inherit_root_clip: render.inherit_root_clip,
            alpha_multiplier: render.alpha_multiplier,
            color_description: render.color_description,
            render_intent: render.render_intent,
            representation: render.representation,
        })
        .collect();
    Some(ClosingCapturePlan {
        source: surface_id,
        drm_id,
        output_id,
        crtc_id,
        bounds,
        frame_rect,
        output_origin,
        presentation_transform,
        surfaces,
        effects,
        blur,
        content_alpha,
        root_clip,
        root_clip_under_border,
    })
}

fn effect_element_alpha(element: &EffectElement) -> u8 {
    match *element {
        EffectElement::WindowBorder { alpha, .. }
        | EffectElement::WindowShadow { alpha, .. }
        | EffectElement::WindowBlurBackdrop { alpha, .. }
        | EffectElement::SurfaceBlurBackdrop { alpha, .. }
        | EffectElement::DimOverlay { alpha, .. } => alpha,
    }
}

fn collect_peeked_root(state: &State, peek: &ClosingRootPeek, out: &mut Vec<SurfaceRenderState>) {
    let render = &peek.render;
    for entry in &peek.stack {
        match *entry {
            StackEntry::Child(child) => {
                let offset = child
                    .try_ref(state)
                    .map(|surface| surface.current_subsurface_position())
                    .unwrap_or((0, 0));
                peek_surface_tree(
                    state,
                    child,
                    render.x.saturating_add(offset.0),
                    render.y.saturating_add(offset.1),
                    true,
                    out,
                    1,
                );
            }
            StackEntry::Parent => out.push(render.clone()),
        }
    }
    let Some(xdg_surface) = peek.xdg_surface else {
        return;
    };
    for popup in popup_surfaces_for_xdg(state, xdg_surface) {
        let Some(origin) = popup_origin_from_parent(state, popup, (render.x, render.y)) else {
            continue;
        };
        peek_surface_tree(state, popup, origin.0, origin.1, false, out, 1);
    }
}

fn peek_surface_tree(
    state: &State,
    surface: Resolved<WlSurfaceId>,
    base_x: i32,
    base_y: i32,
    inherit_root_clip: bool,
    out: &mut Vec<SurfaceRenderState>,
    depth: usize,
) {
    if depth > crate::wayland_objects::wl_surface::MAX_SURFACE_TREE_DEPTH {
        log::warn!(
            "truncating surface tree traversal past depth {}",
            crate::wayland_objects::wl_surface::MAX_SURFACE_TREE_DEPTH
        );
        return;
    }
    let Some((render, stack, xdg_surface)) = (|| {
        let wl_surface = surface.try_ref(state)?;
        let mut render = wl_surface.render_state_at(base_x, base_y)?;
        render.inherit_root_clip = inherit_root_clip;
        Some((render, wl_surface.current_stack().to_vec(), wl_surface.xdg_surface()))
    })() else {
        return;
    };
    for entry in stack {
        match entry {
            StackEntry::Child(child) => {
                let offset = child
                    .try_ref(state)
                    .map(|surface| surface.current_subsurface_position())
                    .unwrap_or((0, 0));
                peek_surface_tree(
                    state,
                    child,
                    render.x.saturating_add(offset.0),
                    render.y.saturating_add(offset.1),
                    inherit_root_clip,
                    out,
                    depth + 1,
                );
            }
            StackEntry::Parent => out.push(render.clone()),
        }
    }
    let Some(xdg_surface) = xdg_surface else {
        return;
    };
    for popup in popup_surfaces_for_xdg(state, xdg_surface) {
        let Some(origin) = popup_origin_from_parent(state, popup, (render.x, render.y)) else {
            continue;
        };
        peek_surface_tree(state, popup, origin.0, origin.1, false, out, depth + 1);
    }
}

fn popup_surfaces_for_xdg(
    state: &State,
    xdg_surface: Resolved<XdgSurfaceId>,
) -> Vec<Resolved<WlSurfaceId>> {
    let Some(xdg_surface) = xdg_surface.try_ref(state) else {
        return Vec::new();
    };
    xdg_surface
        .popup_children()
        .iter()
        .copied()
        .filter_map(|popup_id: Resolved<XdgPopupId>| {
            let popup = popup_id.try_ref(state)?;
            let popup_xdg = popup.xdg_surface().try_ref(state)?;
            Some(popup_xdg.wl_surface())
        })
        .collect()
}

fn popup_origin_from_parent(
    state: &State,
    popup: Resolved<WlSurfaceId>,
    parent_origin: (i32, i32),
) -> Option<(i32, i32)> {
    let wl_surface = popup.try_ref(state)?;
    let xdg_surface = wl_surface.xdg_surface()?.try_ref(state)?;
    let popup_role = xdg_surface.popup_role()?.try_ref(state)?;
    let local_window_geometry = xdg_surface.window_geometry_rect_for_surface(popup, state);
    let geometry = popup_role.current_geometry();
    Some((
        parent_origin.0 + geometry.x - local_window_geometry.x,
        parent_origin.1 + geometry.y - local_window_geometry.y,
    ))
}

fn split_closing_effects(
    visual: Option<crate::render::RootSurfaceVisualState>,
) -> (Option<FrozenClosingBlur>, Vec<PlannedClosingEffect>) {
    let Some(visual) = visual else {
        return (None, Vec::new());
    };
    let mut recorded = Vec::new();
    push_root_surface_effect_elements(&mut recorded, Some(visual), FramePhase::UnderWindow);
    push_root_surface_effect_elements(&mut recorded, Some(visual), FramePhase::OverWindow);
    push_root_surface_effect_elements(&mut recorded, Some(visual), FramePhase::Overlay);
    let mut blur = None;
    let mut effects = Vec::new();
    for element in recorded {
        let RecordedFrameElement::Effect { phase, element } = element else {
            continue;
        };
        if let EffectElement::WindowBlurBackdrop { ring, style, alpha } = element {
            blur = Some(FrozenClosingBlur { ring, style, alpha });
            continue;
        }
        // A closing window keeps its decoration blur. Client-requested blur
        // samples the live backdrop, which this snapshot does not have.
        if matches!(element, EffectElement::SurfaceBlurBackdrop { .. }) {
            continue;
        }
        effects.push(PlannedClosingEffect { phase, element });
    }
    (blur, effects)
}

fn bounds_visible_on_output(
    bounds: RectI,
    output_bounds: RectI,
    content_mapping: Option<crate::render::RectMapping>,
) -> bool {
    let visible = match content_mapping {
        Some(mapping) => mapping.map_rect(bounds),
        None => bounds,
    };
    visible.intersects(output_bounds)
}

fn union_rects(rects: Vec<RectI>) -> Option<RectI> {
    let mut rects = rects.into_iter();
    let mut acc = rects.next()?;
    for rect in rects {
        acc = RectI::from_extents(
            acc.x.min(rect.x),
            acc.y.min(rect.y),
            acc.x2().max(rect.x2()),
            acc.y2().max(rect.y2()),
        )?;
    }
    Some(acc)
}

fn realize_closing_capture(
    state: &mut State,
    window: crate::window::WindowId,
    plan: ClosingCapturePlan,
) -> Option<RetainedClosingSnapshot> {
    let color_description = state.color_manager.srgb_gamma22();
    let texture = realize_closing_texture(state, &plan).or_else(|| {
        #[cfg(test)]
        if state.realize_closing_snapshots_in_tests {
            return Some(crate::render::inert_texture());
        }
        #[cfg(not(test))]
        {
            return None;
        }
        #[cfg(test)]
        None
    })?;
    let id = state.next_closing_snapshot_id;
    state.next_closing_snapshot_id = state.next_closing_snapshot_id.saturating_add(1);
    let workspace_id = state
        .managed_window_state(window)
        .map(|managed| managed.workspace_id);
    Some(RetainedClosingSnapshot::new(
        id,
        plan.source,
        window,
        workspace_id,
        plan.bounds,
        plan.frame_rect,
        plan.blur,
        plan.drm_id,
        texture,
        color_description,
    ))
}

fn realize_closing_texture(
    state: &mut State,
    plan: &ClosingCapturePlan,
) -> Option<Rc<dyn Texture>> {
    let srgb_gamma22 = state.color_manager.srgb_gamma22();
    let scale = state
        .outputs
        .try_get(plan.output_id)
        .map(|output| output.scale)
        .unwrap_or(crate::state::FractionalScale::ONE);
    let phys_capture = plan.capture_pixel_bounds(scale)?;
    let (width, height) = (phys_capture.width, phys_capture.height);
    let drm = state.drm.try_get_mut(plan.drm_id)?;
    drm.bind_context();
    let mut uploaded = Vec::new();
    for surface in &plan.surfaces {
        let buffer = &surface.buffer.content;
        let _ = drm.renderer.wait_acquire(&surface.sync.acquire);
        let texture = import_client_texture(drm, buffer)?;
        let tex_transform = buffer.base_tex_transform().mul(surface.tex_transform);
        uploaded.push((texture, tex_transform));
    }
    let elements = closing_capture_elements(plan, &uploaded, scale, &srgb_gamma22);
    let (reference_width, reference_height) = {
        let buffer = drm.output(plan.crtc_id)?.render_buffer();
        (buffer.width, buffer.height)
    };
    drm.renderer
        .capture_transparent(
            &elements,
            width,
            height,
            (reference_width, reference_height),
            plan.presentation_transform,
        )
        .ok()
}

fn closing_capture_elements(
    plan: &ClosingCapturePlan,
    uploaded: &[(Rc<dyn Texture>, transform::Mat3)],
    scale: crate::state::FractionalScale,
    srgb_gamma22: &ImageDescription,
) -> Vec<FrameElement> {
    let Some(phys_capture) = plan.capture_pixel_bounds(scale) else {
        return Vec::new();
    };
    let local_offset_x = plan.bounds.x.saturating_sub(plan.output_origin.0);
    let local_offset_y = plan.bounds.y.saturating_sub(plan.output_origin.1);
    let mut elements = Vec::new();
    let push_effect = |elements: &mut Vec<FrameElement>, effect: &PlannedClosingEffect| {
        let mut element = effect.element.clone();
        translate_effect_element(&mut element, local_offset_x, local_offset_y);
        scale_effect_element(&mut element, scale);
        translate_effect_element(
            &mut element,
            phys_capture.x.saturating_neg(),
            phys_capture.y.saturating_neg(),
        );
        elements.push(FrameElement::Effect { phase: effect.phase, element });
    };
    for effect in &plan.effects {
        if effect.phase == FramePhase::UnderWindow {
            push_effect(&mut elements, effect);
        }
    }
    for (surface, (texture, tex_transform)) in plan.surfaces.iter().zip(uploaded.iter()) {
        let Some(logical) = RectI::new(surface.x, surface.y, surface.width, surface.height) else {
            continue;
        };
        let output_local = logical.translate(local_offset_x, local_offset_y);
        let Some(scaled) = output_local.scaled(scale) else {
            continue;
        };
        let bounds =
            scaled.translate(phys_capture.x.saturating_neg(), phys_capture.y.saturating_neg());
        let mask = if surface.inherit_root_clip {
            plan.root_clip
                .and_then(|window_clip| {
                    let scaled_clip = RootSurfaceClip::new(
                        window_clip.clip().outer_rect.translate(
                            plan.output_origin.0.saturating_neg(),
                            plan.output_origin.1.saturating_neg(),
                        ),
                        window_clip.clip().corner_radius,
                        window_clip.clip().rounding_power,
                    )
                    .scaled(scale)?;
                    let clip = RootSurfaceClip::new(
                        scaled_clip.outer_rect.translate(
                            phys_capture.x.saturating_neg(),
                            phys_capture.y.saturating_neg(),
                        ),
                        scaled_clip.corner_radius,
                        scaled_clip.rounding_power,
                    );
                    Some(match window_clip {
                        WindowClip::Frame(_) if plan.root_clip_under_border => {
                            TextureMask::RoundedClipUnderBorder {
                                clip: localize_clip(clip, bounds),
                            }
                        }
                        WindowClip::Frame(_) => {
                            TextureMask::RoundedClip { clip: localize_clip(clip, bounds) }
                        }
                        WindowClip::Corners(_) => {
                            TextureMask::CornerRoundedClip { clip: localize_clip(clip, bounds) }
                        }
                    })
                })
                .unwrap_or(TextureMask::None)
        } else {
            TextureMask::None
        };
        let color = surface_output_color(
            &surface.color_description,
            Some(srgb_gamma22),
            surface.render_intent,
            None,
        )
        .transform()
        .map(Rc::new);
        let alpha_mode = if texture.samples_as_opaque() {
            0
        } else {
            surface.representation.shader_alpha_mode()
        };
        let yuv = (texture.yuv_mode() != 0).then(|| {
            surface
                .representation
                .yuv_conversion(texture.yuv_mode() == 2)
        });
        elements.push(FrameElement::Texture {
            phase: FramePhase::Content,
            element: TextureElement {
                source: TextureSource::Texture,
                texture: Rc::clone(texture),
                x: bounds.x,
                y: bounds.y,
                width: bounds.width,
                height: bounds.height,
                tex_transform: *tex_transform,
                damage: DamageRegion::from_rect(bounds),
                blend: true,
                alpha: plan.content_alpha,
                alpha_multiplier: surface.alpha_multiplier,
                color,
                alpha_mode,
                yuv,
                mask,
                explicit_sync: !surface.sync.acquire.is_none(),
            },
        });
    }
    for effect in &plan.effects {
        if effect.phase != FramePhase::UnderWindow {
            push_effect(&mut elements, effect);
        }
    }
    elements
}

fn closing_snapshots_precede_tier(tier: CompositionTier) -> bool {
    matches!(tier, CompositionTier::Top | CompositionTier::Overlay)
}

fn scale_u8(value: u8, factor: u8) -> u8 {
    u8::try_from((u16::from(value) * u16::from(factor)) / 255u16).unwrap_or(0)
}

fn append_closing_snapshots(
    state: &State,
    drm_id: DrmId,
    output_bounds: RectI,
    output_color: &ImageDescription,
    workspace_id: Option<WorkspaceId>,
    motion: WorkspaceMotion,
    night_light: Option<[[f64; 3]; 3]>,
    items: &mut Vec<SceneItem>,
    frame_elements: &mut Vec<RecordedFrameElement>,
) {
    for snapshot in &state.closing_snapshots {
        if snapshot.drm_id() != drm_id || snapshot.workspace_id() != workspace_id {
            continue;
        }
        if let Some(ws) = workspace_id {
            if !crate::scene::visibility::fullscreen_allows_root(state, ws, snapshot.source()) {
                continue;
            }
        }
        let alpha = scale_u8(snapshot.alpha(), motion.alpha);
        let bounds = snapshot.visual_bounds().translate(motion.translation_x, 0);
        if alpha == 0 || bounds.is_empty() || !bounds.intersects(output_bounds) {
            continue;
        }
        if let Some(blur) = snapshot.blur() {
            let ring = posed_blur_ring(
                snapshot.bounds(),
                snapshot.visual_bounds(),
                blur.ring,
                motion.translation_x,
            );
            frame_elements.push(RecordedFrameElement::Effect {
                phase: FramePhase::UnderWindow,
                element: EffectElement::WindowBlurBackdrop {
                    ring,
                    style: blur.style,
                    alpha: scale_u8(blur.alpha, alpha),
                },
            });
        }
        let color = surface_output_color(
            snapshot.color_description(),
            Some(output_color),
            RenderIntent::Perceptual,
            night_light,
        )
        .transform()
        .map(Rc::new);
        let item_index = items.len();
        items.push(SceneItem {
            state: SceneItemState {
                key: SceneItemKey::ClosingSnapshot(snapshot.id()),
                surface_key: None,
                content_key: SceneItemContentKey::ClosingSnapshot { id: snapshot.id(), alpha },
                bounds,
                tex_transform: transform::Mat3::identity(),
                alpha,
                alpha_multiplier: u32::MAX,
                mask: SceneItemMask::None,
                color_description_id: snapshot.color_description().id(),
                render_intent: crate::color::RenderIntent::Perceptual,
                representation: crate::color::ColorRepresentation::default(),
                anr_dim: false,
            },
            mask: SceneItemMask::None,
            texture: snapshot.texture(),
            damage: DamageRegion::from_rect(bounds),
            sample_damage_padding: 0,
            state_has_alpha: true,
            alpha,
            alpha_multiplier: u32::MAX,
            opaque_region: DamageRegion::new(),
            opaque: false,
            sync: crate::sync::SurfaceSyncState::default(),
            scanout_buffer: None,
            overlay_buffer: None,
            color,
            scanout_candidate: false,
            content_revision: 0,
            presentation_feedbacks: Vec::new(),
            release_token: None,
        });
        frame_elements
            .push(RecordedFrameElement::Texture { phase: FramePhase::Content, item_index });
    }
}

fn posed_blur_ring(
    captured: RectI,
    visual: RectI,
    ring: RoundedRing,
    translation_x: i32,
) -> RoundedRing {
    RoundedRing {
        outer: posed_clip(captured, visual, ring.outer, translation_x),
        inner: posed_clip(captured, visual, ring.inner, translation_x),
    }
}

fn posed_clip(
    captured: RectI,
    visual: RectI,
    clip: RootSurfaceClip,
    translation_x: i32,
) -> RootSurfaceClip {
    let mapped = crate::render::map_layout_rect(captured, visual, clip.outer_rect)
        .translate(translation_x, 0);
    RootSurfaceClip::new(mapped, clip.corner_radius, clip.rounding_power)
}

fn collect_render_items_for_output_view(
    state: &mut crate::state::State,
    drm_id: DrmId,
    drm_crtc_id: u32,
    output_id: OutputId,
    output_bounds: RectI,
    frame_time_msec: u32,
    view: &OutputCompositionView,
) -> (
    Vec<SceneItem>,
    Vec<SceneItem>,
    Vec<RecordedFrameElement>,
    Option<CursorPlaneCandidate>,
    Option<u32>,
) {
    let mut items = Vec::new();
    let mut frame_elements = Vec::new();
    let mut cursor_animation_delay_msec = None;
    let mut content_entries = Vec::new();
    let mut rendered_content = false;
    let output_scale = output_fractional_scale(state, output_id);
    let output_color = output_color_description(state, output_id);
    let night_light = output_shader_night_light_matrix(state, output_id);
    for entry in &view.entries {
        if entry.tier == CompositionTier::Content && !rendered_content {
            content_entries.push(entry);
            continue;
        }
        if !rendered_content
            && (closing_snapshots_precede_tier(entry.tier) || !content_entries.is_empty())
        {
            render_workspace_content(
                state,
                drm_id,
                drm_crtc_id,
                output_id,
                output_bounds,
                &output_color,
                &content_entries,
                &mut items,
                &mut frame_elements,
            );
            rendered_content = true;
            content_entries.clear();
        }
        render_composed_entry(
            state,
            drm_id,
            drm_crtc_id,
            output_bounds,
            entry,
            WorkspaceMotion::IDENTITY,
            output_scale,
            &output_color,
            night_light,
            &mut items,
            &mut frame_elements,
        );
    }
    if !rendered_content {
        render_workspace_content(
            state,
            drm_id,
            drm_crtc_id,
            output_id,
            output_bounds,
            &output_color,
            &content_entries,
            &mut items,
            &mut frame_elements,
        );
    }
    collect_overlay_render_items(
        state,
        drm_id,
        drm_crtc_id,
        output_id,
        output_bounds,
        &mut items,
        &mut frame_elements,
    );
    let secondary_cursor_delay_msec = append_secondary_seat_cursors(
        state,
        drm_id,
        drm_crtc_id,
        output_bounds,
        frame_time_msec,
        output_scale,
        &output_color,
        night_light,
        &mut items,
        &mut frame_elements,
    );

    // seat0 draws its cursor only while it has a pointer (see `seat0_draws_cursor`).
    let seat0_cursor = seat0_draws_cursor(state);
    let cursor_plane = {
        let cursor_request = seat0_cursor_plane_request(state, output_id, frame_time_msec);
        let allow_cursor_plane = {
            let drm = state.drm.get_mut(drm_id);
            cursor_request.is_some()
                && drm
                    .output_mut(drm_crtc_id)
                    .is_some_and(DrmOutput::cursor_plane_available)
        };
        if allow_cursor_plane {
            let request = cursor_request.as_ref().unwrap();
            let cursor_plane = state
                .drm
                .get_mut(drm_id)
                .collect_cursor_plane_candidate(drm_crtc_id, request);
            if cursor_plane.is_some() {
                cursor_animation_delay_msec = request.next_frame_in_msec;
            }
            cursor_plane
        } else {
            None
        }
    };
    let (software_cursor_items, software_cursor_animation_delay_msec) = if seat0_cursor {
        collect_software_cursor_items(
            state,
            SeatId::SEAT0,
            drm_id,
            drm_crtc_id,
            output_bounds,
            frame_time_msec,
            output_scale,
            &output_color,
            night_light,
        )
    } else {
        (Vec::new(), None)
    };
    if cursor_animation_delay_msec.is_none() {
        cursor_animation_delay_msec = software_cursor_animation_delay_msec;
    }
    cursor_animation_delay_msec = match (cursor_animation_delay_msec, secondary_cursor_delay_msec) {
        (Some(current), Some(delay)) => Some(current.min(delay)),
        (current, delay) => current.or(delay),
    };

    (items, software_cursor_items, frame_elements, cursor_plane, cursor_animation_delay_msec)
}

/// Everything drawn above windows and layers and below the software
/// cursor, in paint order: IME input popups, then the drag-and-drop icon.
/// Each item is recorded as a frame element; an item that is only pushed
/// to `items` is never painted.
fn collect_overlay_render_items(
    state: &mut State,
    drm_id: DrmId,
    drm_crtc_id: u32,
    output_id: OutputId,
    output_bounds: RectI,
    items: &mut Vec<SceneItem>,
    frame_elements: &mut Vec<RecordedFrameElement>,
) {
    // While locking/locked the desktop is hidden; no overlay may show.
    if state.session_lock.input_gated() {
        return;
    }
    append_overlay_items(items, frame_elements, |items| {
        collect_input_popup_render_items(
            state,
            drm_id,
            drm_crtc_id,
            output_id,
            output_bounds,
            items,
        );
        for seat in state.seats.ids() {
            collect_dnd_render_items(
                state,
                seat,
                drm_id,
                drm_crtc_id,
                output_id,
                output_bounds,
                items,
            );
        }
    });
}

fn collect_input_popup_render_items(
    state: &mut State,
    drm_id: DrmId,
    drm_crtc_id: u32,
    output_id: OutputId,
    output_bounds: RectI,
    items: &mut Vec<SceneItem>,
) {
    let popups: Vec<_> = state
        .seats
        .iter()
        .flat_map(|(_, seat)| seat.ime.input_popups().iter().copied())
        .collect();
    let output_color = output_color_description(state, output_id);
    let night_light = output_shader_night_light_matrix(state, output_id);
    for popup in popups {
        let Some(global) = popup.global else {
            continue;
        };
        if !crate::input::ime::input_popup_visible(state, popup.surface) {
            continue;
        }
        let Some(surface) = popup.surface.try_ref(state) else {
            continue;
        };
        let (root_x, root_y) = surface.root_position();
        let base_x = global.x.saturating_sub(root_x);
        let base_y = global.y.saturating_sub(root_y);
        let owns_output = state
            .primary_output_for_rect(global, None)
            .unwrap_or(output_id);
        if owns_output != output_id && !global.intersects(output_bounds) {
            continue;
        }
        let mut snapshots = Vec::new();
        collect_surface_snapshots(state, popup.surface, base_x, base_y, true, &mut snapshots);
        let output_scale = output_fractional_scale(state, output_id);
        let anr_dim = crate::anr::is_surface_unresponsive(state, popup.surface);
        let (objects, drm_map) = (&mut state.objects, &mut state.drm);
        let drm = drm_map.get_mut(drm_id);
        push_scene_items_from_snapshots(
            items,
            objects,
            drm,
            drm_crtc_id,
            output_bounds,
            snapshots,
            false,
            None,
            false,
            u8::MAX,
            None,
            output_scale,
            Some(&output_color),
            true,
            night_light,
            anr_dim,
        );
    }
}

fn collect_dnd_render_items(
    state: &mut State,
    seat: crate::seats::SeatId,
    drm_id: DrmId,
    drm_crtc_id: u32,
    output_id: OutputId,
    output_bounds: RectI,
    items: &mut Vec<SceneItem>,
) {
    let Some(drag) = state.seats[seat].active_drag() else {
        return;
    };
    let Some(root_surface) = drag.icon_surface else {
        return;
    };
    let Some(surface) = root_surface.try_ref(state) else {
        return;
    };
    let (pointer_x, pointer_y) = state.seats[seat].pointer_position();
    let (root_x, root_y) = surface.root_position();
    let base_x = pointer_x.round() as i32 - root_x;
    let base_y = pointer_y.round() as i32 - root_y;
    let icon_bounds = surface
        .render_state_at(base_x, base_y)
        .and_then(|render_state| {
            RectI::new(render_state.x, render_state.y, render_state.width, render_state.height)
        });
    if let Some(bounds) = icon_bounds {
        let owns_output = state
            .primary_output_for_rect(bounds, None)
            .unwrap_or(output_id);
        if owns_output != output_id && !bounds.intersects(output_bounds) {
            return;
        }
    } else if state.active_output_id_for_seat(seat) != Some(output_id) {
        return;
    }
    let mut snapshots = Vec::new();
    collect_surface_snapshots(state, root_surface, base_x, base_y, true, &mut snapshots);
    let output_scale = output_fractional_scale(state, output_id);
    let output_color = output_color_description(state, output_id);
    let night_light = output_shader_night_light_matrix(state, output_id);
    let (objects, drm_map) = (&mut state.objects, &mut state.drm);
    let drm = drm_map.get_mut(drm_id);
    push_scene_items_from_snapshots(
        items,
        objects,
        drm,
        drm_crtc_id,
        output_bounds,
        snapshots,
        false,
        None,
        false,
        u8::MAX,
        None,
        output_scale,
        Some(&output_color),
        true,
        night_light,
        false,
    );
}

fn scene_item_to_texture_element(item: &SceneItem) -> TextureElement {
    TextureElement {
        source: TextureSource::Texture,
        texture: Rc::clone(&item.texture),
        x: item.state.bounds.x,
        y: item.state.bounds.y,
        width: item.state.bounds.width,
        height: item.state.bounds.height,
        tex_transform: item.state.tex_transform,
        damage: item.damage.clone(),
        blend: item.state_has_alpha,
        alpha: item.alpha,
        alpha_multiplier: item.alpha_multiplier,
        color: item.color.clone(),
        alpha_mode: if item.texture.samples_as_opaque() {
            0
        } else {
            item.state.representation.shader_alpha_mode()
        },
        yuv: (item.texture.yuv_mode() != 0).then(|| {
            item.state
                .representation
                .yuv_conversion(item.texture.yuv_mode() == 2)
        }),
        mask: match item.mask {
            SceneItemMask::None => TextureMask::None,
            SceneItemMask::RoundedClip { clip } => {
                TextureMask::RoundedClip { clip: localize_clip(clip, item.state.bounds) }
            }
            SceneItemMask::RoundedClipUnderBorder { clip } => {
                TextureMask::RoundedClipUnderBorder { clip: localize_clip(clip, item.state.bounds) }
            }
            SceneItemMask::CornerRoundedClip { clip } => {
                TextureMask::CornerRoundedClip { clip: localize_clip(clip, item.state.bounds) }
            }
            SceneItemMask::FrameRing { ring } => {
                TextureMask::FrameRing { ring: localize_ring(ring, item.state.bounds) }
            }
        },
        explicit_sync: !item.sync.acquire.is_none(),
    }
}

fn output_color_description(state: &State, output_id: OutputId) -> Rc<ImageDescription> {
    state
        .outputs
        .try_get(output_id)
        .map(|output| Rc::clone(&output.color_description))
        .unwrap_or_else(|| state.color_manager.srgb_gamma22())
}

fn output_shader_night_light_matrix(state: &State, output_id: OutputId) -> Option<[[f64; 3]; 3]> {
    let output = state.outputs.try_get(output_id)?;
    if output.ctm_supported {
        return None;
    }
    state.effective_night_light_linear_matrix()
}

/// `Identity` uses the identity shader. An absent output description (an offscreen
/// re-render) stays on that path, the same as a matching surface and output.
fn surface_output_color(
    source: &ImageDescription,
    output: Option<&ImageDescription>,
    intent: RenderIntent,
    night_light: Option<[[f64; 3]; 3]>,
) -> ColorTransformResult {
    let Some(output) = output else {
        return ColorTransformResult::Identity;
    };
    ColorTransform::between(source, output, intent)
        .with_post_linear_matrix(output.transfer_function(), night_light)
}

fn srgb_output_color(
    state: &State,
    output_color: &ImageDescription,
    night_light: Option<[[f64; 3]; 3]>,
) -> ColorTransformResult {
    surface_output_color(
        &state.color_manager.srgb_gamma22(),
        Some(output_color),
        RenderIntent::Perceptual,
        night_light,
    )
}

fn output_clear_color(effect_color: Option<ColorTransform>) -> [f32; 4] {
    let bg = crate::render::OUTPUT_BACKGROUND;
    let Some(transform) = effect_color else {
        return bg;
    };
    let mapped = transform.map_rgb([f64::from(bg[0]), f64::from(bg[1]), f64::from(bg[2])]);
    [
        mapped[0].clamp(0.0, 1.0) as f32,
        mapped[1].clamp(0.0, 1.0) as f32,
        mapped[2].clamp(0.0, 1.0) as f32,
        1.0,
    ]
}

fn effect_color_transform(state: &State, output_id: OutputId) -> Option<ColorTransform> {
    let output = state.outputs.try_get(output_id)?;
    let night_light = output_shader_night_light_matrix(state, output_id);
    srgb_output_color(state, &output.color_description, night_light).transform()
}

fn build_output_frame_recipe(
    items: &[SceneItem],
    frame_elements: &[RecordedFrameElement],
    effect_color: Option<ColorTransform>,
    skipped_items: &[usize],
) -> OutputFrameRecipe {
    #[cfg(debug_assertions)]
    {
        let mut painted = vec![false; items.len()];
        for (idx, slot) in painted.iter_mut().enumerate() {
            if skipped_items.contains(&idx) {
                *slot = true;
            }
        }
        for element in frame_elements {
            if let RecordedFrameElement::Texture { item_index, .. } = element {
                debug_assert!(
                    *item_index < items.len(),
                    "frame element points past the scene items: {item_index} >= {}",
                    items.len()
                );
                if let Some(slot) = painted.get_mut(*item_index) {
                    *slot = true;
                }
            }
        }
        if let Some(missing) = painted.iter().position(|painted| !painted) {
            debug_assert!(
                false,
                "scene item {missing} ({:?}) has no frame element and would never be painted",
                items[missing].state.key
            );
        }
    }
    OutputFrameRecipe {
        elements: frame_elements
            .iter()
            .filter_map(|element| match element {
                RecordedFrameElement::Texture { phase, item_index } => {
                    if skipped_items.contains(item_index) {
                        None
                    } else {
                        items.get(*item_index).map(|item| FrameElement::Texture {
                            phase: *phase,
                            element: scene_item_to_texture_element(item),
                        })
                    }
                }
                RecordedFrameElement::Effect { phase, element } => Some(FrameElement::Effect {
                    phase: *phase,
                    element: map_effect_colors(element.clone(), effect_color),
                }),
            })
            .collect(),
    }
}

/// Config colors are gamma-2.2 sRGB. Perceptual maps them into the output encoding.
/// Dim overlays stay a black coverage mask: perceptual black-point compensation
/// leaves that black unchanged, so the overlay has no color of its own.
fn map_effect_colors(element: EffectElement, transform: Option<ColorTransform>) -> EffectElement {
    let Some(transform) = transform else {
        return element;
    };
    match element {
        EffectElement::WindowBorder { ring, gradient, alpha } => EffectElement::WindowBorder {
            ring,
            alpha,
            gradient: BorderGradient {
                start_color: map_effect_color(gradient.start_color, transform),
                end_color: map_effect_color(gradient.end_color, transform),
                angle_degrees: gradient.angle_degrees,
            },
        },
        EffectElement::WindowShadow { clip, style, alpha } => EffectElement::WindowShadow {
            clip,
            alpha,
            style: ShadowVisualStyle { color: map_effect_color(style.color, transform), ..style },
        },
        other => other,
    }
}

fn map_effect_color(color: EffectColor, transform: ColorTransform) -> EffectColor {
    let mapped = transform.map_rgb([f64::from(color.r), f64::from(color.g), f64::from(color.b)]);
    EffectColor::new(
        mapped[0].clamp(0.0, 1.0) as f32,
        mapped[1].clamp(0.0, 1.0) as f32,
        mapped[2].clamp(0.0, 1.0) as f32,
        color.a,
    )
}

fn translate_scene_items(items: &mut [SceneItem], dx: i32, dy: i32) {
    for item in items {
        item.state.bounds = item.state.bounds.translate(dx, dy);
        item.damage.translate(dx, dy);
        item.opaque_region.translate(dx, dy);
        translate_scene_item_mask(&mut item.mask, dx, dy);
    }
}

fn translate_scene_item_mask(mask: &mut SceneItemMask, dx: i32, dy: i32) {
    match mask {
        SceneItemMask::None => {}
        SceneItemMask::RoundedClip { clip }
        | SceneItemMask::RoundedClipUnderBorder { clip }
        | SceneItemMask::CornerRoundedClip { clip } => {
            clip.outer_rect = clip.outer_rect.translate(dx, dy);
        }
        SceneItemMask::FrameRing { ring } => {
            ring.outer.outer_rect = ring.outer.outer_rect.translate(dx, dy);
            ring.inner.outer_rect = ring.inner.outer_rect.translate(dx, dy);
        }
    }
}

/// Map an output-local logical frame onto the physical buffer.
///
/// `commit_visible_scene_state` copies `item.mask` onto `state.mask` later. Both are
/// scaled here so a reader in between still sees one coordinate space. Damage grows
/// outward; opaque regions stay inside the scaled bounds.
fn scale_scene_items(items: &mut [SceneItem], scale: crate::state::FractionalScale) {
    if scale.is_one() {
        return;
    }
    for item in items {
        let Some(bounds) = item.state.bounds.scaled(scale) else {
            continue;
        };
        item.damage = item.damage.scaled_out(scale);
        item.opaque_region = item.opaque_region.scaled_in(scale);
        item.opaque_region.intersect_rect(bounds);
        if item.opaque_region.is_empty() {
            item.opaque = false;
        }
        item.state.bounds = bounds;
        scale_scene_item_mask(&mut item.mask, scale);
        scale_scene_item_mask(&mut item.state.mask, scale);
        item.sample_damage_padding = scale.scale_length(item.sample_damage_padding);
    }
}

fn scale_scene_item_mask(mask: &mut SceneItemMask, scale: crate::state::FractionalScale) {
    match mask {
        SceneItemMask::None => {}
        SceneItemMask::RoundedClip { clip }
        | SceneItemMask::RoundedClipUnderBorder { clip }
        | SceneItemMask::CornerRoundedClip { clip } => {
            if let Some(scaled) = clip.scaled(scale) {
                *clip = scaled;
            }
        }
        SceneItemMask::FrameRing { ring } => {
            if let Some(scaled) = ring.scaled(scale) {
                *ring = scaled;
            }
        }
    }
}

fn scale_effect_alpha(element: &mut EffectElement, factor: u8) {
    let alpha = match element {
        EffectElement::WindowBorder { alpha, .. }
        | EffectElement::WindowShadow { alpha, .. }
        | EffectElement::WindowBlurBackdrop { alpha, .. }
        | EffectElement::SurfaceBlurBackdrop { alpha, .. }
        | EffectElement::DimOverlay { alpha, .. } => alpha,
    };
    *alpha = scale_u8(*alpha, factor);
}

fn workspace_transition_blocks_scanout(
    state: &State,
    root_surface: crate::clients::Resolved<crate::protocol_generated::WlSurfaceId>,
) -> bool {
    let Some(workspace_id) = state.root_surface_workspace(root_surface) else {
        return false;
    };
    let Some(group_id) = state
        .workspaces
        .try_get(workspace_id)
        .and_then(|workspace| workspace.group)
    else {
        return false;
    };
    state
        .workspace_groups
        .try_get(group_id)
        .and_then(|group| group.transition)
        .is_some_and(|transition| transition.involves(workspace_id))
}

fn apply_workspace_motion(
    items: &mut [SceneItem],
    frame_elements: &mut [RecordedFrameElement],
    motion: WorkspaceMotion,
) {
    if motion.is_identity() {
        return;
    }
    for item in items {
        if motion.translation_x != 0 {
            item.state.bounds = item.state.bounds.translate(motion.translation_x, 0);
            item.damage.translate(motion.translation_x, 0);
            item.opaque_region.translate(motion.translation_x, 0);
            translate_scene_item_mask(&mut item.mask, motion.translation_x, 0);
        }
        item.alpha = scale_u8(item.alpha, motion.alpha);
        if motion.alpha < u8::MAX {
            item.opaque = false;
            item.opaque_region.clear();
            item.scanout_buffer = None;
            item.state_has_alpha = true;
        }
    }
    for frame_element in frame_elements {
        let RecordedFrameElement::Effect { element, .. } = frame_element else {
            continue;
        };
        if motion.translation_x != 0 {
            translate_effect_element(element, motion.translation_x, 0);
        }
        scale_effect_alpha(element, motion.alpha);
    }
}

fn render_workspace_content(
    state: &mut State,
    drm_id: DrmId,
    drm_crtc_id: u32,
    output_id: OutputId,
    output_bounds: RectI,
    output_color: &ImageDescription,
    entries: &[&ComposedEntry],
    items: &mut Vec<SceneItem>,
    frame_elements: &mut Vec<RecordedFrameElement>,
) {
    let output_scale = output_fractional_scale(state, output_id);
    let night_light = output_shader_night_light_matrix(state, output_id);
    let workspace_order = crate::scene::visibility::output_workspace_ids(
        state,
        output_id,
        crate::scene::visibility::WorkspaceParticipationPolicy::Steady,
    );
    let mut rendered = BTreeSet::new();
    for workspace_id in workspace_order {
        let motion = state.workspace_motion_for_output(output_id, Some(workspace_id));
        let matching = entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| {
                state.root_surface_workspace(entry.root_surface) == Some(workspace_id)
            })
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        for index in matching {
            render_composed_entry(
                state,
                drm_id,
                drm_crtc_id,
                output_bounds,
                entries[index],
                motion,
                output_scale,
                output_color,
                night_light,
                items,
                frame_elements,
            );
        }
        append_closing_snapshots(
            state,
            drm_id,
            output_bounds,
            output_color,
            Some(workspace_id),
            motion,
            night_light,
            items,
            frame_elements,
        );
        rendered.insert(workspace_id);
    }
    for entry in entries {
        let workspace_id = state.root_surface_workspace(entry.root_surface);
        if workspace_id.is_some_and(|workspace_id| rendered.contains(&workspace_id)) {
            continue;
        }
        let motion = workspace_id
            .and_then(|workspace_id| {
                let owner = state.workspace_output_id(workspace_id)?;
                Some(state.workspace_motion_for_output(owner, Some(workspace_id)))
            })
            .unwrap_or(WorkspaceMotion::IDENTITY);
        render_composed_entry(
            state,
            drm_id,
            drm_crtc_id,
            output_bounds,
            entry,
            motion,
            output_scale,
            output_color,
            night_light,
            items,
            frame_elements,
        );
    }
    append_closing_snapshots(
        state,
        drm_id,
        output_bounds,
        output_color,
        None,
        WorkspaceMotion::IDENTITY,
        night_light,
        items,
        frame_elements,
    );
    if let Some(divider_rect) = state.workspace_divider_rect_for_output(output_id, output_bounds) {
        frame_elements.push(RecordedFrameElement::Effect {
            phase: FramePhase::Content,
            element: EffectElement::DimOverlay {
                clip: RootSurfaceClip::new(divider_rect, 0, crate::config::RoundingPower::DEFAULT),
                alpha: u8::MAX,
            },
        });
    }
}

fn render_composed_entry(
    state: &mut State,
    drm_id: DrmId,
    drm_crtc_id: u32,
    output_bounds: RectI,
    entry: &ComposedEntry,
    motion: WorkspaceMotion,
    output_scale: crate::state::FractionalScale,
    output_color: &ImageDescription,
    night_light: Option<[[f64; 3]; 3]>,
    items: &mut Vec<SceneItem>,
    frame_elements: &mut Vec<RecordedFrameElement>,
) {
    if !entry.participates_in_render || motion.alpha == 0 {
        return;
    }
    let root_surface = entry.root_surface;
    let Some(surface) = state
        .objects
        .try_ref_object::<WlSurface>(root_surface.object_id())
    else {
        return;
    };
    if !surface.is_root()
        || surface.has_cursor_role()
        || surface.has_dnd_icon_role()
        || surface.has_lock_surface_role()
        || surface.is_hidden_xwayland_surface()
        || surface.has_input_popup_role()
    {
        return;
    }
    let mapping = state.window_render_mapping(root_surface);
    let mut visual_state = state.root_surface_visual_state(root_surface);
    if let Some(frame) = mapping.frame {
        if let Some(visual_state) = visual_state.as_mut() {
            crate::render::place_visual_frame(visual_state, frame.logical, frame.visual);
        }
    }
    let allow_direct_scanout = entry.allow_direct_scanout
        && mapping.frame.is_none()
        && mapping.content.is_none()
        && motion.is_identity()
        && !workspace_transition_blocks_scanout(state, root_surface);
    let root_clip = visual_state.and_then(|visual| visual.clip);
    let effects_on_output = visual_state
        .map(|visual| visual.influence_bounds().intersects(output_bounds))
        .unwrap_or(false);
    let effect_start = frame_elements.len();
    if effects_on_output {
        push_root_surface_effect_elements(frame_elements, visual_state, FramePhase::UnderWindow);
    }
    let mut snapshots = Vec::new();
    collect_surface_snapshots(state, root_surface, 0, 0, true, &mut snapshots);
    let client_blur = client_blur_for_snapshots(state, &snapshots, visual_state);
    let anr_dim = crate::anr::is_surface_unresponsive(state, root_surface);
    let (objects, drm_map) = (&mut state.objects, &mut state.drm);
    let drm = drm_map.get_mut(drm_id);
    let item_start = items.len();
    push_scene_items_from_snapshots(
        items,
        objects,
        drm,
        drm_crtc_id,
        output_bounds,
        snapshots,
        allow_direct_scanout,
        root_clip,
        visual_state.is_some_and(|visual| visual.border_covers_clip_edge()),
        visual_state
            .map(|visual| visual.effects.opacity_alpha)
            .unwrap_or(u8::MAX),
        mapping.content,
        output_scale,
        Some(output_color),
        true,
        night_light,
        anr_dim,
    );
    push_scene_items_with_client_blur(
        frame_elements,
        items,
        item_start..items.len(),
        &client_blur,
        mapping.content,
    );
    if effects_on_output {
        push_root_surface_effect_elements(frame_elements, visual_state, FramePhase::OverWindow);
        push_root_surface_effect_elements(frame_elements, visual_state, FramePhase::Overlay);
    }
    if let Some(content) = mapping.content {
        scale_scene_items_into_visual_box(&mut items[item_start..], content, output_bounds);
    }
    apply_workspace_motion(&mut items[item_start..], &mut frame_elements[effect_start..], motion);
}

fn scale_scene_items_into_visual_box(
    items: &mut [SceneItem],
    content: crate::render::RectMapping,
    output_bounds: RectI,
) {
    if content.is_pure_translation() {
        let (dx, dy) = content.translation();
        for item in items {
            item.state.bounds = item.state.bounds.translate(dx, dy);
            item.damage.translate(dx, dy);
            item.damage.intersect_rect(output_bounds);
            item.opaque_region.translate(dx, dy);
            item.opaque_region.intersect_rect(output_bounds);
            if item.opaque {
                item.opaque = !item.opaque_region.is_empty();
            }
            item.scanout_buffer = None;
        }
        return;
    }
    for item in items {
        item.state.bounds = content.map_rect(item.state.bounds);
        item.damage = DamageRegion::from_rect(item.state.bounds);
        item.damage.intersect_rect(output_bounds);
        item.opaque = false;
        item.opaque_region.clear();
        item.scanout_buffer = None;
        item.sample_damage_padding = item.sample_damage_padding.max(1);
    }
}

fn translate_recorded_frame_elements(
    frame_elements: &mut [RecordedFrameElement],
    dx: i32,
    dy: i32,
) {
    for frame_element in frame_elements {
        let RecordedFrameElement::Effect { element, .. } = frame_element else {
            continue;
        };
        translate_effect_element(element, dx, dy);
    }
}

fn translate_effect_element(element: &mut EffectElement, dx: i32, dy: i32) {
    match element {
        EffectElement::WindowBorder { ring, .. }
        | EffectElement::WindowBlurBackdrop { ring, .. } => {
            ring.outer.outer_rect = ring.outer.outer_rect.translate(dx, dy);
            ring.inner.outer_rect = ring.inner.outer_rect.translate(dx, dy);
        }
        EffectElement::WindowShadow { clip, .. } | EffectElement::DimOverlay { clip, .. } => {
            clip.outer_rect = clip.outer_rect.translate(dx, dy);
        }
        EffectElement::SurfaceBlurBackdrop { region, .. } => {
            *region = region.translate(dx, dy);
        }
    }
}

fn scale_recorded_frame_elements(
    frame_elements: &mut [RecordedFrameElement],
    scale: crate::state::FractionalScale,
) {
    if scale.is_one() {
        return;
    }
    for frame_element in frame_elements {
        let RecordedFrameElement::Effect { element, .. } = frame_element else {
            continue;
        };
        scale_effect_element(element, scale);
    }
}

fn scale_effect_element(element: &mut EffectElement, scale: crate::state::FractionalScale) {
    match element {
        EffectElement::WindowBorder { ring, .. } => {
            if let Some(scaled) = ring.scaled(scale) {
                *ring = scaled;
            }
        }
        EffectElement::WindowShadow { clip, style, .. } => {
            if let Some(scaled) = clip.scaled(scale) {
                *clip = scaled;
            }
            *style = style.scaled(scale);
        }
        EffectElement::WindowBlurBackdrop { ring, style, .. } => {
            if let Some(scaled) = ring.scaled(scale) {
                *ring = scaled;
            }
            *style = style.scaled(scale);
        }
        EffectElement::SurfaceBlurBackdrop { region, style, .. } => {
            if let Some(scaled) = region.scaled(scale) {
                *region = scaled;
            }
            *style = style.scaled(scale);
        }
        EffectElement::DimOverlay { clip, .. } => {
            if let Some(scaled) = clip.scaled(scale) {
                *clip = scaled;
            }
        }
    }
}

fn localize_clip(clip: RootSurfaceClip, item_bounds: RectI) -> RootSurfaceClip {
    RootSurfaceClip::new(
        clip.outer_rect
            .translate(item_bounds.x.saturating_neg(), item_bounds.y.saturating_neg()),
        clip.corner_radius,
        clip.rounding_power,
    )
}

fn localize_ring(ring: RoundedRing, item_bounds: RectI) -> RoundedRing {
    RoundedRing {
        outer: localize_clip(ring.outer, item_bounds),
        inner: localize_clip(ring.inner, item_bounds),
    }
}

#[cfg(test)]
mod drm_event_tests {
    use super::ParsedDrmEvent;

    #[test]
    fn parsed_drm_event_len() {
        let e = ParsedDrmEvent::Ignored { len: 64, type_: 0 };
        assert_eq!(e.len(), 64);
        let f = ParsedDrmEvent::FlipComplete {
            len: 32,
            sequence: 0,
            tv_sec: 0,
            tv_usec: 0,
            crtc_id: 0,
            user_data: 0,
        };
        assert_eq!(f.len(), 32);
    }

    #[test]
    fn a_stale_flip_cannot_target_the_restored_backend() {
        use crate::{
            runner::{Dispatcher, Model},
            state::DrmId,
            test_support::{state_for_tests, test_output_with_crtc_name},
        };

        use super::{DrmAction, DrmReader, DrmReaderAction};

        let drm_id = DrmId::from(1usize);
        let fd: std::os::fd::OwnedFd = std::fs::File::open("/dev/null").unwrap().into();
        let mut reader = DrmReader::new(drm_id, super::DrmFd { fd: std::rc::Rc::new(fd) });
        let mut state = state_for_tests();
        state.insert_output(test_output_with_crtc_name(
            crate::state::BackendOutputRef::new(drm_id),
            7,
            0,
            0,
            100,
            100,
        ));
        let mut dispatcher = Dispatcher::default();
        reader
            .process(&mut state, DrmReaderAction::SetGeneration { generation: 2 }, &mut dispatcher)
            .unwrap();

        reader
            .process(
                &mut state,
                DrmReaderAction::ReadChunk { buffer: flip_event(7).into(), generation: 1 },
                &mut dispatcher,
            )
            .unwrap();
        assert!(!dispatcher.test_has_queued_action(|action: &DrmAction| {
            matches!(action, DrmAction::FlipComplete { .. })
        }));

        reader
            .process(
                &mut state,
                DrmReaderAction::ReadChunk { buffer: flip_event(7).into(), generation: 2 },
                &mut dispatcher,
            )
            .unwrap();
        let output_id = state.output_id_for_drm_crtc(drm_id, 7).unwrap();
        assert!(dispatcher.test_has_queued_action_for::<DrmAction, _>(output_id, |action| {
            matches!(action, DrmAction::FlipComplete { crtc_id: 7, generation: 2, .. })
        }));
    }

    fn flip_event(crtc_id: u32) -> Vec<u8> {
        flip_event_with_user_data(crtc_id, 0)
    }

    fn flip_event_with_user_data(crtc_id: u32, user_data: u64) -> Vec<u8> {
        let mut bytes = vec![0u8; 32];
        bytes[0..4].copy_from_slice(&2u32.to_ne_bytes());
        bytes[4..8].copy_from_slice(&32u32.to_ne_bytes());
        bytes[8..16].copy_from_slice(&user_data.to_ne_bytes());
        bytes[28..32].copy_from_slice(&crtc_id.to_ne_bytes());
        bytes
    }

    #[test]
    fn tagged_atomic_mode_req_groups_and_deduplicates_properties_with_user_data() {
        use crate::kms::{AtomicReq, CrtcId, PropId};

        let mut req = AtomicReq::new();
        let obj10 = CrtcId::new(10).unwrap();
        let obj20 = CrtcId::new(20).unwrap();
        let p100 = PropId::new(100).unwrap();
        let p101 = PropId::new(101).unwrap();
        let p200 = PropId::new(200).unwrap();
        req.set(obj10, p100, 1u64);
        req.set(obj20, p200, 2u64);
        req.set(obj10, p101, 3u64);
        req.set(obj10, p100, 99u64);

        assert_eq!(req.objects(), &[10, 20]);
        assert_eq!(req.count_props_per_object(), &[2, 1]);
        assert_eq!(req.props(), &[100, 101, 200]);
        assert_eq!(req.values(), &[99, 3, 2]);
    }

    #[test]
    fn drm_buffer_parses_flip_complete_user_data() {
        let mut buf = super::DrmBuffer::new();
        buf.append(&flip_event_with_user_data(7, 42));
        match buf.next_event().unwrap().unwrap() {
            ParsedDrmEvent::FlipComplete { crtc_id, user_data, .. } => {
                assert_eq!(crtc_id, 7);
                assert_eq!(user_data, 42);
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn drm_reader_forwards_flip_user_data_as_submission_token() {
        use crate::{
            runner::{Dispatcher, Model},
            state::DrmId,
            test_support::{state_for_tests, test_output_with_crtc_name},
        };

        use super::{DrmAction, DrmReader, DrmReaderAction};

        let drm_id = DrmId::from(1usize);
        let fd: std::os::fd::OwnedFd = std::fs::File::open("/dev/null").unwrap().into();
        let mut reader = DrmReader::new(drm_id, super::DrmFd { fd: std::rc::Rc::new(fd) });
        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output_with_crtc_name(
            crate::state::BackendOutputRef::new(drm_id),
            7,
            0,
            0,
            100,
            100,
        ));
        let mut dispatcher = Dispatcher::default();

        reader
            .process(
                &mut state,
                DrmReaderAction::ReadChunk {
                    buffer: flip_event_with_user_data(7, 99).into(),
                    generation: 0,
                },
                &mut dispatcher,
            )
            .unwrap();

        assert!(dispatcher.test_has_queued_action_for::<DrmAction, _>(output_id, |action| {
            matches!(
                action,
                DrmAction::FlipComplete { crtc_id: 7, submission_token: 99, generation: 0, .. }
            )
        }));
    }

    #[test]
    fn retained_assignment_requires_a_connected_advertised_mode() {
        assert!(super::Drm::retained_assignment_failure(true, true, true).is_none());
        assert_eq!(
            super::Drm::retained_assignment_failure(false, true, true),
            Some("connector is not connected")
        );
        assert_eq!(
            super::Drm::retained_assignment_failure(true, false, false),
            Some("connector has no retained mode")
        );
        assert_eq!(
            super::Drm::retained_assignment_failure(true, true, false),
            Some("retained mode is no longer advertised")
        );
    }

    #[test]
    fn drm_reader_clears_corrupt_buffer_and_parses_next_flip() {
        use crate::{
            io_uring::model::IoUringAction,
            runner::{Dispatcher, Model},
            state::DrmId,
            test_support::{state_for_tests, test_output_with_crtc_name},
        };

        use super::{DrmAction, DrmReader, DrmReaderAction};

        let drm_id = DrmId::from(1usize);
        let fd: std::os::fd::OwnedFd = std::fs::File::open("/dev/null").unwrap().into();
        let mut reader = DrmReader::new(drm_id, super::DrmFd { fd: std::rc::Rc::new(fd) });
        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output_with_crtc_name(
            crate::state::BackendOutputRef::new(drm_id),
            7,
            0,
            0,
            100,
            100,
        ));
        let mut dispatcher = Dispatcher::default();

        let mut bad = vec![0u8; 8];
        bad[0..4].copy_from_slice(&2u32.to_ne_bytes());
        bad[4..8].copy_from_slice(&4u32.to_ne_bytes());

        reader
            .process(
                &mut state,
                DrmReaderAction::ReadChunk { buffer: bad.into(), generation: 0 },
                &mut dispatcher,
            )
            .unwrap();
        assert_eq!(reader.read_buffer.pos, 0);
        assert!(dispatcher.test_has_queued_action(|action: &IoUringAction| {
            matches!(action, IoUringAction::ReadSome { .. })
        }));
        assert!(!dispatcher.test_has_queued_action(|action: &DrmAction| {
            matches!(action, DrmAction::FlipComplete { .. })
        }));

        reader
            .process(
                &mut state,
                DrmReaderAction::ReadChunk { buffer: flip_event(7).into(), generation: 0 },
                &mut dispatcher,
            )
            .unwrap();
        assert!(dispatcher.test_has_queued_action_for::<DrmAction, _>(output_id, |action| {
            matches!(action, DrmAction::FlipComplete { crtc_id: 7, generation: 0, .. })
        }));
    }

    #[test]
    fn drm_reader_stale_generation_read_chunk_preserves_active_read_op_id() {
        use crate::{
            io_uring::model::IoUringAction,
            runner::{Dispatcher, Model},
            state::DrmId,
            test_support::state_for_tests,
        };

        use super::{DrmReader, DrmReaderAction};

        let drm_id = DrmId::from(1usize);
        let fd: std::os::fd::OwnedFd = std::fs::File::open("/dev/null").unwrap().into();
        let mut reader = DrmReader::new(drm_id, super::DrmFd { fd: std::rc::Rc::new(fd) });
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();

        reader
            .process(&mut state, DrmReaderAction::SetGeneration { generation: 2 }, &mut dispatcher)
            .unwrap();
        let _ = dispatcher.test_take_queued_actions::<IoUringAction>();

        reader
            .process(&mut state, DrmReaderAction::PollReady { generation: 2 }, &mut dispatcher)
            .unwrap();
        assert!(reader.read_op_id.is_some());
        let armed = dispatcher.test_take_queued_actions::<IoUringAction>();
        assert_eq!(
            armed
                .iter()
                .filter(|action| matches!(action, IoUringAction::ReadSome { .. }))
                .count(),
            1
        );

        reader
            .process(
                &mut state,
                DrmReaderAction::ReadChunk { buffer: flip_event(7).into(), generation: 1 },
                &mut dispatcher,
            )
            .unwrap();
        assert!(reader.read_op_id.is_some());

        reader
            .process(&mut state, DrmReaderAction::PollReady { generation: 2 }, &mut dispatcher)
            .unwrap();
        let after = dispatcher.test_take_queued_actions::<IoUringAction>();
        assert_eq!(
            after
                .iter()
                .filter(|action| matches!(action, IoUringAction::ReadSome { .. }))
                .count(),
            0
        );
    }

    #[test]
    fn drm_reader_rearms_poll_on_recoverable_poll_error_and_stops_on_ebadf() {
        use crate::{
            io_uring::model::IoUringAction,
            runner::{Dispatcher, Model},
            state::DrmId,
            test_support::state_for_tests,
        };

        use super::{DrmReader, DrmReaderAction};

        let drm_id = DrmId::from(1usize);
        let fd: std::os::fd::OwnedFd = std::fs::File::open("/dev/null").unwrap().into();
        let mut reader = DrmReader::new(drm_id, super::DrmFd { fd: std::rc::Rc::new(fd) });
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();

        reader
            .process(
                &mut state,
                DrmReaderAction::PollError {
                    error: std::io::Error::from_raw_os_error(libc::EIO),
                    generation: 0,
                },
                &mut dispatcher,
            )
            .unwrap();
        assert!(reader.poll_op_id.is_some());
        let actions = dispatcher.test_take_queued_actions::<IoUringAction>();
        assert_eq!(
            actions
                .iter()
                .filter(|action| matches!(action, IoUringAction::Poll { .. }))
                .count(),
            1
        );

        reader
            .process(
                &mut state,
                DrmReaderAction::PollError {
                    error: std::io::Error::from_raw_os_error(libc::EBADF),
                    generation: 0,
                },
                &mut dispatcher,
            )
            .unwrap();
        assert!(reader.poll_op_id.is_none());
        let actions = dispatcher.test_take_queued_actions::<IoUringAction>();
        assert_eq!(
            actions
                .iter()
                .filter(|action| matches!(action, IoUringAction::Poll { .. }))
                .count(),
            0
        );

        reader
            .process(&mut state, DrmReaderAction::PollReady { generation: 0 }, &mut dispatcher)
            .unwrap();
        let _ = dispatcher.test_take_queued_actions::<IoUringAction>();
        reader
            .process(
                &mut state,
                DrmReaderAction::ReadError {
                    error: std::io::Error::from_raw_os_error(libc::EINTR),
                    generation: 0,
                },
                &mut dispatcher,
            )
            .unwrap();
        assert!(reader.read_op_id.is_some());
        let actions = dispatcher.test_take_queued_actions::<IoUringAction>();
        assert_eq!(
            actions
                .iter()
                .filter(|action| matches!(action, IoUringAction::ReadSome { .. }))
                .count(),
            1
        );

        assert!(reader.poll_op_id.is_none());
        reader
            .process(
                &mut state,
                DrmReaderAction::ReadError {
                    error: std::io::Error::from_raw_os_error(libc::EIO),
                    generation: 0,
                },
                &mut dispatcher,
            )
            .unwrap();
        assert!(reader.read_op_id.is_none());
        assert!(reader.poll_op_id.is_some());
        let actions = dispatcher.test_take_queued_actions::<IoUringAction>();
        assert_eq!(
            actions
                .iter()
                .filter(|action| matches!(action, IoUringAction::Poll { .. }))
                .count(),
            1
        );
    }
}

#[cfg(test)]
mod window_animation_tests {
    use std::time::{Duration, Instant};

    use {
        super::{animation_delay_msec_for_output, VisualAnimationPump},
        crate::{
            clients::ClientId,
            protocol_generated::WlSurfaceId,
            region::RectI,
            runner::Dispatcher,
            scheduler::{output_scheduler_id, OutputSchedulerAction, RequestFrameReason},
            state::{BackendOutputRef, DrmId, ObjectId, OutputId},
            test_support::{
                resolved_wl_surface as root, state_for_tests, test_output_with_crtc_name,
            },
            wayland_objects::wl_surface::WlSurface,
        },
    };

    fn mapped_focus_target(
        state: &mut crate::state::State,
    ) -> (OutputId, crate::clients::Resolved<WlSurfaceId>) {
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id =
            state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 1280, 720));
        let workspace_id = state.active_workspace_for_output(output_id).unwrap();
        let object_id =
            state.insert_object(WlSurface::new(WlSurfaceId::from(55u32), ClientId::from_raw(2), 6));
        {
            let surface = state
                .objects
                .try_ref_object_mut::<WlSurface>(object_id)
                .unwrap();
            surface.test_map(ObjectId::from(0usize), 50, 60, 320, 200);
        }
        state.config.effects.opacity.active_alpha = 255;
        state.config.effects.opacity.inactive_alpha = 120;
        state.config.effects.opacity.inactive_dim = 44;
        state.config.animations.set_focus_duration_msec(120);
        let surface = root(state, object_id);
        state.register_root_surface(surface);
        crate::test_support::insert_window(state, surface);
        state.assign_root_surface_to_workspace(surface, workspace_id);
        (output_id, surface)
    }

    fn queues_animation_frame(dispatcher: &Dispatcher, output_id: OutputId) -> bool {
        dispatcher.test_has_queued_action_for::<OutputSchedulerAction, _>(
            output_scheduler_id(output_id),
            |action: &OutputSchedulerAction| {
                matches!(
                    action,
                    OutputSchedulerAction::RequestFrame { reason: RequestFrameReason::Animation }
                )
            },
        )
    }

    fn queues_animation_wakeup(dispatcher: &Dispatcher, output_id: OutputId) -> bool {
        dispatcher.test_has_queued_action_for::<OutputSchedulerAction, _>(
            output_scheduler_id(output_id),
            |action: &OutputSchedulerAction| {
                matches!(action, OutputSchedulerAction::ScheduleAnimation { .. })
            },
        )
    }

    fn content_alpha(
        state: &crate::state::State,
        surface: crate::clients::Resolved<WlSurfaceId>,
    ) -> u8 {
        state
            .managed_window(surface)
            .unwrap()
            .focus_animation
            .current()
            .content_alpha
    }

    fn visual_opacity(
        state: &crate::state::State,
        surface: crate::clients::Resolved<WlSurfaceId>,
    ) -> u8 {
        state
            .root_surface_visual_state(surface)
            .unwrap()
            .effects
            .opacity_alpha
    }

    #[test]
    fn unchanged_focus_start_schedules_a_wakeup_without_damage() {
        let mut state = state_for_tests();
        let (output_id, surface) = mapped_focus_target(&mut state);
        state.seats.seat0.keyboard_focus = Some(crate::input::SurfaceFocus::new(surface));

        let mut manager = VisualAnimationPump::new();
        let mut dispatcher = Dispatcher::default();
        manager.advance_and_schedule(&mut state, &mut dispatcher, Instant::now());

        assert!(queues_animation_wakeup(&dispatcher, output_id));
        assert!(!queues_animation_frame(&dispatcher, output_id));
    }

    #[test]
    fn changed_focus_sample_damages_the_output() {
        let mut state = state_for_tests();
        let (output_id, surface) = mapped_focus_target(&mut state);
        state.seats.seat0.keyboard_focus = Some(crate::input::SurfaceFocus::new(surface));
        let now = Instant::now();
        let mut manager = VisualAnimationPump::new();
        let mut dispatcher = Dispatcher::default();
        manager.advance_and_schedule(&mut state, &mut dispatcher, now);

        let mut dispatcher = Dispatcher::default();
        manager.advance_and_schedule(&mut state, &mut dispatcher, now + Duration::from_millis(60));

        assert!(queues_animation_frame(&dispatcher, output_id));
        assert_ne!(content_alpha(&state, surface), 120);
        assert_ne!(content_alpha(&state, surface), 255);
    }

    #[test]
    fn settled_focus_track_stops_scheduling() {
        let mut state = state_for_tests();
        let (output_id, surface) = mapped_focus_target(&mut state);
        state.seats.seat0.keyboard_focus = Some(crate::input::SurfaceFocus::new(surface));
        state.config.animations.set_focus_duration_msec(0);
        let mut manager = VisualAnimationPump::new();
        let mut dispatcher = Dispatcher::default();
        manager.advance_and_schedule(&mut state, &mut dispatcher, Instant::now());
        assert!(queues_animation_frame(&dispatcher, output_id));

        let mut dispatcher = Dispatcher::default();
        manager.advance_and_schedule(&mut state, &mut dispatcher, Instant::now());
        assert!(!queues_animation_frame(&dispatcher, output_id));
        assert!(!queues_animation_wakeup(&dispatcher, output_id));
        assert_eq!(content_alpha(&state, surface), 255);
    }

    #[test]
    fn repeated_output_sampling_follows_elapsed_time() {
        let mut state = state_for_tests();
        let (output_id, surface) = mapped_focus_target(&mut state);
        state.seats.seat0.keyboard_focus = Some(crate::input::SurfaceFocus::new(surface));
        let now = Instant::now();
        let mut manager = VisualAnimationPump::new();
        let mut dispatcher = Dispatcher::default();
        manager.advance_and_schedule_output(&mut state, &mut dispatcher, now, output_id);
        assert_eq!(content_alpha(&state, surface), 120);

        manager.advance_and_schedule_output(
            &mut state,
            &mut dispatcher,
            now + Duration::from_millis(40),
            output_id,
        );
        let once = content_alpha(&state, surface);
        manager.advance_and_schedule_output(
            &mut state,
            &mut dispatcher,
            now + Duration::from_millis(40),
            output_id,
        );
        assert_eq!(content_alpha(&state, surface), once);

        manager.advance_and_schedule_output(
            &mut state,
            &mut dispatcher,
            now + Duration::from_millis(80),
            output_id,
        );
        assert_ne!(content_alpha(&state, surface), once);
    }

    #[test]
    fn animation_delay_is_computed_per_output() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let left_id = state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 1280, 720));
        let right_id =
            state.insert_output(test_output_with_crtc_name(backend, 2, 1280, 0, 1280, 720));
        {
            let right = state.outputs.try_get_mut(right_id).unwrap();
            right.current_mode.refresh_millihz = 120_000;
        }

        assert_eq!(animation_delay_msec_for_output(&state, left_id), Some(17));
        assert_eq!(animation_delay_msec_for_output(&state, right_id), Some(9));
    }

    #[test]
    fn mapped_visual_bounds_stay_visible_on_the_output_they_enter() {
        let logical = RectI::new(0, 0, 100, 80).unwrap();
        let visual = RectI::new(200, 0, 50, 40).unwrap();
        let destination = RectI::new(200, 0, 100, 100).unwrap();
        assert!(!logical.intersects(destination));
        assert!(super::bounds_visible_on_output(
            logical,
            destination,
            crate::render::RectMapping::between(logical, visual),
        ));
        assert!(!super::bounds_visible_on_output(logical, destination, None));
    }

    #[test]
    fn opening_only_window_schedules_until_it_returns_to_idle() {
        let mut state = state_for_tests();
        let (output_id, surface) = mapped_focus_target(&mut state);
        state.config.animations.set_open_duration_msec(100);
        state
            .managed_window_mut(surface)
            .unwrap()
            .lifecycle_animation
            .start_opening();
        let now = Instant::now();
        let mut manager = VisualAnimationPump::new();
        let mut dispatcher = Dispatcher::default();
        manager.advance_and_schedule(&mut state, &mut dispatcher, now);

        assert!(queues_animation_wakeup(&dispatcher, output_id));
        assert!(!queues_animation_frame(&dispatcher, output_id));
        assert_eq!(visual_opacity(&state, surface), 0);
        assert_eq!(content_alpha(&state, surface), 120);

        let mut dispatcher = Dispatcher::default();
        manager.advance_and_schedule(&mut state, &mut dispatcher, now + Duration::from_millis(50));
        assert!(queues_animation_frame(&dispatcher, output_id));
        let mid = visual_opacity(&state, surface);
        assert!(mid > 0 && mid < 120);

        let mut dispatcher = Dispatcher::default();
        manager.advance_and_schedule(&mut state, &mut dispatcher, now + Duration::from_millis(100));
        assert!(queues_animation_frame(&dispatcher, output_id));
        assert_eq!(visual_opacity(&state, surface), 120);
        assert!(!state
            .managed_window(surface)
            .unwrap()
            .lifecycle_animation
            .is_active());

        let mut dispatcher = Dispatcher::default();
        manager.advance_and_schedule(&mut state, &mut dispatcher, now + Duration::from_millis(100));
        assert!(!queues_animation_frame(&dispatcher, output_id));
        assert!(!queues_animation_wakeup(&dispatcher, output_id));
    }

    #[test]
    fn zero_open_duration_settles_on_the_next_pump() {
        let mut state = state_for_tests();
        let (output_id, surface) = mapped_focus_target(&mut state);
        state.config.animations.set_open_duration_msec(0);
        state
            .managed_window_mut(surface)
            .unwrap()
            .lifecycle_animation
            .start_opening();
        let mut manager = VisualAnimationPump::new();
        let mut dispatcher = Dispatcher::default();
        manager.advance_and_schedule(&mut state, &mut dispatcher, Instant::now());

        assert!(queues_animation_frame(&dispatcher, output_id));
        assert_eq!(visual_opacity(&state, surface), 120);
        assert!(!state
            .managed_window(surface)
            .unwrap()
            .lifecycle_animation
            .is_active());

        let mut dispatcher = Dispatcher::default();
        manager.advance_and_schedule(&mut state, &mut dispatcher, Instant::now());
        assert!(!queues_animation_frame(&dispatcher, output_id));
        assert!(!queues_animation_wakeup(&dispatcher, output_id));
    }

    #[test]
    fn closing_snapshot_schedules_until_it_is_released() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id =
            state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 1280, 720));
        let source = crate::test_support::test_resolved_wl_surface_client1(4);
        let (snapshot, probe) = crate::visual_animation::RetainedClosingSnapshot::test_pending(
            1,
            source,
            RectI::new(20, 30, 100, 80).unwrap(),
            DrmId::from(0usize),
        );
        state.closing_snapshots.push(snapshot);
        state.config.animations.set_close_duration_msec(100);
        let mut manager = VisualAnimationPump::new();
        let now = Instant::now();

        let mut dispatcher = Dispatcher::default();
        manager.advance_and_schedule(&mut state, &mut dispatcher, now);
        assert!(queues_animation_wakeup(&dispatcher, output_id));
        assert!(!queues_animation_frame(&dispatcher, output_id));
        assert_eq!(state.closing_snapshots[0].alpha(), 255);

        let mut dispatcher = Dispatcher::default();
        manager.advance_and_schedule(&mut state, &mut dispatcher, now + Duration::from_millis(50));
        assert!(queues_animation_frame(&dispatcher, output_id));
        assert!(state.closing_snapshots[0].alpha() > 0 && state.closing_snapshots[0].alpha() < 255);

        let mut dispatcher = Dispatcher::default();
        manager.advance_and_schedule(&mut state, &mut dispatcher, now + Duration::from_millis(100));
        assert!(queues_animation_frame(&dispatcher, output_id));
        assert!(state.closing_snapshots.is_empty());
        assert_eq!(probe.get(), 1);

        let mut dispatcher = Dispatcher::default();
        manager.advance_and_schedule(&mut state, &mut dispatcher, now + Duration::from_millis(100));
        assert!(!queues_animation_frame(&dispatcher, output_id));
        assert!(!queues_animation_wakeup(&dispatcher, output_id));
    }

    #[test]
    fn zero_close_duration_releases_the_snapshot_on_the_next_pump() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id = state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 800, 600));
        let (snapshot, probe) = crate::visual_animation::RetainedClosingSnapshot::test_pending(
            2,
            crate::test_support::test_resolved_wl_surface_client1(8),
            RectI::new(0, 0, 40, 40).unwrap(),
            DrmId::from(0usize),
        );
        state.closing_snapshots.push(snapshot);
        state.config.animations.set_close_duration_msec(0);
        let mut manager = VisualAnimationPump::new();
        let mut dispatcher = Dispatcher::default();
        manager.advance_and_schedule(&mut state, &mut dispatcher, Instant::now());
        assert!(state.closing_snapshots.is_empty());
        assert_eq!(probe.get(), 1);
        assert!(queues_animation_frame(&dispatcher, output_id));
    }

    #[test]
    fn closing_completion_damages_every_intersecting_output() {
        let mut state = state_for_tests();
        let left = state.insert_output(crate::test_support::test_output_drm0_wh(100, 100));
        let right = state.insert_output(crate::test_support::test_output_drm1(100, 0, 100, 100));
        let (snapshot, probe) = crate::visual_animation::RetainedClosingSnapshot::test_pending(
            3,
            crate::test_support::test_resolved_wl_surface_client1(9),
            RectI::new(50, 0, 100, 40).unwrap(),
            DrmId::from(0usize),
        );
        state.closing_snapshots.push(snapshot);
        state.config.animations.set_close_duration_msec(100);
        let mut manager = VisualAnimationPump::new();
        let now = Instant::now();
        let mut dispatcher = Dispatcher::default();
        manager.advance_and_schedule_output(&mut state, &mut dispatcher, now, left);
        assert!(queues_animation_wakeup(&dispatcher, left));
        assert!(!queues_animation_frame(&dispatcher, left));
        assert!(!queues_animation_frame(&dispatcher, right));

        let mut dispatcher = Dispatcher::default();
        manager.advance_and_schedule_output(
            &mut state,
            &mut dispatcher,
            now + Duration::from_millis(100),
            left,
        );
        assert!(queues_animation_frame(&dispatcher, left));
        assert!(queues_animation_frame(&dispatcher, right));
        assert!(state.closing_snapshots.is_empty());
        assert_eq!(probe.get(), 1);
    }

    fn live_group(
        state: &mut crate::state::State,
        width: i32,
        height: i32,
        crtc: u32,
    ) -> (
        OutputId,
        crate::state::WorkspaceGroupId,
        crate::state::WorkspaceId,
        crate::state::WorkspaceId,
    ) {
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id =
            state.insert_output(test_output_with_crtc_name(backend, crtc, 0, 0, width, height));
        let group_id = state.workspace_group_for_output(output_id).unwrap();
        let from = state.active_workspace_for_output(output_id).unwrap();
        let to = state.create_workspace(Some(group_id), Some(format!("ws-{crtc}")));
        (output_id, group_id, from, to)
    }

    #[test]
    fn workspace_switch_reverses_restarts_and_settles_on_zero_duration() {
        let mut state = state_for_tests();
        state.config.animations.set_workspace_duration_msec(200);
        state
            .config
            .animations
            .set_workspace_style(crate::animation_config::AnimationStyle::SlideFade);
        let (output_id, group_id, first, second) = live_group(&mut state, 800, 600, 1);
        let third = state.create_workspace(Some(group_id), Some("3".to_string()));
        assert!(state.activate_workspace(second));
        let now = Instant::now();
        assert!(state
            .advance_visual_animations(now)
            .damaged_rects
            .is_empty());
        state.advance_visual_animations(now + Duration::from_millis(80));
        let progress = state
            .workspace_groups
            .try_get(group_id)
            .unwrap()
            .transition
            .unwrap()
            .progress();
        assert!(progress > crate::visual_animation::UnitValue::ZERO);
        assert!(state.activate_workspace(first));
        let reversed = state
            .workspace_groups
            .try_get(group_id)
            .unwrap()
            .transition
            .unwrap();
        assert_eq!(reversed.from_workspace(), first);
        assert_eq!(reversed.to_workspace(), second);
        assert_eq!(reversed.progress(), progress);
        assert!(state.activate_workspace(second));
        let prior_second_motion = state.workspace_motion_for_output(output_id, Some(second));
        assert!(prior_second_motion.translation_x > 0);
        assert!(state.activate_workspace(third));
        let restarted = state
            .workspace_groups
            .try_get(group_id)
            .unwrap()
            .transition
            .unwrap();
        assert_eq!(restarted.from_workspace(), second);
        assert_eq!(restarted.to_workspace(), third);
        assert_eq!(restarted.progress(), crate::visual_animation::UnitValue::ZERO);
        assert_eq!(state.workspace_motion_for_output(output_id, Some(second)), prior_second_motion);

        state.config.animations.set_workspace_duration_msec(0);
        let result = state.advance_visual_animations(now + Duration::from_millis(90));
        assert!(state
            .workspace_groups
            .try_get(group_id)
            .unwrap()
            .transition
            .is_none());
        assert_eq!(result.completed_transition_outputs, vec![output_id]);
        assert!(state.workspace_is_active(third));
    }

    #[test]
    fn next_and_previous_actions_share_the_activation_path() {
        let mut state = state_for_tests();
        state.config.animations.set_workspace_duration_msec(0);
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id = state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 200, 100));
        let group_id = state.workspace_group_for_output(output_id).unwrap();
        let workspaces = state
            .workspace_groups
            .try_get(group_id)
            .unwrap()
            .workspaces
            .clone();
        assert_eq!(workspaces.len(), crate::config::DEFAULT_WORKSPACES_PER_OUTPUT);

        let mut dispatcher = Dispatcher::default();
        crate::config::execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            crate::config::CompositorAction::WorkspaceNext,
        );
        assert!(state.workspace_is_active(workspaces[1]));
        assert!(state.pending_layout.workspace);
        assert!(dispatcher.test_has_queued_action::<crate::clients::ClientManagerAction>(
            |action| { matches!(action, crate::clients::ClientManagerAction::ReconcileLayout) }
        ));

        let mut dispatcher = Dispatcher::default();
        crate::config::execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            crate::config::CompositorAction::WorkspacePrevious,
        );
        assert!(state.workspace_is_active(workspaces[0]));

        let last = *workspaces.last().unwrap();
        assert!(state.activate_workspace(last));
        assert_eq!(
            state.activate_adjacent_workspace(
                crate::seats::SeatId::SEAT0,
                crate::visual_animation::WorkspaceTransitionDirection::Next
            ),
            Some(group_id)
        );
        assert!(state.workspace_is_active(workspaces[0]));
        assert_eq!(
            state.activate_adjacent_workspace(
                crate::seats::SeatId::SEAT0,
                crate::visual_animation::WorkspaceTransitionDirection::Previous
            ),
            Some(group_id)
        );
        assert!(state.workspace_is_active(last));
        assert_eq!(
            state
                .workspace_groups
                .try_get(group_id)
                .unwrap()
                .workspaces
                .len(),
            crate::config::DEFAULT_WORKSPACES_PER_OUTPUT
        );
    }

    #[test]
    fn shared_progress_uses_each_output_width_and_pauses_without_presentation() {
        let mut state = state_for_tests();
        state.config.animations.set_workspace_duration_msec(200);
        state
            .config
            .animations
            .set_workspace_style(crate::animation_config::AnimationStyle::SlideFade);
        let (wide, group_id, from, to) = live_group(&mut state, 800, 600, 1);
        let narrow = state.insert_output(test_output_with_crtc_name(
            BackendOutputRef::new(DrmId::from(0usize)),
            2,
            800,
            0,
            400,
            600,
        ));
        let narrow_group = state.workspace_group_for_output(narrow).unwrap();
        state
            .workspace_groups
            .try_get_mut(narrow_group)
            .unwrap()
            .outputs
            .remove(&narrow);
        state
            .workspace_groups
            .try_get_mut(group_id)
            .unwrap()
            .outputs
            .insert(narrow);
        state.output_workspace_groups.insert(narrow, group_id);
        assert!(state.activate_workspace(to));
        let now = Instant::now();
        state.advance_visual_animations(now);
        let progressed = state.advance_visual_animations(now + Duration::from_millis(100));
        assert!(progressed
            .damaged_rects
            .contains(&state.output_bounds(wide).unwrap()));
        assert!(progressed
            .damaged_rects
            .contains(&state.output_bounds(narrow).unwrap()));
        let wide_motion = state.workspace_motion_for_output(wide, Some(from));
        let narrow_motion = state.workspace_motion_for_output(narrow, Some(from));
        assert_eq!(wide_motion.alpha, narrow_motion.alpha);
        assert!(wide_motion.translation_x < narrow_motion.translation_x);
        assert!(wide_motion.translation_x < 0);
        assert!(narrow_motion.translation_x < 0);
        let incoming = state.workspace_motion_for_output(wide, Some(to));
        assert!(incoming.translation_x > 0);
        assert!(incoming.alpha > 0 && incoming.alpha < 255);

        let held = state
            .workspace_groups
            .try_get(group_id)
            .unwrap()
            .transition
            .unwrap()
            .progress();
        state.outputs.try_get_mut(narrow).unwrap().enabled = false;
        state.advance_visual_animations(now + Duration::from_millis(150));
        assert!(
            state
                .workspace_groups
                .try_get(group_id)
                .unwrap()
                .transition
                .unwrap()
                .progress()
                > held
        );

        state.session_active = false;
        let paused = state
            .workspace_groups
            .try_get(group_id)
            .unwrap()
            .transition
            .unwrap()
            .progress();
        state.advance_visual_animations(now + Duration::from_millis(400));
        assert_eq!(
            state
                .workspace_groups
                .try_get(group_id)
                .unwrap()
                .transition
                .unwrap()
                .progress(),
            paused
        );
        assert!(!state
            .workspace_groups
            .try_get(group_id)
            .unwrap()
            .transition
            .unwrap()
            .needs_frames());
    }

    #[test]
    fn workspace_fade_can_be_disabled_without_stopping_the_slide() {
        let mut state = state_for_tests();
        state.config.animations.set_workspace_duration_msec(200);
        state.config.animations.set_workspace_fade(false);
        let (output_id, _, from, to) = live_group(&mut state, 800, 600, 1);
        assert!(state.activate_workspace(to));
        let now = Instant::now();
        state.advance_visual_animations(now);
        state.advance_visual_animations(now + Duration::from_millis(100));
        let outgoing = state.workspace_motion_for_output(output_id, Some(from));
        let incoming = state.workspace_motion_for_output(output_id, Some(to));
        assert_eq!(outgoing.alpha, 255);
        assert_eq!(incoming.alpha, 255);
        assert!(outgoing.translation_x < 0);
        assert!(incoming.translation_x > 0);
    }

    #[test]
    fn workspace_sides_follow_their_own_clocks_and_styles() {
        let mut state = state_for_tests();
        state
            .config
            .animations
            .set_duration_msec(crate::animation_config::AnimationNode::WorkspacesIn, 100);
        state
            .config
            .animations
            .set_linear(crate::animation_config::AnimationNode::WorkspacesIn);
        state.config.animations.set_style(
            crate::animation_config::AnimationNode::WorkspacesIn,
            crate::animation_config::AnimationStyle::Slide { edge: None },
        );
        state
            .config
            .animations
            .set_duration_msec(crate::animation_config::AnimationNode::WorkspacesOut, 200);
        state
            .config
            .animations
            .set_linear(crate::animation_config::AnimationNode::WorkspacesOut);
        state.config.animations.set_style(
            crate::animation_config::AnimationNode::WorkspacesOut,
            crate::animation_config::AnimationStyle::SlideFade,
        );
        let (output_id, group_id, from, to) = live_group(&mut state, 800, 600, 1);
        assert!(state.activate_workspace(to));
        let now = Instant::now();
        state.advance_visual_animations(now);
        state.advance_visual_animations(now + Duration::from_millis(100));
        let outgoing = state.workspace_motion_for_output(output_id, Some(from));
        let incoming = state.workspace_motion_for_output(output_id, Some(to));
        assert_eq!(incoming.translation_x, 0);
        assert_eq!(incoming.alpha, 255);
        assert!(outgoing.translation_x < 0);
        assert!(outgoing.alpha > 0 && outgoing.alpha < 255);
        state.config.animations.set_style(
            crate::animation_config::AnimationNode::WorkspacesOut,
            crate::animation_config::AnimationStyle::Fade,
        );
        let fade_outgoing = state.workspace_motion_for_output(output_id, Some(from));
        assert_eq!(fade_outgoing.translation_x, 0);
        assert!(fade_outgoing.alpha > 0 && fade_outgoing.alpha < 255);
        assert!(state
            .workspace_groups
            .try_get(group_id)
            .unwrap()
            .transition
            .is_some());

        state.advance_visual_animations(now + Duration::from_millis(200));
        assert!(state
            .workspace_groups
            .try_get(group_id)
            .unwrap()
            .transition
            .is_none());
    }

    #[test]
    fn workspace_fade_style_crossfades_without_horizontal_slide() {
        let mut state = state_for_tests();
        state.config.animations.set_workspace_duration_msec(200);
        state
            .config
            .animations
            .set_linear(crate::animation_config::AnimationNode::WorkspacesIn);
        state
            .config
            .animations
            .set_linear(crate::animation_config::AnimationNode::WorkspacesOut);
        let (output_id, group_id, from, to) = live_group(&mut state, 800, 600, 1);

        // Default AnimationStyle::Fade crossfades in place without sliding.
        assert!(state.activate_workspace(to));
        let now = Instant::now();
        state.advance_visual_animations(now);
        state.advance_visual_animations(now + Duration::from_millis(100));
        let outgoing = state.workspace_motion_for_output(output_id, Some(from));
        let incoming = state.workspace_motion_for_output(output_id, Some(to));
        assert_eq!(outgoing.translation_x, 0);
        assert_eq!(incoming.translation_x, 0);
        assert!(outgoing.alpha > 0 && outgoing.alpha < 255);
        assert!(incoming.alpha > 0 && incoming.alpha < 255);
        state.advance_visual_animations(now + Duration::from_millis(200));

        // Touchpad swipes still slide smoothly under default Fade both while tracking and settling.
        let swipe = state
            .begin_workspace_swipe(
                crate::seats::SeatId::SEAT0,
                crate::visual_animation::WorkspaceTransitionDirection::Previous,
            )
            .unwrap();
        let transition = state
            .workspace_groups
            .try_get(group_id)
            .unwrap()
            .transition
            .unwrap();
        assert!(transition.from_swipe());
        state.set_workspace_swipe_progress(
            swipe,
            crate::visual_animation::UnitValue::saturating_from_ratio(1, 2),
        );
        let tracked_out = state.workspace_motion_for_output(output_id, Some(swipe.from));
        let tracked_in = state.workspace_motion_for_output(output_id, Some(swipe.to));
        assert!(tracked_out.translation_x > 0);
        assert!(tracked_in.translation_x < 0);

        state.settle_workspace_swipe(swipe, true);
        let t1 = now + Duration::from_millis(200);
        state.advance_visual_animations(t1);
        state.advance_visual_animations(t1 + Duration::from_millis(50));
        let settling_out = state.workspace_motion_for_output(output_id, Some(swipe.from));
        let settling_in = state.workspace_motion_for_output(output_id, Some(swipe.to));
        assert!(settling_out.translation_x > tracked_out.translation_x);
        assert!(
            settling_in.translation_x > tracked_in.translation_x && settling_in.translation_x < 0
        );
        state.advance_visual_animations(t1 + Duration::from_millis(100));
        assert!(state
            .workspace_groups
            .try_get(group_id)
            .unwrap()
            .transition
            .is_none());

        // AnimationStyle::SlideFade still slides and fades.
        state
            .config
            .animations
            .set_workspace_style(crate::animation_config::AnimationStyle::SlideFade);
        assert!(state.activate_workspace(to));
        let t2 = t1 + Duration::from_millis(100);
        state.advance_visual_animations(t2);
        state.advance_visual_animations(t2 + Duration::from_millis(100));
        let sf_out = state.workspace_motion_for_output(output_id, Some(swipe.to));
        let sf_in = state.workspace_motion_for_output(output_id, Some(to));
        assert!(sf_out.translation_x != 0);
        assert!(sf_in.translation_x != 0);
        assert!(sf_out.alpha > 0 && sf_out.alpha < 255);
        assert!(sf_in.alpha > 0 && sf_in.alpha < 255);
    }

    #[test]
    fn completion_publishes_once_and_output_local_kicks_do_not_double_advance() {
        let mut state = state_for_tests();
        state.config.animations.set_workspace_duration_msec(100);
        let (output_id, group_id, _, second) = live_group(&mut state, 320, 200, 1);
        assert!(state.activate_workspace(second));
        let mut manager = VisualAnimationPump::new();
        let now = Instant::now();
        let mut dispatcher = Dispatcher::default();
        manager.advance_and_schedule(&mut state, &mut dispatcher, now);
        assert!(queues_animation_wakeup(&dispatcher, output_id));
        assert!(!dispatcher.test_has_queued_action::<crate::clients::ClientManagerAction>(
            |action| { matches!(action, crate::clients::ClientManagerAction::ReconcileLayout) }
        ));
        assert!(!state.pending_layout.workspace);
        assert_eq!(
            state
                .workspace_groups
                .try_get(group_id)
                .unwrap()
                .transition
                .unwrap()
                .progress(),
            crate::visual_animation::UnitValue::ZERO
        );
        assert!(state.output_has_live_workspace_transition(output_id));

        let mut dispatcher = Dispatcher::default();
        manager.advance_and_schedule_output(&mut state, &mut dispatcher, now, output_id);
        assert_eq!(
            state
                .workspace_groups
                .try_get(group_id)
                .unwrap()
                .transition
                .unwrap()
                .progress(),
            crate::visual_animation::UnitValue::ZERO
        );

        let mut dispatcher = Dispatcher::default();
        manager.advance_and_schedule(&mut state, &mut dispatcher, now + Duration::from_millis(100));
        assert!(state
            .workspace_groups
            .try_get(group_id)
            .unwrap()
            .transition
            .is_none());
        assert!(!state.output_has_live_workspace_transition(output_id));
        assert!(queues_animation_frame(&dispatcher, output_id));
        assert!(state.pending_layout.workspace);
        assert!(state.pending_layout.affected_outputs.contains(&output_id));
        assert!(dispatcher.test_has_queued_action::<crate::clients::ClientManagerAction>(
            |action| { matches!(action, crate::clients::ClientManagerAction::ReconcileLayout) }
        ));
        crate::clients::reconcile_layout_for_tests(&mut state, &mut dispatcher);
        assert!(state.pending_layout.is_empty());
        assert_eq!(
            crate::scene::visibility::output_workspace_ids(
                &state,
                output_id,
                crate::scene::visibility::WorkspaceParticipationPolicy::Steady,
            ),
            vec![second]
        );

        let mut dispatcher = Dispatcher::default();
        manager.advance_and_schedule(&mut state, &mut dispatcher, now + Duration::from_millis(100));
        assert!(!dispatcher.test_has_queued_action::<crate::clients::ClientManagerAction>(
            |action| { matches!(action, crate::clients::ClientManagerAction::ReconcileLayout) }
        ));
    }

    #[test]
    fn removing_an_endpoint_drops_the_transition() {
        let mut state = state_for_tests();
        state.config.animations.set_workspace_duration_msec(200);
        let (_, group_id, first, second) = live_group(&mut state, 100, 100, 1);
        assert!(state.activate_workspace(second));
        assert!(state.remove_workspace(first));
        assert!(state
            .workspace_groups
            .try_get(group_id)
            .unwrap()
            .transition
            .is_none());
    }

    #[test]
    fn workspace_motion_moves_the_whole_root_recipe() {
        let bounds = RectI::new(10, 20, 40, 30).unwrap();
        let clip =
            crate::state::RootSurfaceClip::new(bounds, 0, crate::config::RoundingPower::DEFAULT);
        let surface_key = crate::clients::Resolved::new(
            ClientId::from_raw(1),
            WlSurfaceId::from(1u32),
            ObjectId::from(1usize),
        );
        let mut items = vec![super::SceneItem {
            state: super::SceneItemState {
                key: super::SceneItemKey::Surface(surface_key),
                surface_key: Some(surface_key),
                content_key: super::SceneItemContentKey::Buffer(crate::clients::Resolved::new(
                    ClientId::from_raw(1),
                    crate::protocol_generated::WlBufferId::from(2u32),
                    ObjectId::from(2usize),
                )),
                bounds,
                tex_transform: crate::transform::Mat3::identity(),
                alpha: 200,
                alpha_multiplier: u32::MAX,
                mask: super::SceneItemMask::RoundedClip { clip },
                color_description_id: 0,
                render_intent: crate::color::RenderIntent::Perceptual,
                representation: crate::color::ColorRepresentation::default(),
                anr_dim: false,
            },
            mask: super::SceneItemMask::RoundedClip { clip },
            texture: crate::render::inert_texture(),
            damage: crate::region::DamageRegion::from_rect(bounds),
            sample_damage_padding: 0,
            state_has_alpha: false,
            alpha: 200,
            alpha_multiplier: u32::MAX,
            opaque_region: crate::region::DamageRegion::from_rect(bounds),
            opaque: true,
            sync: crate::sync::SurfaceSyncState::default(),
            scanout_buffer: None,
            overlay_buffer: None,
            color: None,
            scanout_candidate: false,
            content_revision: 0,
            presentation_feedbacks: Vec::new(),
            release_token: None,
        }];
        let mut elements = vec![super::RecordedFrameElement::Effect {
            phase: super::FramePhase::Overlay,
            element: super::EffectElement::DimOverlay { clip, alpha: 180 },
        }];
        super::apply_workspace_motion(
            &mut items,
            &mut elements,
            crate::visual_animation::WorkspaceMotion { translation_x: 25, alpha: 128 },
        );

        assert_eq!(items[0].state.bounds.x, 35);
        assert_eq!(items[0].alpha, super::scale_u8(200, 128));
        assert!(!items[0].opaque);
        assert!(items[0].opaque_region.is_empty());
        assert!(items[0].scanout_buffer.is_none());
        assert!(items[0].state_has_alpha);
        match items[0].mask {
            super::SceneItemMask::RoundedClip { clip } => assert_eq!(clip.outer_rect.x, 35),
            _ => panic!("rounded clip should move with the workspace"),
        }
        match &elements[0] {
            super::RecordedFrameElement::Effect {
                element: super::EffectElement::DimOverlay { clip, alpha },
                ..
            } => {
                assert_eq!(clip.outer_rect.x, 35);
                assert_eq!(*alpha, super::scale_u8(180, 128));
            }
            _ => panic!("overlay should move and fade with the workspace"),
        }
    }

    #[test]
    fn a_live_workspace_transition_blocks_direct_scanout_for_its_roots() {
        let mut state = state_for_tests();
        state.config.animations.set_workspace_duration_msec(200);
        let (_, _, from, to) = live_group(&mut state, 200, 100, 1);
        assert!(state.activate_workspace(to));
        let object_id =
            state.insert_object(WlSurface::new(WlSurfaceId::from(70u32), ClientId::from_raw(1), 6));
        let surface = root(&mut state, object_id);
        state.register_root_surface(surface);
        state.assign_root_surface_to_workspace(surface, from);
        let other_id =
            state.insert_object(WlSurface::new(WlSurfaceId::from(71u32), ClientId::from_raw(1), 6));
        let other = root(&mut state, other_id);

        assert!(super::workspace_transition_blocks_scanout(&state, surface));
        assert!(!super::workspace_transition_blocks_scanout(&state, other));
    }

    #[test]
    fn animation_damage_reaches_every_intersecting_output_only() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let left = state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 100, 100));
        let right = state.insert_output(test_output_with_crtc_name(backend, 2, 100, 0, 100, 100));
        let below = state.insert_output(test_output_with_crtc_name(backend, 3, 0, 200, 100, 100));
        let span = RectI::new(90, 0, 30, 20).unwrap();
        let local_only = RectI::new(10, 10, 20, 20).unwrap();

        let targets = super::animation_damage_targets(&state, &[span, local_only]);

        assert!(targets.contains(&(left, RectI::new(90, 0, 10, 20).unwrap())));
        assert!(targets.contains(&(right, RectI::new(0, 0, 20, 20).unwrap())));
        assert!(targets.contains(&(left, local_only)));
        assert!(targets.iter().all(|(output_id, _)| *output_id != below));
        assert!(targets
            .iter()
            .all(|(output_id, local)| { *output_id != right || *local != local_only }));
        super::queue_animation_damage(&mut state, &[span, local_only]);
    }

    #[test]
    fn pure_translation_visual_box_preserves_opaque_region_and_translates_damage() {
        let mut state = state_for_tests();
        let object_id = crate::test_support::insert_root_surface(&mut state, 10);
        let surface_key = crate::test_support::resolved_wl_surface(&state, object_id);
        let buf_id = crate::protocol_generated::WlBufferId::from(100);
        let pixels = vec![0u8; 40 * 30 * 4];
        let buf_object_id = state.insert_object(
            crate::wayland_objects::wl_buffer::WlBuffer::new(
                crate::wayland_objects::wl_buffer::NewWlBufferParams {
                    id: buf_id,
                    offset: 0,
                    width: 40,
                    height: 30,
                    stride: 40 * 4,
                    format: &super::XRGB8888,
                    mem: crate::wayland_objects::wl_shm_pool::shared_memory_from_bytes(&pixels),
                },
            )
            .unwrap(),
        );
        let buf_resolved =
            crate::clients::Resolved::new(ClientId::from_raw(1), buf_id, buf_object_id);
        let attached =
            crate::buffer_content::AttachedBuffer::resolve(&state, buf_resolved).unwrap();
        {
            let wl = state
                .objects
                .try_ref_object_mut::<WlSurface>(object_id)
                .unwrap();
            wl.test_map(buf_object_id, -30, 10, 40, 30);
            wl.test_show_buffer(attached);
        }

        let mut snapshots = Vec::new();
        super::collect_surface_snapshots(&mut state, surface_key, 0, 0, true, &mut snapshots);
        assert_eq!(snapshots.len(), 1);
        let scanout_buffer = std::rc::Rc::clone(&snapshots[0].buffer.content);

        let logical = RectI::new(-30, 10, 40, 30).unwrap();
        let visual = RectI::new(20, 10, 40, 30).unwrap();
        let content_mapping = crate::render::RectMapping::between(logical, visual).unwrap();
        assert!(content_mapping.is_pure_translation());

        let output_bounds = RectI::new(0, 0, 100, 100).unwrap();
        let output_color = state.color_manager.srgb_gamma22();
        let mut items = Vec::new();
        super::push_scene_items_from_snapshots_with(
            &mut items,
            &mut state.objects,
            output_bounds,
            snapshots,
            false,
            None,
            false,
            u8::MAX,
            Some(content_mapping),
            crate::state::FractionalScale::ONE,
            crate::state::FractionalScale::ONE,
            Some(&output_color),
            true,
            None,
            false,
            false,
            |_| None,
            |_, _| Some(crate::render::inert_texture()),
            |_| false,
            |_| false,
            false,
        );
        assert_eq!(items.len(), 1);
        items[0].scanout_buffer = Some(scanout_buffer);

        super::scale_scene_items_into_visual_box(&mut items, content_mapping, output_bounds);

        assert_eq!(items[0].state.bounds, visual);
        assert!(items[0].opaque);
        assert_eq!(items[0].opaque_region.rects(), &[visual]);
        assert_eq!(items[0].damage.rects(), &[visual]);
        assert_eq!(items[0].sample_damage_padding, 0);
        assert!(items[0].scanout_buffer.is_none());
    }

    #[test]
    fn global_kick_schedules_wakeup_on_undamaged_active_output_when_other_output_has_damage() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_a = state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 1280, 720));
        let output_b =
            state.insert_output(test_output_with_crtc_name(backend, 2, 1280, 0, 1280, 720));
        let ws_a = state.active_workspace_for_output(output_a).unwrap();
        let ws_b = state.active_workspace_for_output(output_b).unwrap();

        let make_window =
            |state: &mut crate::state::State, id: u32, ws: crate::state::WorkspaceId, x: i32| {
                let object_id = state.insert_object(WlSurface::new(
                    WlSurfaceId::from(id),
                    ClientId::from_raw(2),
                    6,
                ));
                {
                    let wl = state
                        .objects
                        .try_ref_object_mut::<WlSurface>(object_id)
                        .unwrap();
                    wl.test_map(ObjectId::from(0usize), x, 60, 320, 200);
                }
                let surface = root(state, object_id);
                state.register_root_surface(surface);
                crate::test_support::insert_window(state, surface);
                state.assign_root_surface_to_workspace(surface, ws);
                surface
            };

        let surface_a = make_window(&mut state, 80, ws_a, 50);
        let surface_b = make_window(&mut state, 81, ws_b, 1330);
        state.config.animations.set_open_duration_msec(120);
        state
            .managed_window_mut(surface_a)
            .unwrap()
            .lifecycle_animation
            .start_opening();
        state
            .managed_window_mut(surface_b)
            .unwrap()
            .lifecycle_animation
            .settle_idle();

        let mut manager = VisualAnimationPump::new();
        let now = Instant::now();
        let mut dispatcher = Dispatcher::default();
        manager.advance_and_schedule(&mut state, &mut dispatcher, now);
        assert!(queues_animation_wakeup(&dispatcher, output_a));

        // Output B starts a zero-progress animation on the same tick that output A produces damage.
        state
            .managed_window_mut(surface_b)
            .unwrap()
            .lifecycle_animation
            .start_opening();
        let mut dispatcher = Dispatcher::default();
        manager.advance_and_schedule(&mut state, &mut dispatcher, now + Duration::from_millis(50));

        assert!(queues_animation_frame(&dispatcher, output_a));
        assert!(!queues_animation_wakeup(&dispatcher, output_a));
        assert!(!queues_animation_frame(&dispatcher, output_b));
        assert!(queues_animation_wakeup(&dispatcher, output_b));
    }

    #[test]
    fn kick_output_prunes_orphaned_off_output_closing_snapshots_and_animations() {
        use crate::runner::Model;

        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let left = state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 800, 600));
        let right = state.insert_output(test_output_with_crtc_name(backend, 2, 800, 0, 800, 600));
        state.config.animations.set_close_duration_msec(100);
        state.config.animations.set_open_duration_msec(100);

        // Off-output closing snapshot and off-output window animation advance and settle on KickOutput(left).
        let (off_snapshot, off_probe) =
            crate::visual_animation::RetainedClosingSnapshot::test_pending(
                10,
                crate::test_support::test_resolved_wl_surface_client1(10),
                RectI::new(5000, 5000, 100, 80).unwrap(),
                DrmId::from(0usize),
            );
        state.closing_snapshots.push(off_snapshot);

        let off_obj =
            state.insert_object(WlSurface::new(WlSurfaceId::from(90u32), ClientId::from_raw(3), 6));
        {
            let wl = state
                .objects
                .try_ref_object_mut::<WlSurface>(off_obj)
                .unwrap();
            wl.test_map(ObjectId::from(0usize), 5000, 5000, 160, 120);
        }
        let off_surface = root(&state, off_obj);
        state.register_root_surface(off_surface);
        crate::test_support::insert_window(&mut state, off_surface);
        state
            .managed_window_mut(off_surface)
            .unwrap()
            .lifecycle_animation
            .start_opening();

        // Switched-away workspace snapshot is immediately pruned on KickOutput(left).
        let left_group = state.workspace_group_for_output(left).unwrap();
        let ws1 = state.active_workspace_for_output(left).unwrap();
        let ws2 = state.create_workspace(Some(left_group), Some("ws2".to_string()));
        state.config.animations.set_workspace_duration_msec(0);
        assert!(state.activate_workspace(ws2));
        let off_ws_bounds = RectI::new(20, 20, 80, 60).unwrap();
        state
            .closing_snapshots
            .push(crate::visual_animation::RetainedClosingSnapshot::new(
                11,
                crate::test_support::test_resolved_wl_surface_client1(11),
                crate::window::WindowId::for_tests(11),
                Some(ws1),
                off_ws_bounds,
                off_ws_bounds,
                None,
                DrmId::from(0usize),
                crate::render::inert_texture(),
                crate::color::ColorManager::untagged_srgb_gamma22(),
            ));

        let mut pump = VisualAnimationPump::new();
        let now = Instant::now();
        let mut dispatcher = Dispatcher::default();
        pump.process(
            &mut state,
            super::VisualAnimationPumpAction::KickOutput { output_id: left, sample_at: Some(now) },
            &mut dispatcher,
        )
        .unwrap();
        assert_eq!(state.closing_snapshots.len(), 1);
        assert_eq!(state.closing_snapshots[0].id(), 10);
        assert_eq!(off_probe.get(), 0);
        assert!(state
            .managed_window(off_surface)
            .unwrap()
            .lifecycle_animation
            .is_active());

        let mut dispatcher = Dispatcher::default();
        pump.process(
            &mut state,
            super::VisualAnimationPumpAction::KickOutput {
                output_id: left,
                sample_at: Some(now + Duration::from_millis(100)),
            },
            &mut dispatcher,
        )
        .unwrap();
        assert!(state.closing_snapshots.is_empty());
        assert_eq!(off_probe.get(), 1);
        assert!(!state
            .managed_window(off_surface)
            .unwrap()
            .lifecycle_animation
            .is_active());

        // remove_output immediately prunes off-output closing snapshots on the removed output.
        let (left_snap, left_probe) =
            crate::visual_animation::RetainedClosingSnapshot::test_pending(
                12,
                crate::test_support::test_resolved_wl_surface_client1(12),
                RectI::new(50, 50, 100, 80).unwrap(),
                DrmId::from(0usize),
            );
        let (right_snap, right_probe) =
            crate::visual_animation::RetainedClosingSnapshot::test_pending(
                13,
                crate::test_support::test_resolved_wl_surface_client1(13),
                RectI::new(900, 50, 100, 80).unwrap(),
                DrmId::from(0usize),
            );
        state.closing_snapshots.push(left_snap);
        state.closing_snapshots.push(right_snap);

        let mut dispatcher = Dispatcher::default();
        assert!(state.remove_output(right, &mut dispatcher).is_some());
        assert_eq!(right_probe.get(), 1);
        assert_eq!(left_probe.get(), 0);
        assert_eq!(state.closing_snapshots.len(), 1);
        assert_eq!(state.closing_snapshots[0].id(), 12);
    }
}

#[cfg(test)]
mod closing_capture_tests {
    use crate::{
        clients::ClientId,
        protocol_generated::{WlBufferId, WlSurfaceId, XdgPopupId, XdgSurfaceId},
        region::RectI,
        render::{BlurVisualStyle, EffectElement, RoundedRing},
        state::{DrmId, ObjectId, RootSurfaceClip},
        test_support::{
            insert_test_shm_buffer, state_for_tests, test_output_drm0_wh, test_output_drm1,
            test_resolved_wl_surface_client1,
        },
        wayland_objects::{
            wl_surface::WlSurface,
            xdg_popup::XdgPopup,
            xdg_positioner::PositionerState,
            xdg_surface::{xdg_toplevel::ToplevelDecorationMode, XdgSurface},
        },
    };

    use super::{
        append_closing_snapshots, closing_snapshots_precede_tier, plan_closing_capture,
        CompositionTier, FramePhase, RecordedFrameElement, SceneItemKey,
    };

    fn mapped_root(
        state: &mut crate::state::State,
        x: i32,
        y: i32,
    ) -> crate::clients::Resolved<WlSurfaceId> {
        let object_id =
            state.insert_object(WlSurface::new(WlSurfaceId::from(40u32), ClientId::from_raw(1), 6));
        let buffer =
            insert_test_shm_buffer(state, ClientId::from_raw(1), WlBufferId::from(41), 20, 10);
        state
            .objects
            .get_mut(object_id)
            .downcast_mut::<WlSurface>()
            .unwrap()
            .test_map(buffer, x, y, 80, 60);
        let surface = crate::test_support::resolved_wl_surface(state, object_id);
        state.register_root_surface(surface);
        surface
    }

    #[test]
    fn capture_plan_skips_when_no_output_or_backends_differ() {
        let mut state = state_for_tests();
        let surface = mapped_root(&mut state, 0, 0);
        assert!(plan_closing_capture(&state, surface).is_none());

        state.insert_output(test_output_drm0_wh(100, 100));
        state.insert_output(test_output_drm1(100, 0, 100, 100));
        let buffer =
            insert_test_shm_buffer(&mut state, ClientId::from_raw(1), WlBufferId::from(42), 4, 4);
        state
            .objects
            .get_mut(surface.object_id())
            .downcast_mut::<WlSurface>()
            .unwrap()
            .test_map(buffer, 80, 0, 40, 40);
        assert!(plan_closing_capture(&state, surface).is_none());
    }

    #[test]
    fn flattened_plan_localizes_subsurfaces_and_popups_without_taking_live_state() {
        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output_drm0_wh(800, 600));
        state.config.decorations.border.size = 4;
        state.config.decorations.shadow.radius = 16;
        state.config.effects.blur.enabled = true;
        let parent = mapped_root(&mut state, 100, 80);
        let xdg_object = state.insert_object(XdgSurface::new(
            XdgSurfaceId::from(50),
            crate::clients::Resolved::new(
                ClientId::from_raw(1),
                crate::protocol_generated::XdgWmBaseId::from(1),
                ObjectId::from(1usize),
            ),
            parent,
            7,
        ));
        let xdg_resolved = crate::clients::Resolved::new(
            ClientId::from_raw(1),
            XdgSurfaceId::from(50),
            xdg_object,
        );
        state
            .objects
            .get_mut(parent.object_id())
            .downcast_mut::<WlSurface>()
            .unwrap()
            .set_xdg_surface_impl(xdg_resolved);
        let window = state.allocate_window_id();
        let toplevel_object = state.insert_object(
            crate::wayland_objects::xdg_surface::xdg_toplevel::XdgToplevel::new(
                crate::protocol_generated::XdgToplevelId::from(51),
                xdg_resolved,
                7,
                window,
            ),
        );
        state.insert_window(window, parent, toplevel_object);
        state
            .objects
            .get_mut(toplevel_object)
            .downcast_mut::<crate::wayland_objects::xdg_surface::xdg_toplevel::XdgToplevel>()
            .unwrap()
            .set_decoration_mode(ToplevelDecorationMode::ServerSide);
        let workspace = state.active_workspace_for_output(output_id).unwrap();
        state.assign_root_surface_to_workspace(parent, workspace);
        state.managed_window_mut(parent).unwrap().mapped = true;
        state.mark_root_geometry_dirty(parent);

        let child_object =
            state.insert_object(WlSurface::new(WlSurfaceId::from(60), ClientId::from_raw(1), 6));
        let child_buffer =
            insert_test_shm_buffer(&mut state, ClientId::from_raw(1), WlBufferId::from(61), 8, 8);
        let child = crate::test_support::resolved_wl_surface(&state, child_object);
        state
            .objects
            .get_mut(child_object)
            .downcast_mut::<WlSurface>()
            .unwrap()
            .test_map(child_buffer, 0, 0, 24, 16);
        state
            .objects
            .get_mut(child_object)
            .downcast_mut::<WlSurface>()
            .unwrap()
            .test_mark_subsurface_at(parent, (30, 40));
        state
            .objects
            .get_mut(parent.object_id())
            .downcast_mut::<WlSurface>()
            .unwrap()
            .test_push_current_child(child);

        let (popup_wl, _) = {
            let object_id = state.insert_object(WlSurface::new(
                WlSurfaceId::from(70),
                ClientId::from_raw(1),
                6,
            ));
            let buffer = insert_test_shm_buffer(
                &mut state,
                ClientId::from_raw(1),
                WlBufferId::from(71),
                8,
                8,
            );
            state
                .objects
                .get_mut(object_id)
                .downcast_mut::<WlSurface>()
                .unwrap()
                .test_map(buffer, 0, 0, 30, 20);
            (crate::test_support::resolved_wl_surface(&state, object_id), object_id)
        };
        let popup_xdg_object = state.insert_object(XdgSurface::new(
            XdgSurfaceId::from(72),
            crate::clients::Resolved::new(
                ClientId::from_raw(1),
                crate::protocol_generated::XdgWmBaseId::from(1),
                ObjectId::from(1usize),
            ),
            popup_wl,
            7,
        ));
        let popup_xdg = crate::clients::Resolved::new(
            ClientId::from_raw(1),
            XdgSurfaceId::from(72),
            popup_xdg_object,
        );
        state
            .objects
            .get_mut(popup_wl.object_id())
            .downcast_mut::<WlSurface>()
            .unwrap()
            .set_xdg_surface_impl(popup_xdg);
        let popup_object = state.insert_object(XdgPopup::new(
            XdgPopupId::from(73),
            popup_xdg,
            Some(xdg_resolved),
            PositionerState::default(),
            7,
        ));
        let popup = crate::clients::Resolved::new(
            ClientId::from_raw(1),
            XdgPopupId::from(73),
            popup_object,
        );
        state
            .objects
            .get_mut(popup_object)
            .downcast_mut::<XdgPopup>()
            .unwrap()
            .apply_acked_configure(RectI::new(15, 25, 30, 20).unwrap());
        state
            .objects
            .get_mut(popup_xdg.object_id())
            .downcast_mut::<XdgSurface>()
            .unwrap()
            .test_set_current_window_geometry(Some(RectI::new(0, 0, 30, 20).unwrap()));
        state
            .objects
            .get_mut(popup_xdg.object_id())
            .downcast_mut::<XdgSurface>()
            .unwrap()
            .test_set_popup_role(popup);
        state
            .objects
            .get_mut(xdg_resolved.object_id())
            .downcast_mut::<XdgSurface>()
            .unwrap()
            .add_popup_child(popup);

        state
            .objects
            .get_mut(parent.object_id())
            .downcast_mut::<WlSurface>()
            .unwrap()
            .test_push_frame_callback_and_feedback();
        let before = state
            .objects
            .try_ref_object::<WlSurface>(parent.object_id())
            .unwrap()
            .render_state_at(0, 0)
            .unwrap();

        let plan = plan_closing_capture(&state, parent).unwrap();
        let parent_part = plan
            .surfaces
            .iter()
            .find(|surface| surface.width == 80)
            .unwrap();
        let child_part = plan
            .surfaces
            .iter()
            .find(|surface| surface.width == 24)
            .unwrap();
        let popup_part = plan
            .surfaces
            .iter()
            .find(|surface| surface.width == 30)
            .unwrap();
        assert_eq!(child_part.x - parent_part.x, 30);
        assert_eq!(child_part.y - parent_part.y, 40);
        assert_eq!(popup_part.x - parent_part.x, 15);
        assert_eq!(popup_part.y - parent_part.y, 25);
        assert!(plan.blur.is_some());
        assert!(plan
            .effects
            .iter()
            .all(|effect| { !matches!(effect.element, EffectElement::WindowBlurBackdrop { .. }) }));
        assert!(plan
            .effects
            .iter()
            .any(|effect| matches!(effect.element, EffectElement::WindowShadow { .. })));
        assert!(plan
            .effects
            .iter()
            .any(|effect| matches!(effect.element, EffectElement::WindowBorder { .. })));
        assert!(plan.effects.iter().any(|effect| {
            effect.phase == FramePhase::Overlay
                && matches!(effect.element, EffectElement::DimOverlay { .. })
        }));
        let after = state
            .objects
            .try_ref_object::<WlSurface>(parent.object_id())
            .unwrap();
        assert_eq!(after.test_frame_callback_count(), 1);
        assert_eq!(after.test_presentation_feedback_count(), 1);
        let after_render = after.render_state_at(0, 0).unwrap();
        assert_eq!(after_render.damage.rects().len(), before.damage.rects().len());
        assert!(!after_render.damage.is_empty());
        assert!(after_render.presentation_feedbacks.is_empty());
    }

    #[test]
    fn closing_snapshots_render_above_content_without_protocol_participation() {
        assert!(!closing_snapshots_precede_tier(CompositionTier::Background));
        assert!(!closing_snapshots_precede_tier(CompositionTier::Bottom));
        assert!(!closing_snapshots_precede_tier(CompositionTier::Content));
        assert!(closing_snapshots_precede_tier(CompositionTier::Top));
        assert!(closing_snapshots_precede_tier(CompositionTier::Overlay));

        let mut state = state_for_tests();
        let clip = RootSurfaceClip::new(
            RectI::new(0, 0, 40, 20).unwrap(),
            0,
            crate::config::RoundingPower::DEFAULT,
        );
        let snap_bounds = RectI::new(5, 6, 40, 20).unwrap();
        let snapshot = crate::visual_animation::RetainedClosingSnapshot::new(
            11,
            test_resolved_wl_surface_client1(3),
            crate::window::WindowId::for_tests(11),
            None,
            snap_bounds,
            snap_bounds,
            Some(crate::visual_animation::FrozenClosingBlur {
                ring: RoundedRing { outer: clip, inner: clip },
                style: BlurVisualStyle { radius: 4, passes: 1 },
                alpha: 220,
            }),
            DrmId::from(0usize),
            crate::render::inert_texture(),
            state.color_manager.srgb_gamma22(),
        );
        state.closing_snapshots.push(snapshot);
        let mut items = Vec::new();
        let mut elements = Vec::new();
        let srgb_output = state.color_manager.srgb_gamma22();
        append_closing_snapshots(
            &state,
            DrmId::from(0usize),
            RectI::new(0, 0, 200, 200).unwrap(),
            &srgb_output,
            None,
            crate::visual_animation::WorkspaceMotion::IDENTITY,
            None,
            &mut items,
            &mut elements,
        );
        assert!(matches!(
            elements[0],
            RecordedFrameElement::Effect {
                element: EffectElement::WindowBlurBackdrop { alpha, .. },
                ..
            } if alpha == 220
        ));
        assert!(matches!(elements[1], RecordedFrameElement::Texture { item_index: 0, .. }));
        assert!(matches!(items[0].state.key, SceneItemKey::ClosingSnapshot(11)));
        assert!(items[0].state.surface_key.is_none());
        assert!(items[0].presentation_feedbacks.is_empty());
        assert!(items[0].scanout_buffer.is_none());
        assert!(!items[0].opaque);
        assert!(state.root_surfaces.is_empty());
    }

    #[test]
    fn closing_snapshots_follow_their_workspace_under_incoming_content() {
        let mut state = state_for_tests();
        state.config.animations.set_workspace_duration_msec(200);
        state
            .config
            .animations
            .set_workspace_style(crate::animation_config::AnimationStyle::SlideFade);
        let output_id = state.insert_output(test_output_drm0_wh(800, 600));
        let group_id = state.workspace_group_for_output(output_id).unwrap();
        let outgoing = state.active_workspace_for_output(output_id).unwrap();
        let incoming = state.create_workspace(Some(group_id), Some("2".to_string()));
        assert!(state.activate_workspace(incoming));
        let now = std::time::Instant::now();
        state.advance_visual_animations(now);
        state.advance_visual_animations(now + std::time::Duration::from_millis(100));
        let outgoing_motion = state.workspace_motion_for_output(output_id, Some(outgoing));
        let incoming_motion = state.workspace_motion_for_output(output_id, Some(incoming));
        let snap_bounds = RectI::new(200, 8, 400, 16).unwrap();
        for (id, workspace_id) in [(21u64, Some(outgoing)), (22, Some(incoming)), (23, None)] {
            state
                .closing_snapshots
                .push(crate::visual_animation::RetainedClosingSnapshot::new(
                    id,
                    test_resolved_wl_surface_client1(id as usize),
                    crate::window::WindowId::for_tests(id),
                    workspace_id,
                    snap_bounds,
                    snap_bounds,
                    None,
                    DrmId::from(0usize),
                    crate::render::inert_texture(),
                    state.color_manager.srgb_gamma22(),
                ));
        }
        let mut items = Vec::new();
        let mut elements = Vec::new();
        let output_color = super::output_color_description(&state, output_id);
        super::render_workspace_content(
            &mut state,
            DrmId::from(0usize),
            0,
            output_id,
            RectI::new(0, 0, 800, 600).unwrap(),
            &output_color,
            &[],
            &mut items,
            &mut elements,
        );

        assert!(
            state
                .workspace_groups
                .try_get(group_id)
                .unwrap()
                .transition
                .unwrap()
                .progress()
                > crate::visual_animation::UnitValue::ZERO,
            "outgoing {outgoing_motion:?} incoming {incoming_motion:?}"
        );
        assert_eq!(items.len(), 3);
        assert!(matches!(items[0].state.key, SceneItemKey::ClosingSnapshot(21)));
        assert!(matches!(items[1].state.key, SceneItemKey::ClosingSnapshot(22)));
        assert!(matches!(items[2].state.key, SceneItemKey::ClosingSnapshot(23)));
        assert_eq!(items[0].state.bounds.x, 200 + outgoing_motion.translation_x);
        assert_eq!(items[1].state.bounds.x, 200 + incoming_motion.translation_x);
        assert_eq!(items[2].state.bounds.x, 200);
        assert_eq!(items[0].alpha, super::scale_u8(255, outgoing_motion.alpha));
        assert_eq!(items[1].alpha, super::scale_u8(255, incoming_motion.alpha));
        assert!(items[0].alpha > 0 && items[0].alpha < 255);
        assert!(items[1].alpha > 0 && items[1].alpha < 255);
        assert!(outgoing_motion.translation_x < 0);
        assert!(incoming_motion.translation_x > 0);
    }

    #[test]
    fn closing_pose_is_translated_with_the_workspace_and_then_released() {
        let mut state = state_for_tests();
        state.config.animations.set_workspace_duration_msec(200);
        state
            .config
            .animations
            .set_workspace_style(crate::animation_config::AnimationStyle::SlideFade);
        state.config.animations.set_close_duration_msec(100);
        state
            .config
            .animations
            .set_linear(crate::animation_config::AnimationNode::WindowsOut);
        let output_id = state.insert_output(test_output_drm0_wh(800, 600));
        let group_id = state.workspace_group_for_output(output_id).unwrap();
        let outgoing = state.active_workspace_for_output(output_id).unwrap();
        let incoming = state.create_workspace(Some(group_id), Some("2".to_string()));
        assert!(state.activate_workspace(incoming));
        let now = std::time::Instant::now();
        state.advance_visual_animations(now);
        let captured = RectI::new(200, 8, 400, 16).unwrap();
        state
            .closing_snapshots
            .push(crate::visual_animation::RetainedClosingSnapshot::new(
                31,
                test_resolved_wl_surface_client1(31),
                crate::window::WindowId::for_tests(31),
                Some(outgoing),
                captured,
                captured,
                None,
                DrmId::from(0usize),
                crate::render::inert_texture(),
                state.color_manager.srgb_gamma22(),
            ));
        state.advance_visual_animations(now + std::time::Duration::from_millis(50));
        assert_eq!(state.closing_snapshots[0].visual_bounds(), captured);
        state.advance_visual_animations(now + std::time::Duration::from_millis(100));
        let visual = state.closing_snapshots[0].visual_bounds();
        assert_ne!(visual, captured);
        let motion = state.workspace_motion_for_output(output_id, Some(outgoing));
        assert!(motion.translation_x < 0);

        let mut items = Vec::new();
        let mut elements = Vec::new();
        let output_color = super::output_color_description(&state, output_id);
        super::render_workspace_content(
            &mut state,
            DrmId::from(0usize),
            0,
            output_id,
            RectI::new(0, 0, 800, 600).unwrap(),
            &output_color,
            &[],
            &mut items,
            &mut elements,
        );
        let drawn = items
            .iter()
            .find(|item| matches!(item.state.key, SceneItemKey::ClosingSnapshot(31)))
            .expect("posed snapshot is drawn with its workspace");
        assert_eq!(drawn.state.bounds.x, visual.x + motion.translation_x);
        assert_eq!(drawn.state.bounds.y, visual.y);

        state.advance_visual_animations(now + std::time::Duration::from_millis(150));
        assert!(state.closing_snapshots.is_empty());
    }

    #[test]
    fn render_workspace_content_emits_matte_black_divider_below_top_layer() {
        let mut state = state_for_tests();
        state.config.animations.set_workspace_duration_msec(200);
        state
            .config
            .animations
            .set_linear(crate::animation_config::AnimationNode::WorkspacesIn);
        state
            .config
            .animations
            .set_linear(crate::animation_config::AnimationNode::WorkspacesOut);
        state
            .config
            .animations
            .set_workspace_style(crate::animation_config::AnimationStyle::SlideFade);
        let mut output = test_output_drm0_wh(800, 600);
        output.x = 100;
        output.y = 50;
        let output_id = state.insert_output(output);
        let output_bounds = state.output_bounds(output_id).unwrap();
        let group_id = state.workspace_group_for_output(output_id).unwrap();
        let outgoing = state.active_workspace_for_output(output_id).unwrap();
        let incoming = state.create_workspace(Some(group_id), Some("2".to_string()));
        assert!(state.activate_workspace(incoming));
        let now = std::time::Instant::now();
        state.advance_visual_animations(now);
        state.advance_visual_animations(now + std::time::Duration::from_millis(100));

        let snap_bounds = RectI::new(200, 80, 400, 120).unwrap();
        state
            .closing_snapshots
            .push(crate::visual_animation::RetainedClosingSnapshot::new(
                91,
                test_resolved_wl_surface_client1(91),
                crate::window::WindowId::for_tests(91),
                Some(outgoing),
                snap_bounds,
                snap_bounds,
                None,
                DrmId::from(0usize),
                crate::render::inert_texture(),
                state.color_manager.srgb_gamma22(),
            ));

        let mut items = Vec::new();
        let mut elements = Vec::new();
        let output_color = super::output_color_description(&state, output_id);
        super::render_workspace_content(
            &mut state,
            DrmId::from(0usize),
            0,
            output_id,
            output_bounds,
            &output_color,
            &[],
            &mut items,
            &mut elements,
        );

        let expected_rect = state
            .workspace_divider_rect_for_output(output_id, output_bounds)
            .expect("sliding transition should emit a divider rect");
        assert_eq!(expected_rect.width, crate::visual_animation::WORKSPACE_DIVIDER_LOGICAL_PX);
        assert_eq!(expected_rect.height, output_bounds.height);
        assert_eq!(elements.len(), 2);
        assert!(matches!(
            elements[0],
            RecordedFrameElement::Texture { phase: FramePhase::Content, .. }
        ));
        match &elements[1] {
            RecordedFrameElement::Effect {
                phase: FramePhase::Content,
                element: super::EffectElement::DimOverlay { clip, alpha },
            } => {
                assert_eq!(clip.outer_rect, expected_rect);
                assert_eq!(clip.corner_radius, 0);
                assert_eq!(*alpha, u8::MAX);
            }
            other => panic!("expected matte-black Content DimOverlay divider, got {other:?}"),
        }

        // Top and Overlay tiers always follow `render_workspace_content` in `collect_render_items_for_output_view`.
        assert!(closing_snapshots_precede_tier(CompositionTier::Top));
        assert!(closing_snapshots_precede_tier(CompositionTier::Overlay));

        // Fade-only keyboard transitions omit the divider.
        state
            .config
            .animations
            .set_workspace_style(crate::animation_config::AnimationStyle::Fade);
        let mut fade_items = Vec::new();
        let mut fade_elements = Vec::new();
        super::render_workspace_content(
            &mut state,
            DrmId::from(0usize),
            0,
            output_id,
            output_bounds,
            &output_color,
            &[],
            &mut fade_items,
            &mut fade_elements,
        );
        assert!(!fade_elements.iter().any(|element| {
            matches!(
                element,
                RecordedFrameElement::Effect {
                    element: super::EffectElement::DimOverlay { .. },
                    ..
                }
            )
        }));
    }

    #[test]
    fn begin_skips_unsupported_windows_and_deduplicates() {
        let mut state = state_for_tests();
        state.realize_closing_snapshots_in_tests = true;
        state.insert_output(test_output_drm0_wh(400, 300));
        let surface = mapped_root(&mut state, 10, 10);
        let workspace = state
            .active_workspace_for_output(state.outputs.iter().next().unwrap().0)
            .unwrap();
        state.assign_root_surface_to_workspace(surface, workspace);
        let window = crate::test_support::insert_window(&mut state, surface);
        state.managed_window_mut(surface).unwrap().mapped = true;
        let mut dispatcher = crate::runner::Dispatcher::default();
        super::begin_managed_toplevel_close_id(&mut state, window, surface, None, &mut dispatcher);
        assert!(state.closing_snapshots.is_empty());

        state.session_active = false;
        super::begin_managed_toplevel_close_id(&mut state, window, surface, None, &mut dispatcher);
        assert!(state.closing_snapshots.is_empty());
    }

    #[test]
    fn append_closing_snapshots_skips_other_drm_devices() {
        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output_drm0_wh(800, 600));
        let workspace_id = state.active_workspace_for_output(output_id).unwrap();
        let snap_bounds = RectI::new(10, 10, 50, 40).unwrap();
        for (id, drm_raw) in [(31u64, 0usize), (32, 1usize)] {
            state
                .closing_snapshots
                .push(crate::visual_animation::RetainedClosingSnapshot::new(
                    id,
                    test_resolved_wl_surface_client1(id as usize),
                    crate::window::WindowId::for_tests(id),
                    Some(workspace_id),
                    snap_bounds,
                    snap_bounds,
                    None,
                    DrmId::from(drm_raw),
                    crate::render::inert_texture(),
                    state.color_manager.srgb_gamma22(),
                ));
        }

        let mut items = Vec::new();
        let mut elements = Vec::new();
        let output_color = super::output_color_description(&state, output_id);
        append_closing_snapshots(
            &state,
            DrmId::from(0usize),
            RectI::new(0, 0, 800, 600).unwrap(),
            &output_color,
            Some(workspace_id),
            crate::visual_animation::WorkspaceMotion::IDENTITY,
            None,
            &mut items,
            &mut elements,
        );

        assert_eq!(items.len(), 1);
        assert!(matches!(items[0].state.key, SceneItemKey::ClosingSnapshot(31)));
    }

    #[test]
    fn closing_capture_elements_preserve_surface_color_alpha_mode_and_yuv() {
        use {
            crate::{
                buffer_content::AttachedBuffer,
                clients::Resolved,
                color::{
                    hdr::{prepare, DisplayHdr, HdrRequest, REFERENCE_WHITE},
                    AlphaMode, ColorRepresentation, RenderIntent,
                },
                config::{OutputColorConfig, OutputColorMode},
                protocol_generated::WlBufferId,
                render::{FrameElement, Texture},
                state::{output_image_description, FractionalScale, ObjectId},
                transform::{self, OutputPresentationTransform},
                visual_animation::RetainedClosingSnapshot,
            },
            std::rc::Rc,
        };

        #[derive(Debug)]
        struct YuvTestTexture;

        impl Texture for YuvTestTexture {
            fn samples_as_opaque(&self) -> bool {
                false
            }

            fn yuv_mode(&self) -> u32 {
                1
            }
        }

        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output_drm0_wh(800, 600));
        let srgb_gamma22 = state.color_manager.srgb_gamma22();
        let bt2100 = state.color_manager.windows_bt2100();
        let buffer = AttachedBuffer::placeholder(
            Resolved::new(ClientId::from_raw(1), WlBufferId::from(99), ObjectId::from(99usize)),
            80,
            60,
        );
        let plan_bounds = RectI::new(10, 20, 80, 60).unwrap();
        let plan = super::ClosingCapturePlan {
            source: test_resolved_wl_surface_client1(90),
            drm_id: DrmId::from(0usize),
            output_id,
            crtc_id: 1,
            bounds: plan_bounds,
            frame_rect: plan_bounds,
            output_origin: (0, 0),
            presentation_transform: OutputPresentationTransform::Normal,
            surfaces: vec![super::PlannedClosingSurface {
                buffer,
                x: 0,
                y: 0,
                width: 80,
                height: 60,
                tex_transform: transform::Mat3::identity(),
                sync: crate::sync::SurfaceSyncState::default(),
                inherit_root_clip: false,
                alpha_multiplier: u32::MAX,
                color_description: Rc::clone(&bt2100),
                render_intent: RenderIntent::Perceptual,
                representation: ColorRepresentation {
                    alpha_mode: Some(AlphaMode::Straight),
                    ..ColorRepresentation::default()
                },
            }],
            effects: Vec::new(),
            blur: None,
            content_alpha: u8::MAX,
            root_clip: None,
            root_clip_under_border: false,
        };
        let uploaded: Vec<(Rc<dyn Texture>, transform::Mat3)> =
            vec![(Rc::new(YuvTestTexture), transform::Mat3::identity())];
        let elements =
            super::closing_capture_elements(&plan, &uploaded, FractionalScale::ONE, &srgb_gamma22);
        assert_eq!(elements.len(), 1);
        let FrameElement::Texture { element, .. } = &elements[0] else {
            panic!("expected texture element");
        };
        assert!(element.color.is_some());
        assert_eq!(element.alpha_mode, AlphaMode::Straight.shader());
        assert_ne!(element.alpha_mode, 0);
        assert!(element.yuv.is_some());

        let mut display = DisplayHdr::unsupported();
        display.pq = true;
        display.bt2020_rgb = true;
        display.has_kms_properties = true;
        display.max_luminance = Some(800.0);
        let volume = prepare(
            HdrRequest {
                white: REFERENCE_WHITE,
                min_luminance: None,
                max_luminance: None,
                max_fall: None,
            },
            display,
        )
        .unwrap();
        let hdr_config =
            OutputColorConfig { mode: OutputColorMode::Hdr, ..OutputColorConfig::DEFAULT };
        let (hdr_output, hdr_fell_back) =
            output_image_description(&state.color_manager, hdr_config, None, Some(&volume));
        assert!(!hdr_fell_back);

        let snap_bounds = RectI::new(10, 20, 80, 60).unwrap();
        state.closing_snapshots.push(RetainedClosingSnapshot::new(
            41,
            test_resolved_wl_surface_client1(41),
            crate::window::WindowId::for_tests(41),
            None,
            snap_bounds,
            snap_bounds,
            None,
            DrmId::from(0usize),
            crate::render::inert_texture(),
            Rc::clone(&srgb_gamma22),
        ));
        let mut items = Vec::new();
        let mut recorded = Vec::new();
        append_closing_snapshots(
            &state,
            DrmId::from(0usize),
            RectI::new(0, 0, 800, 600).unwrap(),
            &hdr_output,
            None,
            crate::visual_animation::WorkspaceMotion::IDENTITY,
            None,
            &mut items,
            &mut recorded,
        );
        assert_eq!(items.len(), 1);
        assert!(items[0].color.is_some());
        assert_eq!(items[0].state.color_description_id, srgb_gamma22.id());
    }

    #[test]
    fn closing_snapshot_eligible_rejects_window_hidden_behind_fullscreen_or_inactive_workspace() {
        let mut state = state_for_tests();
        state.config.animations.set_close_duration_msec(150);
        let output_id = state.insert_output(test_output_drm0_wh(800, 600));
        let group_id = state.workspace_group_for_output(output_id).unwrap();
        let active_ws = state.active_workspace_for_output(output_id).unwrap();
        let inactive_ws = state.create_workspace(Some(group_id), Some("2".to_string()));

        let make_xdg_window =
            |state: &mut crate::state::State, raw: u32, ws: crate::state::WorkspaceId| {
                let oid = state.insert_object(WlSurface::new(
                    WlSurfaceId::from(raw),
                    ClientId::from_raw(1),
                    6,
                ));
                let buffer = insert_test_shm_buffer(
                    state,
                    ClientId::from_raw(1),
                    WlBufferId::from(raw + 100),
                    20,
                    10,
                );
                let surface = crate::test_support::resolved_wl_surface(state, oid);
                state.register_root_surface(surface);
                let xdg_oid = state.insert_object(XdgSurface::new(
                    XdgSurfaceId::from(raw + 200),
                    crate::clients::Resolved::new(
                        ClientId::from_raw(1),
                        crate::protocol_generated::XdgWmBaseId::from(1),
                        ObjectId::from(1usize),
                    ),
                    surface,
                    7,
                ));
                let xdg_resolved = crate::clients::Resolved::new(
                    ClientId::from_raw(1),
                    XdgSurfaceId::from(raw + 200),
                    xdg_oid,
                );
                let client = crate::clients::Client::new_for_tests(ClientId::from_raw(1));
                let mut dispatcher = crate::runner::Dispatcher::default();
                let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
                {
                    let wl = state.objects.try_ref_object_mut::<WlSurface>(oid).unwrap();
                    wl.set_role(
                        crate::wayland_objects::wl_surface::Role::XdgSurface,
                        &mut client_dispatcher,
                    )
                    .unwrap();
                    wl.set_xdg_surface_impl(xdg_resolved);
                    wl.test_map(buffer, 0, 0, 80, 60);
                }
                let window = crate::test_support::insert_window(state, surface);
                let _ = state.assign_root_surface_to_workspace(surface, ws);
                assert_eq!(state.root_surface_workspace(surface), Some(ws));
                state.managed_window_mut(surface).unwrap().mapped = true;
                let peek = super::ClosingRootPeek::from_surface(
                    state.objects.try_ref_object::<WlSurface>(oid).unwrap(),
                )
                .unwrap();
                (window, surface, peek)
            };

        let (fs_win, fs_surf, fs_peek) = make_xdg_window(&mut state, 301, active_ws);
        let (sib_win, sib_surf, sib_peek) = make_xdg_window(&mut state, 302, active_ws);
        let (inact_win, inact_surf, inact_peek) = make_xdg_window(&mut state, 303, inactive_ws);

        state
            .workspaces
            .try_get_mut(active_ws)
            .unwrap()
            .layout
            .fullscreen = Some(crate::tiling::FullscreenState { window: fs_win });

        assert!(super::closing_snapshot_eligible(&state, fs_win, fs_surf, &fs_peek));
        assert!(!super::closing_snapshot_eligible(&state, sib_win, sib_surf, &sib_peek));
        assert!(!super::closing_snapshot_eligible(&state, inact_win, inact_surf, &inact_peek));
    }

    #[test]
    fn append_closing_snapshots_skips_snapshot_hidden_by_active_fullscreen() {
        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output_drm0_wh(800, 600));
        let workspace_id = state.active_workspace_for_output(output_id).unwrap();

        let fs_surf = mapped_root(&mut state, 0, 0);
        let fs_win = crate::test_support::insert_window(&mut state, fs_surf);
        let _ = state.assign_root_surface_to_workspace(fs_surf, workspace_id);
        assert_eq!(state.root_surface_workspace(fs_surf), Some(workspace_id));
        state.managed_window_mut(fs_surf).unwrap().mapped = true;

        let sibling_surf = test_resolved_wl_surface_client1(55);
        let sibling_bounds = RectI::new(10, 10, 50, 40).unwrap();
        state
            .closing_snapshots
            .push(crate::visual_animation::RetainedClosingSnapshot::new(
                55,
                sibling_surf,
                crate::window::WindowId::for_tests(55),
                Some(workspace_id),
                sibling_bounds,
                sibling_bounds,
                None,
                DrmId::from(0usize),
                crate::render::inert_texture(),
                state.color_manager.srgb_gamma22(),
            ));

        state
            .workspaces
            .try_get_mut(workspace_id)
            .unwrap()
            .layout
            .fullscreen = Some(crate::tiling::FullscreenState { window: fs_win });

        let output_color = super::output_color_description(&state, output_id);
        let mut items = Vec::new();
        let mut elements = Vec::new();
        append_closing_snapshots(
            &state,
            DrmId::from(0usize),
            RectI::new(0, 0, 800, 600).unwrap(),
            &output_color,
            Some(workspace_id),
            crate::visual_animation::WorkspaceMotion::IDENTITY,
            None,
            &mut items,
            &mut elements,
        );
        assert!(items.is_empty());

        // When no window is fullscreen, or when the snapshot's own source is the fullscreen window,
        // the closing snapshot is emitted.
        let fs_snap_bounds = RectI::new(10, 10, 50, 40).unwrap();
        state
            .closing_snapshots
            .push(crate::visual_animation::RetainedClosingSnapshot::new(
                56,
                fs_surf,
                fs_win,
                Some(workspace_id),
                fs_snap_bounds,
                fs_snap_bounds,
                None,
                DrmId::from(0usize),
                crate::render::inert_texture(),
                state.color_manager.srgb_gamma22(),
            ));
        append_closing_snapshots(
            &state,
            DrmId::from(0usize),
            RectI::new(0, 0, 800, 600).unwrap(),
            &output_color,
            Some(workspace_id),
            crate::visual_animation::WorkspaceMotion::IDENTITY,
            None,
            &mut items,
            &mut elements,
        );
        assert_eq!(items.len(), 1);
        assert!(matches!(items[0].state.key, SceneItemKey::ClosingSnapshot(56)));

        items.clear();
        elements.clear();
        state
            .workspaces
            .try_get_mut(workspace_id)
            .unwrap()
            .layout
            .fullscreen = None;
        append_closing_snapshots(
            &state,
            DrmId::from(0usize),
            RectI::new(0, 0, 800, 600).unwrap(),
            &output_color,
            Some(workspace_id),
            crate::visual_animation::WorkspaceMotion::IDENTITY,
            None,
            &mut items,
            &mut elements,
        );
        assert_eq!(items.len(), 2);
    }

    #[test]
    fn closing_snapshot_eligible_skips_locked_session_and_zero_fade_out() {
        let mut state = state_for_tests();
        state.config.animations.set_close_duration_msec(150);
        let output_id = state.insert_output(test_output_drm0_wh(800, 600));
        let active_ws = state.active_workspace_for_output(output_id).unwrap();

        let oid =
            state.insert_object(WlSurface::new(WlSurfaceId::from(310), ClientId::from_raw(1), 6));
        let buffer = insert_test_shm_buffer(
            &mut state,
            ClientId::from_raw(1),
            WlBufferId::from(410),
            20,
            10,
        );
        let surface = crate::test_support::resolved_wl_surface(&state, oid);
        state.register_root_surface(surface);
        let xdg_oid = state.insert_object(XdgSurface::new(
            XdgSurfaceId::from(510),
            crate::clients::Resolved::new(
                ClientId::from_raw(1),
                crate::protocol_generated::XdgWmBaseId::from(1),
                ObjectId::from(1usize),
            ),
            surface,
            7,
        ));
        let xdg_resolved =
            crate::clients::Resolved::new(ClientId::from_raw(1), XdgSurfaceId::from(510), xdg_oid);
        let client = crate::clients::Client::new_for_tests(ClientId::from_raw(1));
        let mut dispatcher = crate::runner::Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        {
            let wl = state.objects.try_ref_object_mut::<WlSurface>(oid).unwrap();
            wl.set_role(
                crate::wayland_objects::wl_surface::Role::XdgSurface,
                &mut client_dispatcher,
            )
            .unwrap();
            wl.set_xdg_surface_impl(xdg_resolved);
            wl.test_map(buffer, 0, 0, 80, 60);
        }
        let window = crate::test_support::insert_window(&mut state, surface);
        let _ = state.assign_root_surface_to_workspace(surface, active_ws);
        state.managed_window_mut(surface).unwrap().mapped = true;
        let peek = super::ClosingRootPeek::from_surface(
            state.objects.try_ref_object::<WlSurface>(oid).unwrap(),
        )
        .unwrap();

        assert!(super::closing_snapshot_eligible(&state, window, surface, &peek));

        state
            .session_lock
            .set_phase_for_tests(crate::session_lock::SessionLockPhase::Locked);
        assert!(state.session_lock.blank().is_some());
        assert!(!super::closing_snapshot_eligible(&state, window, surface, &peek));

        state
            .session_lock
            .set_phase_for_tests(crate::session_lock::SessionLockPhase::Unlocked);
        assert!(super::closing_snapshot_eligible(&state, window, surface, &peek));

        // Zero fade_out makes the snapshot invisible even if windowsOut is non-zero.
        state
            .config
            .animations
            .set_duration_msec(crate::animation_config::AnimationNode::FadeOut, 0);
        assert!(!super::closing_snapshot_eligible(&state, window, surface, &peek));
    }

    #[test]
    fn plan_closing_from_peek_uses_in_flight_pose_and_skips_invisible_alpha() {
        use std::time::{Duration, Instant};

        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output_drm0_wh(800, 600));
        state.config.decorations.border.size = 4;
        let parent = mapped_root(&mut state, 100, 80);
        let xdg_object = state.insert_object(XdgSurface::new(
            XdgSurfaceId::from(350),
            crate::clients::Resolved::new(
                ClientId::from_raw(1),
                crate::protocol_generated::XdgWmBaseId::from(1),
                ObjectId::from(1usize),
            ),
            parent,
            7,
        ));
        let xdg_resolved = crate::clients::Resolved::new(
            ClientId::from_raw(1),
            XdgSurfaceId::from(350),
            xdg_object,
        );
        state
            .objects
            .get_mut(parent.object_id())
            .downcast_mut::<WlSurface>()
            .unwrap()
            .set_xdg_surface_impl(xdg_resolved);
        let window = state.allocate_window_id();
        let toplevel_object = state.insert_object(
            crate::wayland_objects::xdg_surface::xdg_toplevel::XdgToplevel::new(
                crate::protocol_generated::XdgToplevelId::from(351),
                xdg_resolved,
                7,
                window,
            ),
        );
        state.insert_window(window, parent, toplevel_object);
        state
            .objects
            .get_mut(toplevel_object)
            .downcast_mut::<crate::wayland_objects::xdg_surface::xdg_toplevel::XdgToplevel>()
            .unwrap()
            .set_decoration_mode(ToplevelDecorationMode::ServerSide);
        let workspace = state.active_workspace_for_output(output_id).unwrap();
        state.assign_root_surface_to_workspace(parent, workspace);
        {
            let managed = state.managed_window_mut(parent).unwrap();
            managed.mapped = true;
            managed.lifecycle_animation.settle_idle();
        }
        state.mark_root_geometry_dirty(parent);
        let logical_frame = state
            .ensure_root_geometry_fresh(parent)
            .unwrap()
            .layout_rect_global;

        // Drive an in-flight move/popin geometry animation so visual_rect != logical_frame.
        state
            .config
            .animations
            .set_duration_msec(crate::animation_config::AnimationNode::Windows, 200);
        state
            .config
            .animations
            .set_linear(crate::animation_config::AnimationNode::Windows);
        let start_pose = RectI::new(300, 220, 160, 120).unwrap();
        let now = Instant::now();
        state
            .managed_window_mut(parent)
            .unwrap()
            .geometry_animation
            .set_goal(start_pose, crate::visual_animation::WindowGeometryMotion::Warp);
        state
            .managed_window_mut(parent)
            .unwrap()
            .geometry_animation
            .set_goal(logical_frame, crate::visual_animation::WindowGeometryMotion::Layout);
        state.advance_visual_animations(now);
        state.advance_visual_animations(now + Duration::from_millis(100));
        let in_flight_visual = state
            .managed_window(parent)
            .unwrap()
            .geometry_animation
            .visual_rect()
            .unwrap();
        assert_ne!(in_flight_visual, logical_frame);

        let plan = plan_closing_capture(&state, parent).expect("in-flight close plan");
        assert_eq!(plan.frame_rect, in_flight_visual);
        assert_eq!(plan.bounds, in_flight_visual);
        assert_eq!(plan.surfaces.len(), 1);
        assert_eq!(plan.surfaces[0].width, in_flight_visual.width - 8);
        assert_eq!(plan.surfaces[0].height, in_flight_visual.height - 8);

        // Starting an opening fade sets progress == 0 (all alphas == 0) -> skipped.
        state
            .managed_window_mut(parent)
            .unwrap()
            .lifecycle_animation
            .start_opening();
        assert!(plan_closing_capture(&state, parent).is_none());
    }

    #[test]
    fn closing_capture_pixel_bounds_matches_output_local_fractional_scaling() {
        use {
            crate::{
                buffer_content::AttachedBuffer,
                clients::Resolved,
                color::{ColorRepresentation, RenderIntent},
                render::{FrameElement, Texture},
                state::{FractionalScale, ObjectId},
                transform::{self, OutputPresentationTransform},
            },
            std::rc::Rc,
        };

        #[derive(Debug)]
        struct DummyTexture;
        impl Texture for DummyTexture {}

        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output_drm0_wh(800, 600));
        let srgb_gamma22 = state.color_manager.srgb_gamma22();
        let bounds = RectI::new(1, 0, 3, 3).unwrap();
        let scale = FractionalScale::from_v120(180);
        assert_eq!(bounds.capture_pixel_size(scale), Some((5, 5)));

        let buffer = AttachedBuffer::placeholder(
            Resolved::new(ClientId::from_raw(1), WlBufferId::from(199), ObjectId::from(199usize)),
            3,
            3,
        );
        let plan = super::ClosingCapturePlan {
            source: test_resolved_wl_surface_client1(190),
            drm_id: DrmId::from(0usize),
            output_id,
            crtc_id: 1,
            bounds,
            frame_rect: bounds,
            output_origin: (0, 0),
            presentation_transform: OutputPresentationTransform::Normal,
            surfaces: vec![super::PlannedClosingSurface {
                buffer,
                x: 0,
                y: 0,
                width: 3,
                height: 3,
                tex_transform: transform::Mat3::identity(),
                sync: crate::sync::SurfaceSyncState::default(),
                inherit_root_clip: false,
                alpha_multiplier: u32::MAX,
                color_description: Rc::clone(&srgb_gamma22),
                render_intent: RenderIntent::Perceptual,
                representation: ColorRepresentation::default(),
            }],
            effects: Vec::new(),
            blur: None,
            content_alpha: u8::MAX,
            root_clip: None,
            root_clip_under_border: false,
        };
        let phys_capture = plan.capture_pixel_bounds(scale).unwrap();
        assert_eq!(phys_capture, RectI::new(2, 0, 4, 5).unwrap());

        let uploaded: Vec<(Rc<dyn Texture>, transform::Mat3)> =
            vec![(Rc::new(DummyTexture), transform::Mat3::identity())];
        let elements = super::closing_capture_elements(&plan, &uploaded, scale, &srgb_gamma22);
        assert_eq!(elements.len(), 1);
        let FrameElement::Texture { element, .. } = &elements[0] else {
            panic!("expected texture element");
        };
        assert_eq!((element.x, element.y, element.width, element.height), (0, 0, 4, 5));
    }
}

#[cfg(test)]
mod cursor_policy_tests {
    use {
        super::{
            advance_cursor_plane_state, classify_cursor_output_visibility,
            next_cursor_plane_backoff_state, CursorOutputVisibility, CursorPlaneState,
        },
        crate::region::RectI,
    };

    #[test]
    fn cursor_output_visibility_distinguishes_hidden_partial_and_full() {
        let output_bounds = RectI::new(10, 20, 100, 80).unwrap();

        assert_eq!(
            classify_cursor_output_visibility(RectI::new(0, 0, 5, 5).unwrap(), output_bounds),
            CursorOutputVisibility::Hidden
        );
        assert_eq!(
            classify_cursor_output_visibility(RectI::new(5, 20, 20, 10).unwrap(), output_bounds),
            CursorOutputVisibility::PartiallyVisible
        );
        assert_eq!(
            classify_cursor_output_visibility(RectI::new(20, 30, 10, 10).unwrap(), output_bounds),
            CursorOutputVisibility::FullyVisible
        );
    }

    #[test]
    fn cursor_plane_backoff_skips_frames_then_recovers() {
        let state = next_cursor_plane_backoff_state(CursorPlaneState::Ready);
        assert_eq!(
            state,
            CursorPlaneState::Backoff { remaining_frames: 1, consecutive_failures: 1 }
        );

        let (state, available) = advance_cursor_plane_state(state);
        assert!(!available);
        assert_eq!(
            state,
            CursorPlaneState::Backoff { remaining_frames: 0, consecutive_failures: 1 }
        );

        let (state, available) = advance_cursor_plane_state(state);
        assert!(available);
        assert_eq!(
            state,
            CursorPlaneState::Backoff { remaining_frames: 0, consecutive_failures: 1 }
        );

        let state = next_cursor_plane_backoff_state(state);
        assert_eq!(
            state,
            CursorPlaneState::Backoff { remaining_frames: 2, consecutive_failures: 2 }
        );
    }

    #[test]
    fn cursor_plane_backoff_grows_across_retry_cycles() {
        let state = next_cursor_plane_backoff_state(CursorPlaneState::Ready);
        let (state, available) = advance_cursor_plane_state(state);
        assert!(!available);
        let (state, available) = advance_cursor_plane_state(state);
        assert!(available);
        assert_eq!(
            state,
            CursorPlaneState::Backoff { remaining_frames: 0, consecutive_failures: 1 }
        );

        let state = next_cursor_plane_backoff_state(state);
        assert_eq!(
            state,
            CursorPlaneState::Backoff { remaining_frames: 2, consecutive_failures: 2 }
        );

        let (state, available) = advance_cursor_plane_state(state);
        assert!(!available);
        let (state, available) = advance_cursor_plane_state(state);
        assert!(!available);
        let (state, available) = advance_cursor_plane_state(state);
        assert!(available);
        assert_eq!(
            state,
            CursorPlaneState::Backoff { remaining_frames: 0, consecutive_failures: 2 }
        );

        let state = next_cursor_plane_backoff_state(state);
        assert_eq!(
            state,
            CursorPlaneState::Backoff { remaining_frames: 4, consecutive_failures: 3 }
        );

        assert_eq!(
            advance_cursor_plane_state(CursorPlaneState::Ready),
            (CursorPlaneState::Ready, true)
        );
    }

    #[test]
    fn cursor_plane_backoff_grows_with_repeated_failures() {
        let state = next_cursor_plane_backoff_state(CursorPlaneState::Ready);
        let state = next_cursor_plane_backoff_state(state);
        assert_eq!(
            state,
            CursorPlaneState::Backoff { remaining_frames: 2, consecutive_failures: 2 }
        );
    }
}

#[cfg(test)]
mod render_recipe_tests {
    use {
        super::{
            build_output_frame_recipe, map_effect_color, push_root_surface_effect_elements,
            scene_item_to_texture_element, translate_recorded_frame_elements, RecordedFrameElement,
            SceneItem, SceneItemContentKey, SceneItemKey, SceneItemMask, SceneItemState,
        },
        crate::{
            region::{DamageRegion, RectI},
            render::{
                rounded_ring, BlurVisualStyle, BorderGradient, BorderVisualStyle, EffectColor,
                EffectElement, FramePhase, RootSurfaceVisualState, ShadowVisualStyle,
                SurfaceEffectStyle, WindowClip,
            },
            state::RootSurfaceClip,
            transform,
        },
    };

    #[test]
    fn scene_items_to_texture_elements_map_root_clip_to_local_coordinates() {
        let item_bounds = RectI::new(40, 50, 120, 80).unwrap();
        let clip = RootSurfaceClip::new(
            RectI::new(34, 38, 130, 96).unwrap(),
            18,
            crate::config::RoundingPower::DEFAULT,
        );
        let items = vec![SceneItem {
            state: SceneItemState {
                key: SceneItemKey::Cursor,
                surface_key: None,
                content_key: SceneItemContentKey::NamedCursor(
                    crate::cursor::CursorImageContentKey { width: 1, height: 2, fingerprint: 3 },
                ),
                bounds: item_bounds,
                tex_transform: transform::Mat3::identity(),
                alpha: u8::MAX,
                alpha_multiplier: u32::MAX,
                mask: SceneItemMask::RoundedClip { clip },
                color_description_id: 0,
                render_intent: crate::color::RenderIntent::Perceptual,
                representation: crate::color::ColorRepresentation::default(),
                anr_dim: false,
            },
            mask: SceneItemMask::RoundedClip { clip },
            texture: crate::render::inert_texture(),
            damage: DamageRegion::from_rect(item_bounds),
            sample_damage_padding: 0,
            state_has_alpha: false,
            alpha: u8::MAX,
            alpha_multiplier: u32::MAX,
            opaque_region: DamageRegion::new(),
            opaque: false,
            sync: crate::sync::SurfaceSyncState::default(),
            scanout_buffer: None,
            overlay_buffer: None,
            color: None,
            scanout_candidate: false,
            content_revision: 0,
            presentation_feedbacks: Vec::new(),
            release_token: None,
        }];

        let render_item = scene_item_to_texture_element(&items[0]);
        assert_eq!(
            render_item.mask,
            crate::render::gles::RenderItemMask::RoundedClip {
                clip: RootSurfaceClip::new(
                    RectI::new(-6, -12, 130, 96).unwrap(),
                    18,
                    crate::config::RoundingPower::DEFAULT,
                ),
            }
        );
        assert!(render_item.color.is_none());
    }

    #[test]
    fn scene_items_to_texture_elements_keep_the_under_border_clip() {
        let item_bounds = RectI::new(40, 50, 120, 80).unwrap();
        let clip = RootSurfaceClip::new(
            RectI::new(34, 38, 130, 96).unwrap(),
            18,
            crate::config::RoundingPower::DEFAULT,
        );
        let items = vec![SceneItem {
            state: SceneItemState {
                key: SceneItemKey::Cursor,
                surface_key: None,
                content_key: SceneItemContentKey::NamedCursor(
                    crate::cursor::CursorImageContentKey { width: 1, height: 2, fingerprint: 3 },
                ),
                bounds: item_bounds,
                tex_transform: transform::Mat3::identity(),
                alpha: u8::MAX,
                alpha_multiplier: u32::MAX,
                mask: SceneItemMask::RoundedClipUnderBorder { clip },
                color_description_id: 0,
                render_intent: crate::color::RenderIntent::Perceptual,
                representation: crate::color::ColorRepresentation::default(),
                anr_dim: false,
            },
            mask: SceneItemMask::RoundedClipUnderBorder { clip },
            texture: crate::render::inert_texture(),
            damage: DamageRegion::from_rect(item_bounds),
            sample_damage_padding: 0,
            state_has_alpha: false,
            alpha: u8::MAX,
            alpha_multiplier: u32::MAX,
            opaque_region: DamageRegion::new(),
            opaque: false,
            sync: crate::sync::SurfaceSyncState::default(),
            scanout_buffer: None,
            overlay_buffer: None,
            color: None,
            scanout_candidate: false,
            content_revision: 0,
            presentation_feedbacks: Vec::new(),
            release_token: None,
        }];

        let render_item = scene_item_to_texture_element(&items[0]);
        assert_eq!(
            render_item.mask,
            crate::render::gles::RenderItemMask::RoundedClipUnderBorder {
                clip: RootSurfaceClip::new(
                    RectI::new(-6, -12, 130, 96).unwrap(),
                    18,
                    crate::config::RoundingPower::DEFAULT,
                ),
            }
        );
    }

    #[test]
    fn identity_surface_color_stays_off_the_shader() {
        let manager = crate::color::ColorManager::new();
        let srgb = manager.srgb_gamma22();
        let untagged = crate::color::ColorManager::untagged_srgb_gamma22();
        assert!(super::surface_output_color(
            &untagged,
            Some(&srgb),
            crate::color::RenderIntent::Perceptual,
            None,
        )
        .is_identity());
        assert!(super::surface_output_color(
            &srgb,
            Some(&srgb),
            crate::color::RenderIntent::Relative,
            None,
        )
        .is_identity());
        assert!(super::surface_output_color(
            &srgb,
            None,
            crate::color::RenderIntent::Perceptual,
            None,
        )
        .is_identity());
        assert!(super::surface_output_color(
            &untagged,
            Some(&manager.windows_scrgb()),
            crate::color::RenderIntent::Perceptual,
            None,
        )
        .is_transform());
    }

    #[test]
    fn scene_item_forwards_surface_color_transform() {
        let manager = crate::color::ColorManager::new();
        let color = super::surface_output_color(
            &manager.srgb_gamma22(),
            Some(&manager.windows_scrgb()),
            crate::color::RenderIntent::Perceptual,
            None,
        )
        .transform()
        .map(std::rc::Rc::new);
        let mut item = cursor_scene_item(RectI::new(0, 0, 10, 10).unwrap());
        item.color = color.clone();
        let element = scene_item_to_texture_element(&item);
        assert!(std::rc::Rc::ptr_eq(element.color.as_ref().unwrap(), color.as_ref().unwrap(),));
    }

    #[test]
    fn scene_items_to_texture_elements_map_corner_clip_to_local_coordinates() {
        let item_bounds = RectI::new(40, 50, 120, 80).unwrap();
        let clip = RootSurfaceClip::new(
            RectI::new(34, 38, 130, 96).unwrap(),
            18,
            crate::config::RoundingPower::DEFAULT,
        );
        let items = vec![SceneItem {
            state: SceneItemState {
                key: SceneItemKey::Cursor,
                surface_key: None,
                content_key: SceneItemContentKey::NamedCursor(
                    crate::cursor::CursorImageContentKey { width: 1, height: 2, fingerprint: 3 },
                ),
                bounds: item_bounds,
                tex_transform: transform::Mat3::identity(),
                alpha: u8::MAX,
                alpha_multiplier: u32::MAX,
                mask: SceneItemMask::CornerRoundedClip { clip },
                color_description_id: 0,
                render_intent: crate::color::RenderIntent::Perceptual,
                representation: crate::color::ColorRepresentation::default(),
                anr_dim: false,
            },
            mask: SceneItemMask::CornerRoundedClip { clip },
            texture: crate::render::inert_texture(),
            damage: DamageRegion::from_rect(item_bounds),
            sample_damage_padding: 0,
            state_has_alpha: false,
            alpha: u8::MAX,
            alpha_multiplier: u32::MAX,
            opaque_region: DamageRegion::new(),
            opaque: false,
            sync: crate::sync::SurfaceSyncState::default(),
            scanout_buffer: None,
            overlay_buffer: None,
            color: None,
            scanout_candidate: false,
            content_revision: 0,
            presentation_feedbacks: Vec::new(),
            release_token: None,
        }];

        let render_item = scene_item_to_texture_element(&items[0]);
        assert_eq!(
            render_item.mask,
            crate::render::gles::RenderItemMask::CornerRoundedClip {
                clip: RootSurfaceClip::new(
                    RectI::new(-6, -12, 130, 96).unwrap(),
                    18,
                    crate::config::RoundingPower::DEFAULT,
                ),
            }
        );
    }

    #[test]
    fn root_surface_effect_elements_use_runtime_alpha_blur_and_clip() {
        let clip = RootSurfaceClip::new(
            RectI::new(20, 30, 100, 80).unwrap(),
            12,
            crate::config::RoundingPower::DEFAULT,
        );
        let visual_state = RootSurfaceVisualState {
            outer_rect: clip.outer_rect,
            content_rect: RectI::new(26, 36, 88, 68).unwrap(),
            clip: Some(WindowClip::Frame(clip)),
            frame_clip: clip,
            border: Some(BorderVisualStyle {
                gradient: BorderGradient {
                    start_color: crate::config::RgbaColor::new(1, 2, 3, 4).into(),
                    end_color: crate::config::RgbaColor::new(5, 6, 7, 8).into(),
                    angle_degrees: 90,
                },
            }),
            border_alpha: 120,
            shadow: Some(ShadowVisualStyle {
                radius: 18,
                offset_x: 3,
                offset_y: 5,
                color: crate::config::RgbaColor::new(0, 0, 0, 100).into(),
                power: crate::config::ShadowPower::sanitize(2.5),
            }),
            shadow_alpha: 90,
            effects: SurfaceEffectStyle {
                blur: Some(BlurVisualStyle { radius: 22, passes: 4 }),
                opacity_alpha: 200,
                dim_alpha: 44,
            },
        };
        let mut frame_elements = Vec::new();

        push_root_surface_effect_elements(
            &mut frame_elements,
            Some(visual_state),
            FramePhase::UnderWindow,
        );
        push_root_surface_effect_elements(
            &mut frame_elements,
            Some(visual_state),
            FramePhase::OverWindow,
        );
        push_root_surface_effect_elements(
            &mut frame_elements,
            Some(visual_state),
            FramePhase::Overlay,
        );

        assert!(frame_elements.iter().any(|effect| matches!(
            effect,
            RecordedFrameElement::Effect {
                phase: FramePhase::UnderWindow,
                element: EffectElement::WindowBlurBackdrop { style, alpha, .. }
            } if style.radius == 22 && style.passes == 4 && *alpha == 200
        )));
        assert!(frame_elements.iter().any(|effect| matches!(
            effect,
            RecordedFrameElement::Effect {
                phase: FramePhase::OverWindow,
                element: EffectElement::WindowBorder { alpha, .. }
            } if *alpha == 120
        )));
        assert!(frame_elements.iter().any(|effect| matches!(
            effect,
            RecordedFrameElement::Effect {
                phase: FramePhase::UnderWindow,
                element: EffectElement::WindowShadow { alpha, .. }
            } if *alpha == 90
        )));
        assert!(frame_elements.iter().any(|effect| matches!(
            effect,
            RecordedFrameElement::Effect {
                phase: FramePhase::Overlay,
                element: EffectElement::DimOverlay { clip: overlay_clip, alpha }
            } if *overlay_clip == clip && *alpha == 44
        )));
    }

    #[test]
    fn a_layer_surface_records_client_blur_under_its_texture() {
        use crate::{
            protocol_generated::ZwlrLayerSurfaceV1Id,
            test_support::{resolved_wl_surface, state_for_tests},
            wayland_objects::wl_surface::WlSurface,
        };

        let mut state = state_for_tests();
        state.config.effects.blur.enabled = true;
        let object_id = crate::test_support::insert_root_surface(&mut state, 80);
        let surface = resolved_wl_surface(&state, object_id);
        let snapshot = {
            let wl = state
                .objects
                .try_ref_object_mut::<WlSurface>(object_id)
                .unwrap();
            wl.test_map(crate::state::ObjectId::from(1usize), 8, 9, 20, 10);
            wl.set_layer_surface_impl(crate::clients::Resolved::new(
                crate::clients::ClientId::from_raw(1),
                ZwlrLayerSurfaceV1Id::from(81),
                crate::state::ObjectId::from(81usize),
            ));
            let mut spec = crate::region::RegionSpec::default();
            spec.add_rect(RectI::new(0, 0, 20, 10).unwrap());
            wl.test_set_committed_blur_region(Some(crate::region::RegionValue::from_spec(spec)));
            wl.take_render_state_at(surface, 0, 0).unwrap()
        };
        let client_blur =
            super::client_blur_for_snapshots(&state, std::slice::from_ref(&snapshot), None);
        let bounds = RectI::new(8, 9, 20, 10).unwrap();
        let items = vec![SceneItem {
            state: SceneItemState {
                key: SceneItemKey::Surface(surface),
                surface_key: Some(surface),
                content_key: SceneItemContentKey::NamedCursor(
                    crate::cursor::CursorImageContentKey { width: 1, height: 2, fingerprint: 3 },
                ),
                bounds,
                tex_transform: transform::Mat3::identity(),
                alpha: u8::MAX,
                alpha_multiplier: u32::MAX,
                mask: SceneItemMask::None,
                color_description_id: 0,
                render_intent: crate::color::RenderIntent::Perceptual,
                representation: crate::color::ColorRepresentation::default(),
                anr_dim: false,
            },
            mask: SceneItemMask::None,
            texture: crate::render::inert_texture(),
            damage: DamageRegion::from_rect(bounds),
            sample_damage_padding: 0,
            state_has_alpha: false,
            alpha: u8::MAX,
            alpha_multiplier: u32::MAX,
            opaque_region: DamageRegion::new(),
            opaque: false,
            sync: crate::sync::SurfaceSyncState::default(),
            scanout_buffer: None,
            overlay_buffer: None,
            color: None,
            scanout_candidate: false,
            content_revision: 0,
            presentation_feedbacks: Vec::new(),
            release_token: None,
        }];
        let mut frame_elements = Vec::new();
        super::push_scene_items_with_client_blur(
            &mut frame_elements,
            &items,
            0..items.len(),
            &client_blur,
            None,
        );
        let recipe = build_output_frame_recipe(&items, &frame_elements, None, &[]);
        match &recipe.elements[0] {
            crate::render::FrameElement::Effect {
                phase: FramePhase::UnderWindow,
                element: EffectElement::SurfaceBlurBackdrop { region, style, alpha },
            } => {
                assert_eq!(region.rects.as_ref(), &[bounds]);
                assert_eq!(*style, BlurVisualStyle { radius: 12, passes: 2 });
                assert_eq!(*alpha, 255);
            }
            other => panic!("blur should lead the recipe, got {other:?}"),
        }
        assert!(matches!(
            recipe.elements[1],
            crate::render::FrameElement::Texture { phase: FramePhase::Content, .. }
        ));

        state.config.effects.blur.enabled = false;
        let disabled =
            super::client_blur_for_snapshots(&state, std::slice::from_ref(&snapshot), None);
        assert!(disabled.is_empty());
        let mut bare = Vec::new();
        super::push_scene_items_with_client_blur(&mut bare, &items, 0..1, &disabled, None);
        let bare = build_output_frame_recipe(&items, &bare, None, &[]);
        assert_eq!(bare.elements.len(), 1);
        assert!(matches!(
            bare.elements[0],
            crate::render::FrameElement::Texture { phase: FramePhase::Content, .. }
        ));
    }

    fn cursor_scene_item(bounds: RectI) -> SceneItem {
        SceneItem {
            state: SceneItemState {
                key: SceneItemKey::Cursor,
                surface_key: None,
                content_key: SceneItemContentKey::NamedCursor(
                    crate::cursor::CursorImageContentKey { width: 1, height: 1, fingerprint: 1 },
                ),
                bounds,
                tex_transform: transform::Mat3::identity(),
                alpha: u8::MAX,
                alpha_multiplier: u32::MAX,
                mask: SceneItemMask::None,
                color_description_id: 0,
                render_intent: crate::color::RenderIntent::Perceptual,
                representation: crate::color::ColorRepresentation::default(),
                anr_dim: false,
            },
            mask: SceneItemMask::None,
            texture: crate::render::inert_texture(),
            damage: DamageRegion::from_rect(bounds),
            sample_damage_padding: 0,
            state_has_alpha: true,
            alpha: u8::MAX,
            alpha_multiplier: u32::MAX,
            opaque_region: DamageRegion::new(),
            opaque: false,
            sync: crate::sync::SurfaceSyncState::default(),
            scanout_buffer: None,
            overlay_buffer: None,
            color: None,
            scanout_candidate: false,
            content_revision: 0,
            presentation_feedbacks: Vec::new(),
            release_token: None,
        }
    }

    #[test]
    fn output_encoding_converts_border_and_shadow_and_leaves_surfaces_untagged() {
        use crate::{
            color::{
                hdr::{prepare, DisplayHdr, HdrRequest, REFERENCE_WHITE},
                ColorManager, ColorTransform, Primaries, RenderIntent, TransferFunction,
            },
            config::{
                OutputColorConfig, OutputColorMode, OutputColorPrimaries, OutputColorTransfer,
                RgbaColor,
            },
            state::output_image_description,
        };

        let manager = ColorManager::new();
        let (wide, fell_back) = output_image_description(
            &manager,
            OutputColorConfig {
                tf: OutputColorTransfer::Gamma22,
                primaries: OutputColorPrimaries::Edid,
                ..OutputColorConfig::DEFAULT
            },
            Some(crate::state::EdidChromaticities {
                red: Primaries::DISPLAY_P3.r,
                green: Primaries::DISPLAY_P3.g,
                blue: Primaries::DISPLAY_P3.b,
                white: Primaries::DISPLAY_P3.w,
            }),
            None,
        );
        assert!(!fell_back);
        assert_eq!(wide.transfer_function(), TransferFunction::Gamma22);
        let transform =
            ColorTransform::between(&manager.srgb_gamma22(), &wide, RenderIntent::Perceptual)
                .transform()
                .unwrap();
        let border: EffectColor = RgbaColor::new(220, 40, 90, 255).into();
        let shadow: EffectColor = RgbaColor::new(10, 20, 30, 180).into();
        let clip = RootSurfaceClip::new(
            RectI::new(0, 0, 80, 60).unwrap(),
            0,
            crate::config::RoundingPower::DEFAULT,
        );
        let bounds = RectI::new(0, 0, 80, 60).unwrap();
        let items = vec![cursor_scene_item(bounds)];
        let frame_elements = vec![
            RecordedFrameElement::Effect {
                phase: FramePhase::UnderWindow,
                element: EffectElement::WindowShadow {
                    clip,
                    style: ShadowVisualStyle {
                        radius: 8,
                        offset_x: 0,
                        offset_y: 2,
                        color: shadow,
                        power: crate::config::ShadowPower::DEFAULT,
                    },
                    alpha: u8::MAX,
                },
            },
            RecordedFrameElement::Texture { phase: FramePhase::Content, item_index: 0 },
            RecordedFrameElement::Effect {
                phase: FramePhase::OverWindow,
                element: EffectElement::WindowBorder {
                    ring: crate::render::RoundedRing { outer: clip, inner: clip },
                    gradient: BorderGradient {
                        start_color: border,
                        end_color: border,
                        angle_degrees: 0,
                    },
                    alpha: u8::MAX,
                },
            },
            RecordedFrameElement::Effect {
                phase: FramePhase::Overlay,
                element: EffectElement::DimOverlay { clip, alpha: 40 },
            },
        ];
        let identity = build_output_frame_recipe(&items, &frame_elements, None, &[]);
        let converted = build_output_frame_recipe(&items, &frame_elements, Some(transform), &[]);
        let expected_border = map_effect_color(border, transform);
        let expected_shadow = map_effect_color(shadow, transform);
        assert_ne!(expected_border, border);
        assert_ne!(expected_shadow, shadow);
        match &converted.elements[0] {
            crate::render::FrameElement::Effect {
                element: EffectElement::WindowShadow { style, .. },
                ..
            } => assert_eq!(style.color, expected_shadow),
            other => panic!("shadow element changed shape: {other:?}"),
        }
        match &converted.elements[1] {
            crate::render::FrameElement::Texture { element, .. } => {
                assert!(element.color.is_none())
            }
            other => panic!("surface element changed shape: {other:?}"),
        }
        match &converted.elements[2] {
            crate::render::FrameElement::Effect {
                element: EffectElement::WindowBorder { gradient, .. },
                ..
            } => {
                assert_eq!(gradient.start_color, expected_border);
                assert_eq!(gradient.end_color, expected_border);
            }
            other => panic!("border element changed shape: {other:?}"),
        }
        match (&identity.elements[3], &converted.elements[3]) {
            (
                crate::render::FrameElement::Effect {
                    element: EffectElement::DimOverlay { clip: left, alpha: left_alpha },
                    ..
                },
                crate::render::FrameElement::Effect {
                    element: EffectElement::DimOverlay { clip: right, alpha: right_alpha },
                    ..
                },
            ) => {
                assert_eq!(left, right);
                assert_eq!(left_alpha, right_alpha);
            }
            _ => panic!("dim overlay was rewritten"),
        }

        let mut display = DisplayHdr::unsupported();
        display.pq = true;
        display.bt2020_rgb = true;
        display.has_kms_properties = true;
        display.max_luminance = Some(800.0);
        let volume = prepare(
            HdrRequest {
                white: REFERENCE_WHITE,
                min_luminance: None,
                max_luminance: None,
                max_fall: None,
            },
            display,
        )
        .unwrap();
        let hdr_config =
            OutputColorConfig { mode: OutputColorMode::Hdr, ..OutputColorConfig::DEFAULT };
        let (hdr_output, hdr_fell_back) =
            output_image_description(&manager, hdr_config, None, Some(&volume));
        assert!(!hdr_fell_back);
        let hdr_transform =
            ColorTransform::between(&manager.srgb_gamma22(), &hdr_output, RenderIntent::Perceptual)
                .transform()
                .unwrap();
        let dark_border: EffectColor = RgbaColor::new(1, 2, 3, 255).into();
        let hdr_elements = vec![RecordedFrameElement::Effect {
            phase: FramePhase::OverWindow,
            element: EffectElement::WindowBorder {
                ring: crate::render::RoundedRing { outer: clip, inner: clip },
                gradient: BorderGradient {
                    start_color: dark_border,
                    end_color: dark_border,
                    angle_degrees: 0,
                },
                alpha: u8::MAX,
            },
        }];
        let hdr_converted = build_output_frame_recipe(&[], &hdr_elements, Some(hdr_transform), &[]);
        let crate::render::FrameElement::Effect {
            element: EffectElement::WindowBorder { gradient, .. },
            ..
        } = &hdr_converted.elements[0]
        else {
            panic!("expected border element");
        };
        assert_eq!(gradient.start_color, map_effect_color(dark_border, hdr_transform));
        assert!(gradient.start_color.r > 0.0);
        assert!(
            (gradient.start_color.r * 255.0 - (gradient.start_color.r * 255.0).round()).abs()
                > 1e-3,
            "PQ border color should preserve sub-8-bit precision, got {:?}",
            gradient.start_color
        );
    }

    #[test]
    fn named_cursor_plane_declined_and_software_cursor_gets_color_transform_on_hdr_output() {
        use crate::{
            clients::ClientId,
            color::hdr::{prepare, DisplayHdr, HdrRequest, REFERENCE_WHITE},
            config::{OutputColorConfig, OutputColorMode},
            cursor::CursorImage,
            seats::SeatId,
            state::output_image_description,
            test_support::{state_for_tests, test_output_drm0_wh},
        };

        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output_drm0_wh(800, 600));
        let cursor_size = state.seats[SeatId::SEAT0].theme_cursor_size() as i32;
        let image = CursorImage::new(
            "default".to_string(),
            cursor_size,
            cursor_size,
            1,
            1,
            16,
            vec![0xff; (cursor_size * cursor_size * 4) as usize],
        );
        let content_key = image.content_key();
        state.seats[SeatId::SEAT0].test_cache_cursor_icon("default", image);
        assert!(state.seats[SeatId::SEAT0].set_named_cursor(ClientId::from_raw(1), &["default"]));

        assert!(
            super::build_cursor_plane_request(&mut state, SeatId::SEAT0, output_id, 0).is_some()
        );

        let mut display = DisplayHdr::unsupported();
        display.pq = true;
        display.bt2020_rgb = true;
        display.has_kms_properties = true;
        display.max_luminance = Some(800.0);
        let volume = prepare(
            HdrRequest {
                white: REFERENCE_WHITE,
                min_luminance: None,
                max_luminance: None,
                max_fall: None,
            },
            display,
        )
        .unwrap();
        let hdr_config =
            OutputColorConfig { mode: OutputColorMode::Hdr, ..OutputColorConfig::DEFAULT };
        let (hdr_output, hdr_fell_back) =
            output_image_description(&state.color_manager, hdr_config, None, Some(&volume));
        assert!(!hdr_fell_back);
        state.outputs.get_mut(output_id).color_description = std::rc::Rc::clone(&hdr_output);

        assert!(
            super::build_cursor_plane_request(&mut state, SeatId::SEAT0, output_id, 0).is_none()
        );

        let srgb_id = state.color_manager.srgb_gamma22().id();
        let color = super::srgb_output_color(&state, &hdr_output, None)
            .transform()
            .map(std::rc::Rc::new);
        assert!(color.is_some());
        let item = super::named_cursor_scene_item(
            crate::render::inert_texture(),
            content_key,
            RectI::new(10, 20, cursor_size, cursor_size).unwrap(),
            srgb_id,
            color,
        );
        assert!(item.color.is_some());
        assert_eq!(item.state.color_description_id, srgb_id);
    }

    #[test]
    fn lock_blank_and_output_clear_color_convert_from_srgb_on_hdr_output() {
        use crate::{
            color::hdr::{prepare, DisplayHdr, HdrRequest, REFERENCE_WHITE},
            config::{OutputColorConfig, OutputColorMode},
            render::{mock::MockRenderer, OUTPUT_BACKGROUND},
            state::output_image_description,
            test_support::state_for_tests,
        };

        let state = state_for_tests();
        let mut display = DisplayHdr::unsupported();
        display.pq = true;
        display.bt2020_rgb = true;
        display.has_kms_properties = true;
        display.max_luminance = Some(800.0);
        let volume = prepare(
            HdrRequest {
                white: REFERENCE_WHITE,
                min_luminance: None,
                max_luminance: None,
                max_fall: None,
            },
            display,
        )
        .unwrap();
        let hdr_config =
            OutputColorConfig { mode: OutputColorMode::Hdr, ..OutputColorConfig::DEFAULT };
        let (hdr_output, hdr_fell_back) =
            output_image_description(&state.color_manager, hdr_config, None, Some(&volume));
        assert!(!hdr_fell_back);

        let srgb_id = state.color_manager.srgb_gamma22().id();
        let transform = super::srgb_output_color(&state, &hdr_output, None)
            .transform()
            .unwrap();
        let mut renderer = MockRenderer::default();
        let mut single_pixel = crate::render::single_pixel::SinglePixelTextures::default();
        let item = super::lock_blank_item(
            &mut single_pixel,
            &mut renderer,
            RectI::new(0, 0, 800, 600).unwrap(),
            false,
            srgb_id,
            Some(std::rc::Rc::new(transform)),
        )
        .expect("lock blank item");
        assert!(item.color.is_some());
        assert_eq!(item.state.color_description_id, srgb_id);

        assert_eq!(super::output_clear_color(None), OUTPUT_BACKGROUND);
        let pq_clear = super::output_clear_color(Some(transform));
        assert_eq!(pq_clear[3], 1.0);
        assert!(pq_clear[0] > 0.0 && pq_clear[0] <= 1.0);
        assert!((pq_clear[0] - OUTPUT_BACKGROUND[0]).abs() > 1e-2);
        assert!((pq_clear[1] - OUTPUT_BACKGROUND[1]).abs() > 1e-2);
        assert!((pq_clear[2] - OUTPUT_BACKGROUND[2]).abs() > 1e-2);
    }

    #[test]
    fn shader_night_light_fallback_applies_only_when_ctm_unsupported() {
        use crate::{
            render::OUTPUT_BACKGROUND,
            test_support::{state_for_tests, test_output_drm0_wh},
        };

        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output_drm0_wh(800, 600));
        state.night_light.enabled = true;
        state.night_light.temperature = 3_500;

        // Non-CTM output gets the shader fallback matrix and a tinted effect/clear color.
        state.outputs.get_mut(output_id).ctm_supported = false;
        assert!(super::output_shader_night_light_matrix(&state, output_id).is_some());
        let effect = super::effect_color_transform(&state, output_id);
        assert!(effect.is_some());
        let clear = super::output_clear_color(effect);
        assert_ne!(clear, OUTPUT_BACKGROUND);
        assert!(clear[2] < OUTPUT_BACKGROUND[2]);

        // CTM-supported SDR output stays off the shader path (hardware CTM handles it).
        state.outputs.get_mut(output_id).ctm_supported = true;
        assert!(super::output_shader_night_light_matrix(&state, output_id).is_none());
        assert!(super::effect_color_transform(&state, output_id).is_none());
    }

    #[test]
    fn lock_blank_item_reuses_single_pixel_texture_and_emits_transition_only_damage() {
        use {
            crate::render::{mock::MockRenderer, single_pixel::SinglePixelTextures},
            std::rc::Rc,
        };

        let bounds = RectI::new(0, 0, 800, 600).unwrap();
        let resized = RectI::new(0, 0, 1024, 768).unwrap();
        let output_bounds = RectI::new(0, 0, 1920, 1080).unwrap();
        let mut renderer = MockRenderer::default();
        let mut single_pixel = SinglePixelTextures::default();

        let black_1 =
            super::lock_blank_item(&mut single_pixel, &mut renderer, bounds, false, 1, None)
                .expect("black lock blank 1");
        let black_2 =
            super::lock_blank_item(&mut single_pixel, &mut renderer, bounds, false, 1, None)
                .expect("black lock blank 2");
        assert!(Rc::ptr_eq(&black_1.texture, &black_2.texture));
        assert_eq!(renderer.shm_import_count(), 1);
        assert!(black_1.damage.is_empty());
        assert!(black_2.damage.is_empty());

        let red = super::lock_blank_item(&mut single_pixel, &mut renderer, bounds, true, 1, None)
            .expect("red lock blank");
        assert!(!Rc::ptr_eq(&black_1.texture, &red.texture));
        assert_eq!(renderer.shm_import_count(), 2);
        assert!(red.damage.is_empty());

        let enter_damage = super::render_planner::scene_change_damage(
            output_bounds,
            std::slice::from_ref(&black_1),
            &[],
            &[],
            &[],
            false,
        );
        assert_eq!(enter_damage, DamageRegion::from_rect(output_bounds));

        let steady_damage = super::render_planner::scene_change_damage(
            output_bounds,
            std::slice::from_ref(&black_2),
            std::slice::from_ref(&black_1.state),
            &[],
            &[],
            false,
        );
        assert!(steady_damage.is_empty());

        let red_damage = super::render_planner::scene_change_damage(
            output_bounds,
            std::slice::from_ref(&red),
            std::slice::from_ref(&black_1.state),
            &[],
            &[],
            false,
        );
        assert_eq!(red_damage, DamageRegion::from_rect(bounds));

        let resized_blank =
            super::lock_blank_item(&mut single_pixel, &mut renderer, resized, false, 1, None)
                .expect("resized lock blank");
        let resize_damage = super::render_planner::scene_change_damage(
            output_bounds,
            std::slice::from_ref(&resized_blank),
            std::slice::from_ref(&black_1.state),
            &[],
            &[],
            false,
        );
        assert!(resize_damage.covers_rect(resized));
        assert_eq!(resize_damage.extents(), Some(resized));
    }

    #[test]
    fn import_client_texture_parts_uses_shm_cache_and_partial_damage_via_mock_renderer() {
        use {
            crate::{
                clients::RawEvent,
                dmabuf::DmaBufId,
                protocol_generated::{WlBufferId, WlSurfaceId},
                render::{mock::MockRenderer, single_pixel::SinglePixelTextures, Renderer},
                test_support::{
                    raw_request_from_event, state_for_tests, test_client_and_dispatcher,
                },
                wayland_objects::{
                    wl_buffer::{NewWlBufferParams, WlBuffer},
                    wl_shm_pool::shared_memory_from_bytes,
                    wl_surface::WlSurface,
                },
            },
            std::rc::Rc,
        };

        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let surface_id = WlSurfaceId::from(10);
        let (surface, _) =
            client.insert_object(&mut state, WlSurface::new(surface_id, client.client_id(), 6));
        let surface_object_id = surface.object_id();

        let insert_client_shm_buffer =
            |client: &mut crate::clients::Client, state: &mut crate::state::State, id: u32| {
                let buf_id = WlBufferId::from(id);
                let pixels = vec![0u8; 64 * 48 * 4];
                let (resolved, _) = client.insert_object(
                    state,
                    WlBuffer::new(NewWlBufferParams {
                        id: buf_id,
                        offset: 0,
                        width: 64,
                        height: 48,
                        stride: 64 * 4,
                        format: &super::ARGB8888,
                        mem: shared_memory_from_bytes(&pixels),
                    })
                    .unwrap(),
                );
                (buf_id, resolved.object_id())
            };
        let (buf1_id, buf1_obj) = insert_client_shm_buffer(&mut client, &mut state, 101);
        let (buf2_id, buf2_obj) = insert_client_shm_buffer(&mut client, &mut state, 102);

        let send_attach_and_commit =
            |client: &mut crate::clients::Client,
             state: &mut crate::state::State,
             dispatcher: &mut crate::runner::Dispatcher,
             buf_id: WlBufferId,
             damage_rect: Option<RectI>| {
                let mut client_dispatcher = client.test_dispatcher(dispatcher);
                client_dispatcher.set_requester_object_id_for_tests(surface_id.into());
                let mut attach = RawEvent::new(surface_id.into(), 1, 3);
                attach.id(buf_id);
                attach.int(0);
                attach.int(0);
                client
                    .dispatch_request_for_tests(
                        surface_id,
                        state,
                        raw_request_from_event(attach),
                        &mut client_dispatcher,
                    )
                    .unwrap();

                if let Some(rect) = damage_rect {
                    let mut dmg = RawEvent::new(surface_id.into(), 9, 4);
                    dmg.int(rect.x);
                    dmg.int(rect.y);
                    dmg.int(rect.width);
                    dmg.int(rect.height);
                    client
                        .dispatch_request_for_tests(
                            surface_id,
                            state,
                            raw_request_from_event(dmg),
                            &mut client_dispatcher,
                        )
                        .unwrap();
                }

                let commit = RawEvent::new(surface_id.into(), 6, 0);
                client
                    .dispatch_request_for_tests(
                        surface_id,
                        state,
                        raw_request_from_event(commit),
                        &mut client_dispatcher,
                    )
                    .unwrap();
            };

        let mut renderer = MockRenderer::default();
        let mut single_pixel = SinglePixelTextures::default();

        // 1. Initial SHM commit -> Full upload.
        send_attach_and_commit(&mut client, &mut state, &mut dispatcher, buf1_id, None);
        let tex1 = {
            let wl = state
                .objects
                .try_ref_object::<WlSurface>(surface_object_id)
                .unwrap();
            let buf = state
                .objects
                .try_ref_object::<crate::wayland_objects::wl_buffer::WlBuffer>(buf1_obj)
                .unwrap()
                .content()
                .clone();
            super::import_client_texture_parts(&mut single_pixel, &mut renderer, &buf, Some(wl))
                .expect("initial shm import")
        };
        let key = surface.rref(&state).shm_texture_key();

        // 2. Partial SHM commit on second buffer -> Partial([rect]) reusing cached texture.
        let partial = RectI::new(4, 8, 16, 12).unwrap();
        send_attach_and_commit(&mut client, &mut state, &mut dispatcher, buf2_id, Some(partial));
        let tex2 = {
            let wl = state
                .objects
                .try_ref_object::<WlSurface>(surface_object_id)
                .unwrap();
            let buf = state
                .objects
                .try_ref_object::<crate::wayland_objects::wl_buffer::WlBuffer>(buf2_obj)
                .unwrap()
                .content()
                .clone();
            super::import_client_texture_parts(&mut single_pixel, &mut renderer, &buf, Some(wl))
                .expect("partial shm import")
        };
        assert!(Rc::ptr_eq(&tex1, &tex2));

        // 3. Re-render with no new commit -> None reusing cached texture.
        let tex3 = {
            let wl = state
                .objects
                .try_ref_object::<WlSurface>(surface_object_id)
                .unwrap();
            let buf = state
                .objects
                .try_ref_object::<crate::wayland_objects::wl_buffer::WlBuffer>(buf2_obj)
                .unwrap()
                .content()
                .clone();
            super::import_client_texture_parts(&mut single_pixel, &mut renderer, &buf, Some(wl))
                .expect("unchanged shm import")
        };
        assert!(Rc::ptr_eq(&tex1, &tex3));

        assert_eq!(renderer.shm_upload_log(), &[(key, 1, usize::MAX), (key, 2, 1), (key, 2, 0)]);
        assert_eq!(renderer.shm_import_count(), 1);

        // 4. Invalidation hooks record and drop cached SHM entry.
        let dmabuf_id = DmaBufId::next();
        renderer.invalidate_shm(key);
        renderer.invalidate_dmabuf(dmabuf_id);
        assert_eq!(renderer.shm_invalidations(), &[key]);
        assert_eq!(renderer.dmabuf_invalidations(), &[dmabuf_id]);
        assert_eq!(renderer.cached_shm_revision(key), None);
    }

    #[test]
    fn occluded_parent_snapshot_skips_texture_import_when_covered_by_opaque_subsurface() {
        use crate::{
            clients::{ClientId, Resolved},
            state::ObjectId,
            wayland_objects::wl_surface::WlSurface,
        };

        let mut state = crate::test_support::state_for_tests();
        let make_surface_snapshot = |state: &mut crate::state::State,
                                     wl_raw: u32,
                                     buf_obj_raw: usize,
                                     bounds: RectI,
                                     opaque_region: DamageRegion,
                                     alpha_multiplier: u32| {
            let obj_id = state.insert_object(WlSurface::new(
                crate::protocol_generated::WlSurfaceId::from(wl_raw),
                ClientId::from_raw(1),
                6,
            ));
            let key = Resolved::new(
                ClientId::from_raw(1),
                crate::protocol_generated::WlSurfaceId::from(wl_raw),
                obj_id,
            );
            state
                .objects
                .try_ref_object_mut::<WlSurface>(obj_id)
                .unwrap()
                .test_map(
                    ObjectId::from(buf_obj_raw),
                    bounds.x,
                    bounds.y,
                    bounds.width,
                    bounds.height,
                );
            let mut snaps = Vec::new();
            super::collect_surface_snapshots(state, key, 0, 0, true, &mut snaps);
            let mut snap = snaps.pop().expect("mapped snapshot");
            snap.opaque_region = opaque_region;
            snap.alpha_multiplier = alpha_multiplier;
            (key, snap)
        };

        let output_bounds = RectI::new(0, 0, 1920, 1080).unwrap();
        let full_bounds = RectI::new(100, 100, 800, 600).unwrap();
        let (_, parent) = make_surface_snapshot(
            &mut state,
            10,
            100,
            full_bounds,
            DamageRegion::from_rect(full_bounds),
            u32::MAX,
        );
        let (sub_key, opaque_sub) = make_surface_snapshot(
            &mut state,
            11,
            101,
            full_bounds,
            DamageRegion::from_rect(full_bounds),
            u32::MAX,
        );

        // 1. Parent completely covered by opaque subsurface -> parent is occluded.
        let snapshots = vec![parent.clone(), opaque_sub.clone()];
        assert_eq!(
            super::occluded_snapshot_indices(&snapshots, output_bounds, None),
            vec![true, false]
        );

        let mut items = Vec::new();
        let mut import_calls = 0usize;
        super::push_scene_items_from_snapshots_with(
            &mut items,
            &mut state.objects,
            output_bounds,
            snapshots,
            false,
            None,
            false,
            128, // Even during fade (alpha < 255), intra-window occlusion skips parent upload.
            None,
            crate::state::FractionalScale::ONE,
            crate::state::FractionalScale::ONE,
            None,
            false,
            None,
            false,
            false,
            |_| None,
            |_, _| {
                import_calls += 1;
                Some(crate::render::inert_texture())
            },
            |_| false,
            |_| false,
            false,
        );
        assert_eq!(import_calls, 1);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].state.surface_key, Some(sub_key));

        // 2. Translucent subsurface (empty opaque_region) does NOT occlude parent.
        let mut translucent_sub = opaque_sub.clone();
        translucent_sub.opaque_region = DamageRegion::new();
        assert_eq!(
            super::occluded_snapshot_indices(
                &[parent.clone(), translucent_sub],
                output_bounds,
                None
            ),
            vec![false, false]
        );

        // 3. Subsurface with alpha_multiplier < u32::MAX does NOT occlude parent.
        let mut faded_sub = opaque_sub.clone();
        faded_sub.alpha_multiplier = u32::MAX / 2;
        assert_eq!(
            super::occluded_snapshot_indices(&[parent.clone(), faded_sub], output_bounds, None),
            vec![false, false]
        );

        // 4. Smaller opaque subsurface does NOT fully occlude parent.
        let smaller = RectI::new(100, 100, 400, 600).unwrap();
        let (_, partial_sub) = make_surface_snapshot(
            &mut state,
            12,
            102,
            smaller,
            DamageRegion::from_rect(smaller),
            u32::MAX,
        );
        assert_eq!(
            super::occluded_snapshot_indices(&[parent, partial_sub], output_bounds, None),
            vec![false, false]
        );
    }

    #[test]
    fn ordered_frame_recipe_preserves_window_local_phase_order() {
        let bounds_a = RectI::new(10, 20, 80, 60).unwrap();
        let bounds_b = RectI::new(40, 50, 90, 70).unwrap();
        let clip = RootSurfaceClip::new(
            RectI::new(8, 16, 96, 78).unwrap(),
            10,
            crate::config::RoundingPower::DEFAULT,
        );
        let items = vec![
            SceneItem {
                state: SceneItemState {
                    key: SceneItemKey::Cursor,
                    surface_key: None,
                    content_key: SceneItemContentKey::NamedCursor(
                        crate::cursor::CursorImageContentKey {
                            width: 1,
                            height: 1,
                            fingerprint: 1,
                        },
                    ),
                    bounds: bounds_a,
                    tex_transform: transform::Mat3::identity(),
                    alpha: u8::MAX,
                    alpha_multiplier: u32::MAX,
                    mask: SceneItemMask::None,
                    color_description_id: 0,
                    render_intent: crate::color::RenderIntent::Perceptual,
                    representation: crate::color::ColorRepresentation::default(),
                    anr_dim: false,
                },
                mask: SceneItemMask::None,
                texture: crate::render::inert_texture(),
                damage: DamageRegion::from_rect(bounds_a),
                sample_damage_padding: 0,
                state_has_alpha: true,
                alpha: u8::MAX,
                alpha_multiplier: u32::MAX,
                opaque_region: DamageRegion::new(),
                opaque: false,
                sync: crate::sync::SurfaceSyncState::default(),
                scanout_buffer: None,
                overlay_buffer: None,
                color: None,
                scanout_candidate: false,
                content_revision: 0,
                presentation_feedbacks: Vec::new(),
                release_token: None,
            },
            SceneItem {
                state: SceneItemState {
                    key: SceneItemKey::Cursor,
                    surface_key: None,
                    content_key: SceneItemContentKey::NamedCursor(
                        crate::cursor::CursorImageContentKey {
                            width: 2,
                            height: 2,
                            fingerprint: 2,
                        },
                    ),
                    bounds: bounds_b,
                    tex_transform: transform::Mat3::identity(),
                    alpha: u8::MAX,
                    alpha_multiplier: u32::MAX,
                    mask: SceneItemMask::None,
                    color_description_id: 0,
                    render_intent: crate::color::RenderIntent::Perceptual,
                    representation: crate::color::ColorRepresentation::default(),
                    anr_dim: false,
                },
                mask: SceneItemMask::None,
                texture: crate::render::inert_texture(),
                damage: DamageRegion::from_rect(bounds_b),
                sample_damage_padding: 0,
                state_has_alpha: true,
                alpha: u8::MAX,
                alpha_multiplier: u32::MAX,
                opaque_region: DamageRegion::new(),
                opaque: false,
                sync: crate::sync::SurfaceSyncState::default(),
                scanout_buffer: None,
                overlay_buffer: None,
                color: None,
                scanout_candidate: false,
                content_revision: 0,
                presentation_feedbacks: Vec::new(),
                release_token: None,
            },
        ];
        let frame_elements = vec![
            RecordedFrameElement::Effect {
                phase: FramePhase::UnderWindow,
                element: EffectElement::WindowShadow {
                    clip,
                    style: ShadowVisualStyle {
                        radius: 12,
                        offset_x: 0,
                        offset_y: 4,
                        color: crate::config::RgbaColor::new(0, 0, 0, 100).into(),
                        power: crate::config::ShadowPower::DEFAULT,
                    },
                    alpha: 120,
                },
            },
            RecordedFrameElement::Texture { phase: FramePhase::Content, item_index: 0 },
            RecordedFrameElement::Effect {
                phase: FramePhase::OverWindow,
                element: EffectElement::WindowBorder {
                    ring: rounded_ring(
                        clip.outer_rect,
                        RectI::new(14, 22, 72, 54).unwrap(),
                        10,
                        0,
                        clip.rounding_power,
                    ),
                    gradient: BorderGradient {
                        start_color: crate::config::RgbaColor::new(1, 2, 3, 4).into(),
                        end_color: crate::config::RgbaColor::new(5, 6, 7, 8).into(),
                        angle_degrees: 0,
                    },
                    alpha: 200,
                },
            },
            RecordedFrameElement::Texture { phase: FramePhase::Content, item_index: 1 },
        ];

        let recipe = build_output_frame_recipe(&items, &frame_elements, None, &[]);

        assert!(matches!(
            recipe.elements[0],
            crate::render::FrameElement::Effect { phase: FramePhase::UnderWindow, .. }
        ));
        assert!(matches!(
            recipe.elements[1],
            crate::render::FrameElement::Texture { phase: FramePhase::Content, .. }
        ));
        assert!(matches!(
            recipe.elements[2],
            crate::render::FrameElement::Effect { phase: FramePhase::OverWindow, .. }
        ));
        assert!(matches!(
            recipe.elements[3],
            crate::render::FrameElement::Texture { phase: FramePhase::Content, .. }
        ));
    }

    #[test]
    fn translate_recorded_frame_elements_moves_effect_geometry_to_output_local_space() {
        let clip = RootSurfaceClip::new(
            RectI::new(308, 216, 96, 78).unwrap(),
            10,
            crate::config::RoundingPower::DEFAULT,
        );
        let mut frame_elements = vec![
            RecordedFrameElement::Effect {
                phase: FramePhase::UnderWindow,
                element: EffectElement::WindowBlurBackdrop {
                    ring: rounded_ring(
                        clip.outer_rect,
                        RectI::new(314, 222, 84, 66).unwrap(),
                        10,
                        0,
                        clip.rounding_power,
                    ),
                    style: BlurVisualStyle { radius: 12, passes: 2 },
                    alpha: 180,
                },
            },
            RecordedFrameElement::Effect {
                phase: FramePhase::OverWindow,
                element: EffectElement::WindowBorder {
                    ring: rounded_ring(
                        clip.outer_rect,
                        RectI::new(314, 222, 84, 66).unwrap(),
                        10,
                        0,
                        clip.rounding_power,
                    ),
                    gradient: BorderGradient {
                        start_color: crate::config::RgbaColor::new(1, 2, 3, 4).into(),
                        end_color: crate::config::RgbaColor::new(5, 6, 7, 8).into(),
                        angle_degrees: 45,
                    },
                    alpha: 220,
                },
            },
            RecordedFrameElement::Effect {
                phase: FramePhase::UnderWindow,
                element: EffectElement::WindowShadow {
                    clip,
                    style: ShadowVisualStyle {
                        radius: 16,
                        offset_x: 2,
                        offset_y: 6,
                        color: crate::config::RgbaColor::new(0, 0, 0, 120).into(),
                        power: crate::config::ShadowPower::DEFAULT,
                    },
                    alpha: 120,
                },
            },
            RecordedFrameElement::Effect {
                phase: FramePhase::Overlay,
                element: EffectElement::DimOverlay { clip, alpha: 40 },
            },
        ];

        translate_recorded_frame_elements(&mut frame_elements, -300, -200);

        assert!(matches!(
            frame_elements[0],
            RecordedFrameElement::Effect {
                element: EffectElement::WindowBlurBackdrop { ring, .. },
                ..
            } if ring.outer.outer_rect == RectI::new(8, 16, 96, 78).unwrap()
                && ring.inner.outer_rect == RectI::new(14, 22, 84, 66).unwrap()
        ));
        assert!(matches!(
            frame_elements[1],
            RecordedFrameElement::Effect {
                element: EffectElement::WindowBorder { ring, .. },
                ..
            } if ring.outer.outer_rect == RectI::new(8, 16, 96, 78).unwrap()
                && ring.inner.outer_rect == RectI::new(14, 22, 84, 66).unwrap()
        ));
        assert!(matches!(
            frame_elements[2],
            RecordedFrameElement::Effect {
                element: EffectElement::WindowShadow { clip, .. },
                ..
            } if clip.outer_rect == RectI::new(8, 16, 96, 78).unwrap()
        ));
        assert!(matches!(
            frame_elements[3],
            RecordedFrameElement::Effect {
                element: EffectElement::DimOverlay { clip, .. },
                ..
            } if clip.outer_rect == RectI::new(8, 16, 96, 78).unwrap()
        ));
    }

    #[test]
    fn output_frame_recipe_preserves_translated_effect_geometry() {
        let item_bounds = RectI::new(14, 22, 84, 66).unwrap();
        let items = vec![SceneItem {
            state: SceneItemState {
                key: SceneItemKey::Cursor,
                surface_key: None,
                content_key: SceneItemContentKey::NamedCursor(
                    crate::cursor::CursorImageContentKey { width: 1, height: 1, fingerprint: 9 },
                ),
                bounds: item_bounds,
                tex_transform: transform::Mat3::identity(),
                alpha: u8::MAX,
                alpha_multiplier: u32::MAX,
                mask: SceneItemMask::None,
                color_description_id: 0,
                render_intent: crate::color::RenderIntent::Perceptual,
                representation: crate::color::ColorRepresentation::default(),
                anr_dim: false,
            },
            mask: SceneItemMask::None,
            texture: crate::render::inert_texture(),
            damage: DamageRegion::from_rect(item_bounds),
            sample_damage_padding: 0,
            state_has_alpha: true,
            alpha: u8::MAX,
            alpha_multiplier: u32::MAX,
            opaque_region: DamageRegion::new(),
            opaque: false,
            sync: crate::sync::SurfaceSyncState::default(),
            scanout_buffer: None,
            overlay_buffer: None,
            color: None,
            scanout_candidate: false,
            content_revision: 0,
            presentation_feedbacks: Vec::new(),
            release_token: None,
        }];
        let mut frame_elements = vec![
            RecordedFrameElement::Effect {
                phase: FramePhase::UnderWindow,
                element: EffectElement::WindowShadow {
                    clip: RootSurfaceClip::new(
                        RectI::new(308, 216, 96, 78).unwrap(),
                        10,
                        crate::config::RoundingPower::DEFAULT,
                    ),
                    style: ShadowVisualStyle {
                        radius: 14,
                        offset_x: 0,
                        offset_y: 4,
                        color: crate::config::RgbaColor::new(0, 0, 0, 100).into(),
                        power: crate::config::ShadowPower::DEFAULT,
                    },
                    alpha: 120,
                },
            },
            RecordedFrameElement::Texture { phase: FramePhase::Content, item_index: 0 },
            RecordedFrameElement::Effect {
                phase: FramePhase::OverWindow,
                element: EffectElement::WindowBorder {
                    ring: rounded_ring(
                        RectI::new(308, 216, 96, 78).unwrap(),
                        RectI::new(314, 222, 84, 66).unwrap(),
                        10,
                        0,
                        crate::config::RoundingPower::DEFAULT,
                    ),
                    gradient: BorderGradient {
                        start_color: crate::config::RgbaColor::new(1, 2, 3, 4).into(),
                        end_color: crate::config::RgbaColor::new(5, 6, 7, 8).into(),
                        angle_degrees: 0,
                    },
                    alpha: 200,
                },
            },
        ];

        translate_recorded_frame_elements(&mut frame_elements, -300, -200);
        let recipe = build_output_frame_recipe(&items, &frame_elements, None, &[]);

        assert!(matches!(
            recipe.elements[0],
            crate::render::FrameElement::Effect {
                phase: FramePhase::UnderWindow,
                element: EffectElement::WindowShadow { clip, .. }
            } if clip.outer_rect == RectI::new(8, 16, 96, 78).unwrap()
        ));
        assert!(matches!(
            recipe.elements[2],
            crate::render::FrameElement::Effect {
                phase: FramePhase::OverWindow,
                element: EffectElement::WindowBorder { ring, .. }
            } if ring.outer.outer_rect == RectI::new(8, 16, 96, 78).unwrap()
                && ring.inner.outer_rect == RectI::new(14, 22, 84, 66).unwrap()
        ));
    }
}

#[cfg(test)]
mod presentation_timing_tests {
    use {
        super::{
            async_fence_plan, async_flip_block_reason, async_flip_is_allowed, async_flip_steps,
            async_page_flip_flags, build_named_cursor_plane_request,
            build_surface_cursor_plane_request, collect_submission_metadata,
            commit_cursor_slot_results, content_type_property_update, content_type_write_plan,
            cursor_allocation_result_accepted, cursor_buffer_allocations,
            cursor_buffer_modifier_accepted, cursor_buffer_row, cursor_dmabuf_retained,
            cursor_fences_for_attempts, cursor_in_fence_value, cursor_plane_commit_dimensions,
            cursor_plane_presentation, cursor_plane_recipe, cursor_plane_supports_requested_cursor,
            cursor_render_sync_mode, cursor_target_damage, cursor_target_size_retained,
            cursor_theme_pixels, cursor_upload_reuses_cached, direct_scanout_blocked,
            dropped_in_fence_wait, einval_counts_as_content_type_rejection,
            find_cursor_slot_index_for_key, flip_watchdog_duration, hdr_property_update,
            import_cursor_render_target, is_transient_modeset_commit_error,
            is_transient_scanout_error, log_async_flip_rejection, mode_blob_replaced,
            opacity_hides_opaque_region, optional_plane_attempts, parse_plane_size_hints,
            pending_modeset_scope, primary_plane_geometry, rejected_explicit_kms_sync,
            render_buffer_commit_flags, render_commit_attempts, render_output_failure_decision,
            render_planner::select_presentation_output_for_scene, request_active_output_for_seat,
            request_output, request_outputs_for_rects, resolve_scanout_acquire_fence,
            restore_plan_frame_callbacks, retired_mode_blob, rgba_to_drm_argb8888,
            scale_scene_items, scanout_sync_is_supported,
            scene_item_requires_compositor_compositing, select_cursor_plane_size,
            select_cursor_upload_slot, select_retired_mode_on_install,
            surface_allows_direct_scanout, surface_frame_callbacks_owned_by_output,
            take_plan_frame_callbacks, take_retired_mode_for_rollback, AsyncFencePlan,
            AsyncFlipBlock, AsyncFlipGate, AsyncFlipStep, CommittedCursor, ContentTypeWrite,
            CursorBufferAllocation, CursorPlaneContentKey, CursorSurfaceContentKey, DrmFd,
            DrmFrameBuffer, Duration, Instant, Modifier, OptionalColorEinval, PendingModesetScope,
            ProgrammedHdr, RecordedCursor, RenderCommitAttempt, RenderFailureAction,
            RenderSyncMode, ScanoutAcquireFence, ScanoutFbCache, ScanoutRejectionBackoff,
            SceneItem, SceneItemContentKey, SceneItemKey, SceneItemMask, SceneItemState,
            SubmissionPresentationFeedback, ARGB8888, CONTENT_TYPE_WRITE_INTERVAL, CURSOR_CLEAR,
            DRM_CONTENT_TYPE_NO_DATA, MODESET_FLIP_WATCHDOG_FLOOR,
        },
        crate::{
            clients::{ClientId, Resolved},
            cursor::{CursorImage, CursorImageContentKey, CursorSurface},
            dmabuf::{DmaBuf, DmaBufId, DmaBufPlane},
            gbm::UseFlags,
            kms::{AtomicCommitFlags, FbId},
            protocol_generated::{WlBufferId, WlSurfaceId, WpPresentationFeedbackId},
            region::{DamageRegion, RectI},
            render::{mock::MockRenderer, FrameElement, RenderCompletion},
            runner::Dispatcher,
            scheduler::{output_scheduler_id, OutputSchedulerAction, RequestFrameReason},
            state::{BackendOutputRef, DrmId, FractionalScale, ObjectId},
            test_support::{state_for_tests, test_output},
            transform::{self, OutputPresentationTransform},
            wayland_objects::{
                wl_buffer::WlBuffer,
                wl_surface::{SurfacePresentationFeedback, WlSurface},
            },
        },
        std::{collections::BTreeSet, os::fd::OwnedFd},
    };

    fn surface_feedback(id: u32, version: u32) -> SurfacePresentationFeedback {
        SurfacePresentationFeedback {
            feedback: crate::clients::Resolved::new(
                ClientId::from_raw(1),
                WpPresentationFeedbackId::from(id),
                crate::state::ObjectId::from(id as usize),
            ),
            version,
            output_id: None,
        }
    }

    fn make_surface_scene_item(
        surface_id: u32,
        bounds: RectI,
        feedbacks: Vec<SurfacePresentationFeedback>,
    ) -> SceneItem {
        let surface_key = Resolved::new(
            ClientId::from_raw(1),
            WlSurfaceId::from(surface_id),
            ObjectId::from(surface_id as usize),
        );
        let buffer = Resolved::new(
            ClientId::from_raw(1),
            WlBufferId::from(surface_id.saturating_add(100)),
            ObjectId::from((surface_id as usize) + 100usize),
        );
        SceneItem {
            state: SceneItemState {
                key: SceneItemKey::Surface(surface_key),
                surface_key: Some(surface_key),
                content_key: SceneItemContentKey::Buffer(buffer),
                bounds,
                tex_transform: transform::Mat3::identity(),
                alpha: u8::MAX,
                alpha_multiplier: u32::MAX,
                mask: SceneItemMask::None,
                color_description_id: 0,
                render_intent: crate::color::RenderIntent::Perceptual,
                representation: crate::color::ColorRepresentation::default(),
                anr_dim: false,
            },
            mask: SceneItemMask::None,
            texture: crate::render::inert_texture(),
            damage: DamageRegion::from_rect(bounds),
            sample_damage_padding: 0,
            state_has_alpha: true,
            alpha: u8::MAX,
            alpha_multiplier: u32::MAX,
            opaque_region: DamageRegion::new(),
            opaque: false,
            sync: crate::sync::SurfaceSyncState::default(),
            scanout_buffer: None,
            overlay_buffer: None,
            color: None,
            scanout_candidate: false,
            content_revision: 0,
            presentation_feedbacks: feedbacks,
            release_token: None,
        }
    }

    #[test]
    fn presentation_flags_do_not_claim_hw_clock() {
        let flags = crate::scheduler::presentation::presentation_feedback_flags(false, true);
        let hw_clock = crate::protocol_generated::wp_presentation_feedback::Kind::HwClock as u32;
        assert_eq!(flags & hw_clock, 0);
    }

    #[test]
    fn presentation_flags_only_add_zero_copy_for_scanout() {
        let base_flags = crate::scheduler::presentation::presentation_feedback_flags(false, true);
        let zero_copy_flags =
            crate::scheduler::presentation::presentation_feedback_flags(true, true);
        let zero_copy = crate::protocol_generated::wp_presentation_feedback::Kind::ZeroCopy as u32;
        assert_eq!(base_flags & zero_copy, 0);
        assert_ne!(zero_copy_flags & zero_copy, 0);
    }

    #[test]
    fn flip_watchdog_duration_respects_modeset_floor() {
        let normal_60hz = flip_watchdog_duration(60_000, false);
        assert!(normal_60hz >= Duration::from_millis(50));
        assert!(normal_60hz < Duration::from_millis(100));

        let modeset_60hz = flip_watchdog_duration(60_000, true);
        assert!(modeset_60hz >= MODESET_FLIP_WATCHDOG_FLOOR);
        assert_eq!(modeset_60hz, Duration::from_millis(2_000));
    }

    #[test]
    fn render_output_failure_decision_maps_device_lost_vs_recoverable() {
        assert_eq!(
            render_output_failure_decision(&crate::render::RendererError::DeviceLost),
            RenderFailureAction::DeviceLostRemoveBackend
        );
        assert_eq!(
            render_output_failure_decision(&crate::render::RendererError::RenderFailed),
            RenderFailureAction::DiscardAndRetry
        );
    }

    #[test]
    fn is_transient_modeset_commit_error_classifies_errno() {
        for errno in [libc::EACCES, libc::EBUSY, libc::EAGAIN, libc::EINTR] {
            let err = std::io::Error::from_raw_os_error(errno);
            assert!(
                is_transient_modeset_commit_error(&err),
                "expected errno {errno} to be transient"
            );
        }
        for errno in [libc::EINVAL, libc::ENOMEM, libc::ENOSPC] {
            let err = std::io::Error::from_raw_os_error(errno);
            assert!(
                !is_transient_modeset_commit_error(&err),
                "expected errno {errno} to be non-transient"
            );
        }
    }

    #[test]
    fn retired_mode_restaging_keeps_live_mode_a_and_drops_intermediate_mode_b() {
        let mut retired_mode: Option<&'static str> = None;

        // A -> B: store live mode_a, nothing to drop immediately.
        let to_drop = select_retired_mode_on_install(&mut retired_mode, "mode_a", |bufs| bufs);
        assert_eq!(to_drop, None);
        assert_eq!(retired_mode, Some("mode_a"));

        // B -> C before B committed: keep mode_a, drop intermediate mode_b.
        let to_drop = select_retired_mode_on_install(&mut retired_mode, "mode_b", |bufs| bufs);
        assert_eq!(to_drop, Some("mode_b"));
        assert_eq!(retired_mode, Some("mode_a"));
    }

    #[test]
    fn rollback_failed_modeset_gates_on_active_crtc_and_staged_mode() {
        let mut retired_mode = Some("mode_a");

        // Inactive CRTC must not roll back and must preserve retired_mode.
        assert_eq!(take_retired_mode_for_rollback(false, false, true, &mut retired_mode), None);
        assert_eq!(retired_mode, Some("mode_a"));

        // Pending staged_mode must not roll back and must preserve retired_mode.
        assert_eq!(take_retired_mode_for_rollback(true, true, true, &mut retired_mode), None);
        assert_eq!(retired_mode, Some("mode_a"));

        // Retired mode without committed geometry must not roll back and must preserve retired_mode.
        assert_eq!(take_retired_mode_for_rollback(true, false, false, &mut retired_mode), None);
        assert_eq!(retired_mode, Some("mode_a"));

        // Active CRTC with no newer staged_mode and committed geometry takes retired_mode for rollback.
        assert_eq!(
            take_retired_mode_for_rollback(true, false, true, &mut retired_mode),
            Some("mode_a")
        );
        assert_eq!(retired_mode, None);
    }

    #[test]
    fn cursor_slot_lookup_reuses_matching_content_key() {
        let key = CursorPlaneContentKey::Named(CursorImageContentKey {
            width: 24,
            height: 24,
            fingerprint: 7,
        });
        assert_eq!(find_cursor_slot_index_for_key([Some(key), None], key), Some(0));
        assert_eq!(find_cursor_slot_index_for_key([None, Some(key)], key), Some(1));
    }

    #[test]
    fn cursor_upload_slot_avoids_displayed_slot_when_possible() {
        assert_eq!(select_cursor_upload_slot(Some(0), [true, true]), Some(1));
        assert_eq!(select_cursor_upload_slot(Some(1), [true, true]), Some(0));
        assert_eq!(select_cursor_upload_slot(None, [true, true]), Some(0));
    }

    #[test]
    fn cursor_plane_commit_dimensions_use_fixed_cursor_size() {
        assert_eq!(cursor_plane_commit_dimensions((64, 32)), (64, 32, 64 << 16, 32 << 16));
    }

    #[test]
    fn parse_plane_size_hints_decodes_pairs_and_skips_zeros() {
        let mut blob = Vec::new();
        blob.extend_from_slice(&32u16.to_ne_bytes());
        blob.extend_from_slice(&32u16.to_ne_bytes());
        blob.extend_from_slice(&0u16.to_ne_bytes());
        blob.extend_from_slice(&64u16.to_ne_bytes());
        blob.extend_from_slice(&64u16.to_ne_bytes());
        blob.extend_from_slice(&0u16.to_ne_bytes());
        blob.extend_from_slice(&128u16.to_ne_bytes());
        blob.extend_from_slice(&256u16.to_ne_bytes());
        blob.extend_from_slice(&[0xAA, 0xBB, 0xCC]);

        assert_eq!(parse_plane_size_hints(&blob), vec![(32, 32), (128, 256)]);
        assert!(parse_plane_size_hints(&[]).is_empty());
        assert!(parse_plane_size_hints(&[1, 2, 3]).is_empty());
    }

    #[test]
    fn select_cursor_plane_size_respects_hints_min_size_and_hidpi_headroom() {
        assert_eq!(select_cursor_plane_size(&[], (256, 256), 1), (256, 256));
        assert_eq!(
            select_cursor_plane_size(&[(64, 64), (128, 128), (256, 256)], (256, 256), 1),
            (256, 256)
        );
        assert_eq!(select_cursor_plane_size(&[(32, 32), (64, 64)], (256, 256), 1), (64, 64));
        assert_eq!(select_cursor_plane_size(&[(16, 16)], (64, 64), 32), (64, 64));
        assert_eq!(select_cursor_plane_size(&[(16, 16)], (16, 16), 32), (32, 32));
        assert_eq!(select_cursor_plane_size(&[(128, 128), (256, 256)], (64, 64), 1), (128, 128));
    }

    fn modifiers(values: &[Modifier]) -> BTreeSet<Modifier> {
        values.iter().copied().collect()
    }

    #[test]
    fn shared_linear_cursor_tries_explicit_modifiers_before_plain() {
        let tiled = Modifier(0x0200_0000_0000_0001);
        let plane = modifiers(&[Modifier::LINEAR, Modifier::INVALID, tiled]);
        let render = [Modifier::LINEAR.0, Modifier::INVALID.0, tiled.0];
        assert_eq!(
            cursor_buffer_allocations(&plane, &render),
            vec![
                CursorBufferAllocation::ExplicitLinear {
                    flags: UseFlags::SCANOUT | UseFlags::RENDERING,
                },
                CursorBufferAllocation::ExplicitLinear { flags: UseFlags::empty() },
                CursorBufferAllocation::PlainLinear,
            ]
        );
        assert!(!cursor_buffer_allocations(&plane, &render)
            .iter()
            .any(|allocation| matches!(
                allocation,
                CursorBufferAllocation::ExplicitLinear { flags } if flags.contains(UseFlags::WRITE)
                    || flags.contains(UseFlags::CURSOR)
            )));
    }

    #[test]
    fn zero_render_modifier_counts_as_shared_linear() {
        let plane = modifiers(&[Modifier::ZERO]);
        assert_eq!(
            cursor_buffer_allocations(&plane, &[0]),
            vec![
                CursorBufferAllocation::ExplicitLinear {
                    flags: UseFlags::SCANOUT | UseFlags::RENDERING,
                },
                CursorBufferAllocation::ExplicitLinear { flags: UseFlags::empty() },
                CursorBufferAllocation::PlainLinear,
            ]
        );
    }

    #[test]
    fn no_shared_renderable_linear_modifier_disables_explicit_allocation() {
        let plane = modifiers(&[Modifier::LINEAR]);
        let tiled = [0x0200_0000_0000_0001u64];
        assert!(cursor_buffer_allocations(&plane, &tiled).is_empty());
        assert!(cursor_buffer_allocations(&modifiers(&[Modifier::INVALID]), &[0]).is_empty());
    }

    #[test]
    fn implicit_only_cursor_uses_plain_allocation() {
        let plane = modifiers(&[Modifier::INVALID]);
        assert_eq!(
            cursor_buffer_allocations(&plane, &[Modifier::INVALID.0]),
            vec![CursorBufferAllocation::PlainLinear]
        );
    }

    #[test]
    fn cursor_allocation_accepts_linear_and_only_plain_implicit() {
        let explicit = CursorBufferAllocation::ExplicitLinear {
            flags: UseFlags::SCANOUT | UseFlags::RENDERING,
        };
        let tiled = Modifier(0x0200_0000_0000_0001);
        assert!(cursor_allocation_result_accepted(explicit, Modifier::LINEAR, false));
        assert!(cursor_allocation_result_accepted(
            CursorBufferAllocation::ExplicitLinear { flags: UseFlags::empty() },
            Modifier::ZERO,
            false,
        ));
        assert!(!cursor_allocation_result_accepted(explicit, Modifier::INVALID, true));
        assert!(cursor_allocation_result_accepted(
            CursorBufferAllocation::PlainLinear,
            Modifier::INVALID,
            true,
        ));
        assert!(!cursor_allocation_result_accepted(
            CursorBufferAllocation::PlainLinear,
            Modifier::INVALID,
            false,
        ));
        assert!(!cursor_allocation_result_accepted(
            CursorBufferAllocation::PlainLinear,
            tiled,
            true,
        ));
    }

    fn cursor_test_dmabuf(width: i32, height: i32, modifier: Modifier) -> DmaBuf {
        let fd = OwnedFd::from(std::fs::File::open("/dev/null").unwrap());
        DmaBuf {
            id: DmaBufId::next(),
            width,
            height,
            format: ARGB8888,
            modifier,
            planes: Box::new([DmaBufPlane { offset: 0, stride: (width as u32) * 4, fd }]),
            sampling_device: None,
        }
    }

    #[test]
    fn cursor_target_rejects_non_linear_or_wrong_size_before_it_is_retained() {
        let linear = cursor_test_dmabuf(64, 64, Modifier::LINEAR);
        assert!(cursor_dmabuf_retained(64, 64, &linear, false).is_ok());
        assert!(cursor_target_size_retained(64, 64, 64, 64).is_ok());
        assert!(cursor_target_size_retained(64, 64, 32, 64).is_err());
        let tiled = cursor_test_dmabuf(64, 64, Modifier(0x0200_0000_0000_0001));
        assert!(cursor_dmabuf_retained(64, 64, &tiled, true).is_err());
        let implicit = cursor_test_dmabuf(64, 64, Modifier::INVALID);
        assert!(cursor_dmabuf_retained(64, 64, &implicit, false).is_err());
        assert!(cursor_dmabuf_retained(64, 64, &implicit, true).is_ok());
    }

    #[test]
    fn mock_renderer_creates_two_cursor_targets() {
        let mut renderer = MockRenderer::default();
        let first = cursor_test_dmabuf(64, 64, Modifier::LINEAR);
        let second = cursor_test_dmabuf(64, 64, Modifier::ZERO);
        let imported = [
            import_cursor_render_target(&mut renderer, &first, (64, 64), false),
            import_cursor_render_target(&mut renderer, &second, (64, 64), false),
        ];
        let slots = commit_cursor_slot_results(imported);
        assert!(slots.iter().all(|slot| slot.is_some()));
        assert_eq!(renderer.output_import_count(), 2);
        assert_eq!(renderer.live_targets(), 2);
        assert_eq!(slots[0].as_ref().unwrap().width(), 64);
        assert_eq!(slots[1].as_ref().unwrap().height(), 64);
    }

    #[test]
    fn partial_cursor_target_import_leaves_no_hardware_slots() {
        let mut renderer = MockRenderer::default();
        renderer.fail_output_import_at(1);
        let first = cursor_test_dmabuf(64, 64, Modifier::LINEAR);
        let second = cursor_test_dmabuf(64, 64, Modifier::LINEAR);
        let imported = [
            import_cursor_render_target(&mut renderer, &first, (64, 64), false),
            import_cursor_render_target(&mut renderer, &second, (64, 64), false),
        ];
        assert!(imported[0].is_ok());
        assert!(imported[1].is_err());
        let slots = commit_cursor_slot_results(imported);
        assert_eq!(slots.iter().filter(|slot| slot.is_some()).count(), 0);
        assert_eq!(renderer.output_import_count(), 2);
        assert_eq!(renderer.live_targets(), 0);

        let mut renderer = MockRenderer::default();
        renderer.override_target_size(32, 32);
        let source = cursor_test_dmabuf(64, 64, Modifier::LINEAR);
        assert!(import_cursor_render_target(&mut renderer, &source, (64, 64), false).is_err());
        assert_eq!(renderer.live_targets(), 0);

        let mut renderer = MockRenderer::default();
        let tiled = cursor_test_dmabuf(64, 64, Modifier(0x0200_0000_0000_0001));
        assert!(import_cursor_render_target(&mut renderer, &tiled, (64, 64), true).is_err());
        assert_eq!(renderer.output_import_count(), 0);
    }

    #[test]
    fn cursor_recipe_blends_at_origin_and_clears_the_fixed_target() {
        let recipe = cursor_plane_recipe(crate::render::inert_texture(), 24, 16);
        let FrameElement::Texture { element, .. } = &recipe.elements[0] else {
            panic!("cursor recipe is a texture");
        };
        assert_eq!((element.x, element.y, element.width, element.height), (0, 0, 24, 16));
        assert!(element.blend);
        assert_eq!(element.alpha, u8::MAX);
        assert_eq!(element.alpha_multiplier, u32::MAX);
        assert_eq!(recipe.elements.len(), 1);

        let damage = cursor_target_damage(64, 64).expect("target damage");
        assert_eq!(damage.extents(), RectI::new(0, 0, 64, 64));
        assert_eq!(CURSOR_CLEAR, [0.0, 0.0, 0.0, 0.0]);
        assert_eq!(cursor_plane_presentation(), OutputPresentationTransform::FlipY);
    }

    #[test]
    fn cursor_pixels_keep_the_top_left_buffer_row() {
        // 2×2 pattern in row-major top-left order. 0xA1 is the logical top-left
        // pixel and 0xB2 is the logical bottom-left pixel.
        let width = 2usize;
        let height = 2i32;
        let pattern = [0xA1u8, 0xC3, 0xB2, 0xD4];
        let top_left = cursor_buffer_row(0, height) as usize * width;
        let bottom_left = cursor_buffer_row(1, height) as usize * width;
        assert_eq!(pattern[top_left], 0xA1);
        assert_eq!(pattern[bottom_left], 0xB2);
        let normal_top_row = (height as usize - 1) * width;
        assert_ne!(top_left, normal_top_row);
    }

    #[test]
    fn cached_cursor_content_is_not_rendered_again() {
        let key = CursorPlaneContentKey::Named(CursorImageContentKey {
            width: 24,
            height: 24,
            fingerprint: 9,
        });
        let other = CursorPlaneContentKey::Named(CursorImageContentKey {
            width: 24,
            height: 24,
            fingerprint: 10,
        });
        assert!(cursor_upload_reuses_cached(Some(key), key));
        assert!(!cursor_upload_reuses_cached(None, key));
        assert!(!cursor_upload_reuses_cached(Some(other), key));
    }

    #[test]
    fn cursor_fence_follows_explicit_sync_and_stays_distinct() {
        assert_eq!(cursor_render_sync_mode(true, true), RenderSyncMode::ExplicitInFence);
        assert_eq!(cursor_render_sync_mode(true, false), RenderSyncMode::BlockingFinishFallback);
        assert_eq!(cursor_render_sync_mode(false, true), RenderSyncMode::BlockingFinishFallback);

        let blocking = RenderCompletion::blocking_fallback();
        assert_eq!(cursor_in_fence_value(&blocking), -1);
        assert!(blocking.used_blocking_fallback);

        let primary =
            RenderCompletion::explicit(OwnedFd::from(std::fs::File::open("/dev/null").unwrap()));
        let cursor =
            RenderCompletion::explicit(OwnedFd::from(std::fs::File::open("/dev/zero").unwrap()));
        let primary_fence = cursor_in_fence_value(&primary);
        let cursor_fence = cursor_in_fence_value(&cursor);
        assert_ne!(primary_fence, -1);
        assert_ne!(cursor_fence, -1);
        assert_ne!(primary_fence, cursor_fence);
        let attempts = cursor_fences_for_attempts(&cursor, 4);
        assert_eq!(attempts, vec![cursor_fence; 4]);
        assert!(cursor.in_fence_fd.is_some());
    }

    #[test]
    fn dropped_in_fence_waits_before_the_fallback_and_blocks_later_frames() {
        let attempts = optional_plane_attempts(true, true);
        assert_eq!(attempts, vec![(true, true), (true, false), (false, true), (false, false)]);
        let waits: Vec<_> = attempts
            .iter()
            .map(|(_, use_in_fence)| dropped_in_fence_wait(*use_in_fence, true, true))
            .collect();
        assert_eq!(waits, vec![(false, false), (true, true), (false, false), (true, true)]);
        let mut waited = false;
        let waited_at: Vec<_> = waits
            .iter()
            .enumerate()
            .filter_map(|(index, (wait_render, _))| {
                if *wait_render && !waited {
                    waited = true;
                    Some(index)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(waited_at, vec![1], "the render fence is waited once");
        assert_eq!(attempts[waited_at[0]], (true, false));

        assert_eq!(dropped_in_fence_wait(false, true, false), (true, false));
        assert_eq!(dropped_in_fence_wait(false, false, true), (false, false));
        assert_eq!(dropped_in_fence_wait(true, true, true), (false, false));

        let without_fence = optional_plane_attempts(true, false);
        assert!(without_fence
            .iter()
            .all(|(_, use_in_fence)| { dropped_in_fence_wait(*use_in_fence, true, true).0 }));

        assert!(rejected_explicit_kms_sync(true, false));
        assert!(!rejected_explicit_kms_sync(true, true));
        assert!(!rejected_explicit_kms_sync(false, false));
    }

    fn matching_async_gate() -> AsyncFlipGate {
        let geometry = primary_plane_geometry(1920, 1080);
        let cursor = RecordedCursor::Shown(CommittedCursor {
            slot: 0,
            x: 10,
            y: 20,
            hotspot_x: 0,
            hotspot_y: 0,
        });
        AsyncFlipGate {
            supports_async_flip: true,
            pending_modeset: false,
            committed_geometry: Some(geometry),
            geometry,
            committed_cursor: Some(cursor),
            cursor,
            cursor_newly_uploaded: false,
            gamma_dirty: false,
            degamma_dirty: false,
            ctm_dirty: false,
            hdr_dirty: false,
            content_type_dirty: false,
            plane_color_pipeline_active_or_changing: false,
            committed_vrr_enabled: Some(false),
            vrr_enabled: false,
            overlays_active_or_detaching: false,
        }
    }

    #[test]
    fn content_type_writes_are_rate_limited() {
        let now = Instant::now();
        let interval = CONTENT_TYPE_WRITE_INTERVAL;
        assert_eq!(content_type_write_plan(None, None, now), ContentTypeWrite::Idle);
        assert_eq!(content_type_write_plan(Some(4), None, now), ContentTypeWrite::Now);
        assert_eq!(
            content_type_write_plan(Some(4), Some(now), now),
            ContentTypeWrite::At(now + interval)
        );
        assert_eq!(
            content_type_write_plan(Some(4), Some(now), now + Duration::from_millis(999)),
            ContentTypeWrite::At(now + interval)
        );
        assert_eq!(
            content_type_write_plan(Some(4), Some(now), now + interval),
            ContentTypeWrite::Now
        );
        assert_eq!(content_type_write_plan(None, Some(now), now), ContentTypeWrite::Idle);
    }

    #[test]
    fn content_type_is_written_only_when_it_changes() {
        assert_eq!(content_type_property_update(None, DRM_CONTENT_TYPE_NO_DATA), None);
        assert_eq!(content_type_property_update(None, 4), Some(4));
        assert_eq!(content_type_property_update(Some(4), 4), None);
        assert_eq!(content_type_property_update(Some(4), 0), Some(0));
        assert_eq!(content_type_property_update(Some(0), 0), None);
    }

    #[test]
    fn render_commit_attempts_isolates_content_type_and_hdr_before_plane_options() {
        let plain = optional_plane_attempts(true, true);
        assert_eq!(
            render_commit_attempts(true, true, false, false),
            plain
                .iter()
                .map(|&(damage_clips, in_fence)| RenderCommitAttempt {
                    damage_clips,
                    in_fence,
                    content_type: false,
                    hdr: false,
                })
                .collect::<Vec<_>>()
        );
        assert_eq!(
            render_commit_attempts(false, false, true, false),
            vec![
                RenderCommitAttempt {
                    damage_clips: false,
                    in_fence: false,
                    content_type: true,
                    hdr: false,
                },
                RenderCommitAttempt {
                    damage_clips: false,
                    in_fence: false,
                    content_type: false,
                    hdr: false,
                },
            ]
        );
        assert_eq!(
            render_commit_attempts(false, false, false, true),
            vec![
                RenderCommitAttempt {
                    damage_clips: false,
                    in_fence: false,
                    content_type: false,
                    hdr: true,
                },
                RenderCommitAttempt {
                    damage_clips: false,
                    in_fence: false,
                    content_type: false,
                    hdr: false,
                },
            ]
        );
        let both = render_commit_attempts(true, false, true, true);
        assert_eq!(both.len(), 4 * optional_plane_attempts(true, false).len());
        for group in both.chunks(4) {
            assert_eq!(
                group
                    .iter()
                    .map(|a| (a.content_type, a.hdr))
                    .collect::<Vec<_>>(),
                vec![(true, true), (false, true), (true, false), (false, false)]
            );
            assert!(group.iter().all(
                |a| (a.damage_clips, a.in_fence) == (group[0].damage_clips, group[0].in_fence)
            ));
        }
    }

    #[test]
    fn optional_color_einval_isolates_content_type_only_hdr_only_and_both() {
        let attempt = |damage_clips, in_fence, content_type, hdr| RenderCommitAttempt {
            damage_clips,
            in_fence,
            content_type,
            hdr,
        };

        // Only content_type rejected: (T, T) -> EINVAL, (F, T) -> Ok.
        let mut einval = OptionalColorEinval::default();
        einval.record(attempt(true, true, true, true), true, true);
        let landed = attempt(true, true, false, true);
        assert!(einval.content_type_rejected(landed));
        assert!(!einval.hdr_rejected(landed));

        // Only hdr rejected: (T, T) -> EINVAL, (F, T) -> EINVAL, (T, F) -> Ok.
        let mut einval = OptionalColorEinval::default();
        einval.record(attempt(true, true, true, true), true, true);
        einval.record(attempt(true, true, false, true), false, true);
        let landed = attempt(true, true, true, false);
        assert!(!einval.content_type_rejected(landed));
        assert!(einval.hdr_rejected(landed));

        // Both rejected: (T, T), (F, T), (T, F) -> EINVAL, (F, F) -> Ok.
        let mut einval = OptionalColorEinval::default();
        einval.record(attempt(true, true, true, true), true, true);
        einval.record(attempt(true, true, false, true), false, true);
        einval.record(attempt(true, true, true, false), true, false);
        let landed = attempt(true, true, false, false);
        assert!(einval.content_type_rejected(landed));
        assert!(einval.hdr_rejected(landed));

        // Different plane options: (true, true) fails, (false, true) succeeds without color rejection.
        let mut einval = OptionalColorEinval::default();
        einval.record(attempt(true, true, true, true), true, true);
        let landed = attempt(false, true, false, false);
        assert!(!einval.content_type_rejected(landed));
        assert!(!einval.hdr_rejected(landed));
    }

    #[test]
    fn an_async_flip_einval_is_not_a_content_type_rejection() {
        let async_flags = AtomicCommitFlags::PAGE_FLIP_ASYNC;
        let empty = AtomicCommitFlags::empty();
        assert!(!einval_counts_as_content_type_rejection(true, async_flags));
        assert!(einval_counts_as_content_type_rejection(true, empty));
        assert!(!einval_counts_as_content_type_rejection(false, empty));
    }

    #[test]
    fn async_flip_allowed_requires_every_gate() {
        assert!(async_flip_is_allowed(&matching_async_gate()));

        let mut hidden = matching_async_gate();
        hidden.committed_cursor = Some(RecordedCursor::Hidden);
        hidden.cursor = RecordedCursor::Hidden;
        assert!(async_flip_is_allowed(&hidden));

        let mut no_cap = matching_async_gate();
        no_cap.supports_async_flip = false;
        assert!(!async_flip_is_allowed(&no_cap));

        let mut modeset = matching_async_gate();
        modeset.pending_modeset = true;
        assert!(!async_flip_is_allowed(&modeset));

        let mut content = matching_async_gate();
        content.content_type_dirty = true;
        assert_eq!(async_flip_block_reason(&content), Some(AsyncFlipBlock::Color));

        let mut hdr = matching_async_gate();
        hdr.hdr_dirty = true;
        assert_eq!(async_flip_block_reason(&hdr), Some(AsyncFlipBlock::Color));
        assert_eq!(hdr_property_update(None, None), Some(ProgrammedHdr::Off));
        let infoframe = [2u8; 32];
        assert_eq!(hdr_property_update(None, Some(infoframe)), Some(ProgrammedHdr::On(infoframe)));
        assert!(hdr_property_update(Some(ProgrammedHdr::On(infoframe)), Some(infoframe)).is_none());
        assert_eq!(
            hdr_property_update(Some(ProgrammedHdr::On(infoframe)), None),
            Some(ProgrammedHdr::Off)
        );
        assert!(hdr_property_update(Some(ProgrammedHdr::Off), None).is_none());

        let mut geometry = matching_async_gate();
        geometry.geometry = primary_plane_geometry(1280, 720);
        assert!(!async_flip_is_allowed(&geometry));

        let mut uncommitted = matching_async_gate();
        uncommitted.committed_geometry = None;
        uncommitted.committed_cursor = None;
        uncommitted.committed_vrr_enabled = None;
        assert!(!async_flip_is_allowed(&uncommitted));

        let mut moved = matching_async_gate();
        moved.cursor = RecordedCursor::Shown(CommittedCursor {
            slot: 0,
            x: 11,
            y: 20,
            hotspot_x: 0,
            hotspot_y: 0,
        });
        assert!(!async_flip_is_allowed(&moved));
        assert_eq!(async_flip_block_reason(&moved), Some(AsyncFlipBlock::Cursor));
        assert_eq!(async_flip_block_reason(&matching_async_gate()), None);

        let mut uploaded = matching_async_gate();
        uploaded.cursor_newly_uploaded = true;
        assert!(!async_flip_is_allowed(&uploaded));

        let mut shown = matching_async_gate();
        shown.cursor = RecordedCursor::Hidden;
        assert!(!async_flip_is_allowed(&shown));

        let mut gamma = matching_async_gate();
        gamma.gamma_dirty = true;
        assert!(!async_flip_is_allowed(&gamma));

        let mut degamma = matching_async_gate();
        degamma.degamma_dirty = true;
        assert_eq!(async_flip_block_reason(&degamma), Some(AsyncFlipBlock::Color));

        let mut ctm = matching_async_gate();
        ctm.ctm_dirty = true;
        assert!(!async_flip_is_allowed(&ctm));

        let mut vrr = matching_async_gate();
        vrr.vrr_enabled = true;
        assert!(!async_flip_is_allowed(&vrr));

        let mut overlay = matching_async_gate();
        overlay.overlays_active_or_detaching = true;
        assert_eq!(async_flip_block_reason(&overlay), Some(AsyncFlipBlock::Overlay));
    }

    #[test]
    fn hdr_property_update_normalizes_unprogrammed_sdr_to_off() {
        let a = [1u8; 32];
        let b = [2u8; 32];
        assert_eq!(hdr_property_update(None, None), Some(ProgrammedHdr::Off));
        assert_eq!(hdr_property_update(Some(ProgrammedHdr::Off), None), None);
        assert_eq!(hdr_property_update(None, Some(b)), Some(ProgrammedHdr::On(b)));
        assert_eq!(
            hdr_property_update(Some(ProgrammedHdr::On(a)), Some(b)),
            Some(ProgrammedHdr::On(b))
        );
        assert_eq!(hdr_property_update(Some(ProgrammedHdr::On(a)), Some(a)), None);
        assert_eq!(hdr_property_update(Some(ProgrammedHdr::On(a)), None), Some(ProgrammedHdr::Off));
    }

    #[test]
    fn async_flip_gate_blocks_when_degamma_dirty() {
        let mut gate = matching_async_gate();
        gate.degamma_dirty = true;
        assert_eq!(async_flip_block_reason(&gate), Some(AsyncFlipBlock::Color));
        assert!(!async_flip_is_allowed(&gate));
    }

    #[test]
    fn committed_cursor_hotspot_change_blocks_async_flip() {
        let mut hotspot_x_changed = matching_async_gate();
        hotspot_x_changed.cursor = RecordedCursor::Shown(CommittedCursor {
            slot: 0,
            x: 10,
            y: 20,
            hotspot_x: 4,
            hotspot_y: 0,
        });
        assert_eq!(async_flip_block_reason(&hotspot_x_changed), Some(AsyncFlipBlock::Cursor));

        let mut hotspot_y_changed = matching_async_gate();
        hotspot_y_changed.cursor = RecordedCursor::Shown(CommittedCursor {
            slot: 0,
            x: 10,
            y: 20,
            hotspot_x: 0,
            hotspot_y: 7,
        });
        assert_eq!(async_flip_block_reason(&hotspot_y_changed), Some(AsyncFlipBlock::Cursor));
    }

    #[test]
    fn async_flip_request_contains_only_primary_plane_properties() {
        assert_eq!(async_flip_steps(false, false), vec![AsyncFlipStep::Framebuffer]);
        assert_eq!(
            async_flip_steps(true, false),
            vec![AsyncFlipStep::Framebuffer, AsyncFlipStep::InFence]
        );
        assert_eq!(
            async_flip_steps(false, true),
            vec![AsyncFlipStep::Framebuffer, AsyncFlipStep::DamageClips]
        );
        assert_eq!(
            async_flip_steps(true, true),
            vec![AsyncFlipStep::Framebuffer, AsyncFlipStep::InFence, AsyncFlipStep::DamageClips,]
        );
    }

    #[test]
    fn async_page_flip_flags_include_async_only_on_that_attempt() {
        let async_flags = async_page_flip_flags();
        assert!(async_flags.contains(AtomicCommitFlags::PAGE_FLIP_ASYNC));
        assert!(async_flags.contains(AtomicCommitFlags::PAGE_FLIP_EVENT));
        assert!(async_flags.contains(AtomicCommitFlags::NONBLOCK));
        assert!(!async_flags.contains(AtomicCommitFlags::ALLOW_MODESET));
        assert!(!render_buffer_commit_flags(false).contains(AtomicCommitFlags::PAGE_FLIP_ASYNC));
        assert!(!render_buffer_commit_flags(true).contains(AtomicCommitFlags::PAGE_FLIP_ASYNC));
    }

    #[test]
    fn async_fence_is_programmed_only_when_the_plane_accepts_it() {
        assert_eq!(async_fence_plan(false, true), AsyncFencePlan::None);
        assert_eq!(async_fence_plan(false, false), AsyncFencePlan::None);
        assert_eq!(async_fence_plan(true, true), AsyncFencePlan::Program);
        assert_eq!(async_fence_plan(true, false), AsyncFencePlan::CpuWait);
        assert!(log_async_flip_rejection(1));
        assert!(!log_async_flip_rejection(2));
        assert!(log_async_flip_rejection(32));
    }

    #[test]
    fn pending_modeset_sets_allow_modeset_and_full_plane_geometry() {
        assert_eq!(
            render_buffer_commit_flags(false),
            AtomicCommitFlags::PAGE_FLIP_EVENT | AtomicCommitFlags::NONBLOCK
        );
        assert_eq!(
            render_buffer_commit_flags(true),
            AtomicCommitFlags::PAGE_FLIP_EVENT
                | AtomicCommitFlags::NONBLOCK
                | AtomicCommitFlags::ALLOW_MODESET
        );
        assert!(direct_scanout_blocked(true, false));
        assert!(direct_scanout_blocked(false, true));
        assert!(!direct_scanout_blocked(false, false));
        let geometry = primary_plane_geometry(3840, 2160);
        assert_eq!(geometry.values(), [0, 0, 3840, 2160, 0, 0, 3840 << 16, 2160 << 16]);
    }

    #[test]
    fn pending_restore_keeps_the_mode_blob_until_the_frame_commits() {
        assert_eq!(pending_modeset_scope(false), PendingModesetScope::Plane);
        assert_eq!(pending_modeset_scope(true), PendingModesetScope::PlaneCrtcConnector);
        assert_eq!(mode_blob_replaced(Some(11), 22), Some(11));
        assert_eq!(mode_blob_replaced(Some(22), 22), None);
        assert_eq!(mode_blob_replaced(None, 22), None);
        assert_eq!(retired_mode_blob(Some(11), 22), Some(11));
        assert_eq!(retired_mode_blob(Some(22), 22), None);
        assert_eq!(retired_mode_blob(None, 22), None);
    }

    #[test]
    fn linear_and_zero_cursor_modifiers_match() {
        let linear = modifiers(&[Modifier::LINEAR]);
        assert!(cursor_plane_supports_requested_cursor(&linear));
        assert!(cursor_buffer_modifier_accepted(&linear, Modifier::LINEAR));
        assert!(cursor_buffer_modifier_accepted(&linear, Modifier::ZERO));
        let zero = modifiers(&[Modifier::ZERO]);
        assert!(cursor_plane_supports_requested_cursor(&zero));
        assert!(cursor_buffer_modifier_accepted(&zero, Modifier::LINEAR));
    }

    #[test]
    fn invalid_cursor_modifier_requires_implicit_plane_support() {
        let implicit = modifiers(&[Modifier::INVALID]);
        assert!(cursor_plane_supports_requested_cursor(&implicit));
        assert!(cursor_buffer_modifier_accepted(&implicit, Modifier::INVALID));
        assert!(!cursor_buffer_modifier_accepted(
            &modifiers(&[Modifier::LINEAR]),
            Modifier::INVALID
        ));
        assert!(!cursor_buffer_modifier_accepted(&implicit, Modifier::LINEAR));
    }

    #[test]
    fn unadvertised_cursor_modifier_is_rejected() {
        let tiled = Modifier(0x0200_0000_0000_0001);
        let linear_or_implicit = modifiers(&[Modifier::LINEAR, Modifier::INVALID]);
        assert!(!cursor_buffer_modifier_accepted(&linear_or_implicit, tiled));
        assert!(cursor_buffer_modifier_accepted(&modifiers(&[tiled]), tiled));
        assert!(!cursor_plane_supports_requested_cursor(&modifiers(&[tiled])));
        assert!(!cursor_buffer_modifier_accepted(&modifiers(&[]), Modifier::LINEAR));
    }

    #[test]
    fn simple_surface_cursor_can_build_hardware_cursor_request() {
        let mut state = state_for_tests();
        let buffer_object_id = state.insert_object(WlBuffer::test_argb8888_shm(
            WlBufferId::from(1),
            16,
            12,
            vec![0x80; 16 * 12 * 4],
        ));
        let surface_object_id =
            state.insert_object(WlSurface::new(WlSurfaceId::from(2), ClientId::from_raw(1), 6));
        {
            let surface = state
                .objects
                .get_mut(surface_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            surface.test_map(buffer_object_id, 4, 5, 16, 12);
        }

        let output_color = state.color_manager.srgb_gamma22();
        let request = build_surface_cursor_plane_request(
            &state,
            crate::seats::SeatId::SEAT0,
            &CursorSurface {
                surface: crate::clients::Resolved::new(
                    ClientId::from_raw(1),
                    WlSurfaceId::from(2),
                    surface_object_id,
                ),
                hotspot_x: 3,
                hotspot_y: 2,
            },
            (0, 0),
            RectI::new(0, 0, 1920, 1080).unwrap(),
            FractionalScale::ONE,
            &output_color,
            None,
        )
        .unwrap();

        assert_eq!(request.x, -3);
        assert_eq!(request.y, -2);
        assert_eq!(request.width, 16);
        assert_eq!(request.height, 12);
        assert_eq!(
            request.content_key,
            CursorPlaneContentKey::Surface(CursorSurfaceContentKey {
                surface: Resolved::new(
                    ClientId::from_raw(1),
                    WlSurfaceId::from(2),
                    surface_object_id,
                ),
                buffer: Resolved::new(
                    ClientId::from_raw(1),
                    WlBufferId::from(buffer_object_id.index()),
                    buffer_object_id,
                ),
                content_revision: 1,
                width: 16,
                height: 12,
                scale_v120: FractionalScale::ONE.as_v120(),
            })
        );
        assert_eq!(request.plane_x, request.x);
        assert_eq!(request.plane_y, request.y);
        assert_eq!(request.pixel_width, 16);
        assert_eq!(request.pixel_height, 12);
    }

    #[test]
    fn tagged_cursor_skips_the_hardware_plane() {
        let mut state = state_for_tests();
        let srgb = state.color_manager.srgb_gamma22();
        let wide = state.color_manager.windows_scrgb();
        let buffer_object_id = state.insert_object(WlBuffer::test_argb8888_shm(
            WlBufferId::from(1),
            16,
            12,
            vec![0x80; 16 * 12 * 4],
        ));
        let surface_object_id =
            state.insert_object(WlSurface::new(WlSurfaceId::from(2), ClientId::from_raw(1), 6));
        {
            let surface = state
                .objects
                .get_mut(surface_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            surface.test_map(buffer_object_id, 4, 5, 16, 12);
            surface.set_untagged_description(wide);
        }
        let cursor = CursorSurface {
            surface: crate::clients::Resolved::new(
                ClientId::from_raw(1),
                WlSurfaceId::from(2),
                surface_object_id,
            ),
            hotspot_x: 0,
            hotspot_y: 0,
        };
        assert!(build_surface_cursor_plane_request(
            &state,
            crate::seats::SeatId::SEAT0,
            &cursor,
            (0, 0),
            RectI::new(0, 0, 100, 100).unwrap(),
            FractionalScale::ONE,
            &srgb,
            None,
        )
        .is_none());

        {
            let surface = state
                .objects
                .get_mut(surface_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            surface.set_untagged_description(srgb.clone());
        }
        assert!(build_surface_cursor_plane_request(
            &state,
            crate::seats::SeatId::SEAT0,
            &cursor,
            (0, 0),
            RectI::new(0, 0, 100, 100).unwrap(),
            FractionalScale::ONE,
            &srgb,
            None,
        )
        .is_some());
    }

    #[test]
    fn named_cursor_plane_is_output_local_and_physical() {
        let image = CursorImage::new("left_ptr".into(), 48, 48, 8, 4, 0, vec![0; 48 * 48 * 4]);
        let scale = FractionalScale::TWO;
        let request =
            build_named_cursor_plane_request((2000.0, 40.0), (1920, 0), scale, image, None);

        assert_eq!(request.width, 24);
        assert_eq!(request.height, 24);
        assert_eq!(request.hotspot_x, 4);
        assert_eq!(request.hotspot_y, 2);
        assert_eq!(request.pixel_width, 48);
        assert_eq!(request.pixel_height, 48);
        assert_eq!(request.pixel_hotspot_x, 8);
        assert_eq!(request.pixel_hotspot_y, 4);
        assert_eq!(request.plane_x, 152);
        assert_eq!(request.plane_y, 76);
        assert_eq!(request.plane_x + request.pixel_hotspot_x, scale.scale_coord(80.0));
        assert_eq!(request.plane_y + request.pixel_hotspot_y, scale.scale_coord(40.0));
    }

    #[test]
    fn fractional_cursor_hotspot_stays_under_the_pointer() {
        let scale = FractionalScale::from_v120(150);
        let image = CursorImage::new("left_ptr".into(), 30, 30, 6, 6, 0, vec![0; 30 * 30 * 4]);
        let request = build_named_cursor_plane_request((10.4, 10.4), (0, 0), scale, image, None);

        assert_eq!(cursor_theme_pixels(24, FractionalScale::ONE), 24);
        assert_eq!(cursor_theme_pixels(24, FractionalScale::TWO), 48);
        assert_eq!(cursor_theme_pixels(24, scale), 30);
        assert_eq!(scale.scale_coord(10.0), scale.scale_edge(10));
        assert_eq!(request.plane_x + request.pixel_hotspot_x, scale.scale_coord(10.4));
        assert_eq!(request.plane_y + request.pixel_hotspot_y, scale.scale_coord(10.4));
    }

    #[test]
    fn surface_cursor_request_rejects_subsurface_trees() {
        let mut state = state_for_tests();
        let surface_object_id =
            state.insert_object(WlSurface::new(WlSurfaceId::from(10), ClientId::from_raw(1), 6));
        {
            let surface = state
                .objects
                .get_mut(surface_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            surface.add_pending_child(crate::clients::Resolved::new(
                ClientId::from_raw(1),
                WlSurfaceId::from(999u32),
                ObjectId::from(999usize),
            ));
        }
        let surface_resolved = crate::clients::Resolved::new(
            ClientId::from_raw(1),
            WlSurfaceId::from(10),
            surface_object_id,
        );
        assert!(surface_resolved.apply_pending_tree_state(&mut state));

        let output_color = state.color_manager.srgb_gamma22();
        let request = build_surface_cursor_plane_request(
            &state,
            crate::seats::SeatId::SEAT0,
            &CursorSurface { surface: surface_resolved, hotspot_x: 0, hotspot_y: 0 },
            (0, 0),
            RectI::new(0, 0, 100, 100).unwrap(),
            FractionalScale::ONE,
            &output_color,
            None,
        );

        assert!(request.is_none());
    }

    #[test]
    fn submission_metadata_keeps_surface_cursor_callbacks_and_feedbacks() {
        let cursor_item = make_surface_scene_item(
            9,
            RectI::new(20, 10, 12, 8).unwrap(),
            vec![surface_feedback(7, 2)],
        );

        let (scene, in_frame_surfaces, presentation_feedbacks, _) =
            collect_submission_metadata(&[], &[cursor_item]);

        assert!(scene.is_empty());
        assert_eq!(
            in_frame_surfaces,
            vec![Resolved::new(
                ClientId::from_raw(1),
                WlSurfaceId::from(9),
                ObjectId::from(9usize),
            )]
        );
        assert_eq!(
            presentation_feedbacks,
            vec![SubmissionPresentationFeedback {
                feedback: crate::clients::Resolved::new(
                    ClientId::from_raw(1),
                    WpPresentationFeedbackId::from(7),
                    crate::state::ObjectId::from(7usize),
                ),
                version: 2,
                surface: Some(Resolved::new(
                    ClientId::from_raw(1),
                    WlSurfaceId::from(9),
                    ObjectId::from(9usize),
                )),
            }]
        );
    }

    #[test]
    fn submission_metadata_includes_only_rendered_items() {
        let rendered = make_surface_scene_item(
            3,
            RectI::new(0, 0, 10, 10).unwrap(),
            vec![surface_feedback(8, 1)],
        );
        let omitted = make_surface_scene_item(
            4,
            RectI::new(20, 0, 10, 10).unwrap(),
            vec![surface_feedback(9, 1)],
        );

        let (scene, in_frame_surfaces, presentation_feedbacks, _) =
            collect_submission_metadata(&[rendered], &[]);

        assert_eq!(scene.len(), 1);
        assert_eq!(in_frame_surfaces.len(), 1);
        assert_eq!(in_frame_surfaces[0].wayland_id(), WlSurfaceId::from(3));
        assert_eq!(presentation_feedbacks.len(), 1);
        assert_ne!(omitted.state.surface_key, scene[0].surface_key);
        assert!(presentation_feedbacks
            .iter()
            .all(|feedback| feedback.surface == scene[0].surface_key));
    }

    #[test]
    fn surface_frame_callbacks_owned_by_output_scopes_spanning_surfaces_and_handles_unlit_primary()
    {
        let mut state = state_for_tests();
        let drm_id = DrmId::from(0usize);
        let backend = BackendOutputRef::new(drm_id);
        let out_a = state.insert_output(test_output(backend, 1, 0, 0, 100, 100, ""));
        let out_b = state.insert_output(test_output(backend, 2, 100, 0, 100, 100, ""));

        assert!(surface_frame_callbacks_owned_by_output(
            Some(out_a),
            out_a,
            state.output_wants_crtc(out_a),
        ));
        assert!(!surface_frame_callbacks_owned_by_output(
            Some(out_a),
            out_b,
            state.output_wants_crtc(out_a),
        ));
        assert!(surface_frame_callbacks_owned_by_output(None, out_a, false));
        assert!(surface_frame_callbacks_owned_by_output(None, out_b, false));

        state.outputs.get_mut(out_a).powered = false;
        assert!(!state.output_wants_crtc(out_a));
        assert!(surface_frame_callbacks_owned_by_output(
            Some(out_a),
            out_b,
            state.output_wants_crtc(out_a),
        ));
    }

    #[test]
    fn plan_time_frame_callbacks_are_not_stolen_by_later_commits_and_restore_on_failure() {
        let mut state = state_for_tests();
        let drm_id = DrmId::from(0usize);
        let backend = BackendOutputRef::new(drm_id);
        let out_a = state.insert_output(test_output(backend, 1, 0, 0, 100, 100, ""));
        let out_b = state.insert_output(test_output(backend, 2, 100, 0, 100, 100, ""));

        let surface_object =
            state.insert_object(WlSurface::new(WlSurfaceId::from(10), ClientId::from_raw(1), 6));
        let surface_key = crate::test_support::resolved_wl_surface(&state, surface_object);
        let c1 = Resolved::new(
            ClientId::from_raw(1),
            crate::protocol_generated::WlCallbackId::from(101),
            ObjectId::from(101usize),
        );
        let c2 = Resolved::new(
            ClientId::from_raw(1),
            crate::protocol_generated::WlCallbackId::from(102),
            ObjectId::from(102usize),
        );

        {
            let surface = surface_key.try_ref_mut(&mut state).unwrap();
            surface.update_output_membership(vec![out_a, out_b]);
            surface.restore_frame_callbacks(vec![c1]);
        }

        // Secondary output does not steal callbacks owned by lit primary output.
        let captured_b = take_plan_frame_callbacks(&mut state, out_b, &[surface_key]);
        assert!(captured_b.is_empty());
        assert_eq!(
            surface_key
                .try_ref(&state)
                .unwrap()
                .test_frame_callback_count(),
            1
        );

        // Owning output captures C1 at plan time.
        let captured_a = take_plan_frame_callbacks(&mut state, out_a, &[surface_key]);
        assert_eq!(captured_a, vec![(surface_key, vec![c1])]);
        assert_eq!(
            surface_key
                .try_ref(&state)
                .unwrap()
                .test_frame_callback_count(),
            0
        );

        // Later commit attaches C2 on the surface while C1 is in-flight.
        surface_key
            .try_ref_mut(&mut state)
            .unwrap()
            .restore_frame_callbacks(vec![c2]);
        assert_eq!(
            surface_key
                .try_ref(&state)
                .unwrap()
                .test_frame_callback_count(),
            1
        );

        // Render/submit failure restores C1 ahead of C2, preserving [C1, C2] order.
        restore_plan_frame_callbacks(&mut state, captured_a);
        let remaining = surface_key
            .try_ref_mut(&mut state)
            .unwrap()
            .take_frame_callbacks();
        assert_eq!(remaining, vec![c1, c2]);
    }

    #[test]
    fn cursor_only_logical_scene_still_selects_an_output() {
        let mut state = state_for_tests();
        let drm_id = DrmId::from(0usize);
        let backend = BackendOutputRef::new(drm_id);
        let left = state.insert_output(test_output(backend, 1, 0, 0, 100, 100, ""));
        let right = state.insert_output(test_output(backend, 2, 100, 0, 100, 100, ""));
        let cursor_item = make_surface_scene_item(
            10,
            RectI::new(120, 5, 16, 16).unwrap(),
            vec![surface_feedback(8, 1)],
        );

        let (scene, _, _, _) = collect_submission_metadata(&[cursor_item], &[]);
        let selected = select_presentation_output_for_scene(&state, drm_id, &scene);

        assert_eq!(selected, Some(right));
        assert_ne!(selected, Some(left));
    }

    #[test]
    fn rgba_to_drm_argb8888_swaps_channels_and_preserves_pitch_padding() {
        let converted = rgba_to_drm_argb8888(
            &[
                0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee,
                0xff, 0x10,
            ],
            2,
            2,
            12,
            2,
        );
        assert_eq!(
            converted,
            vec![
                0x33, 0x22, 0x11, 0x44, 0x77, 0x66, 0x55, 0x88, 0x00, 0x00, 0x00, 0x00, 0xbb, 0xaa,
                0x99, 0xcc, 0xff, 0xee, 0xdd, 0x10, 0x00, 0x00, 0x00, 0x00,
            ]
        );
    }

    #[test]
    fn rgba_to_drm_argb8888_zero_fills_padded_rows() {
        let converted = rgba_to_drm_argb8888(&[0x11, 0x22, 0x33, 0x44], 1, 1, 8, 3);
        assert_eq!(
            converted,
            vec![
                0x33, 0x22, 0x11, 0x44, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            ]
        );
    }

    #[test]
    fn select_presentation_output_prefers_largest_overlap() {
        let mut state = state_for_tests();
        let drm_id = DrmId::from(0usize);
        let backend = BackendOutputRef::new(drm_id);
        let left = state.insert_output(test_output(backend, 1, 0, 0, 100, 100, ""));
        let right = state.insert_output(test_output(backend, 2, 100, 0, 100, 100, ""));
        let surface_key =
            Resolved::new(ClientId::from_raw(1), WlSurfaceId::from(1), ObjectId::from(1usize));
        let buffer =
            Resolved::new(ClientId::from_raw(1), WlBufferId::from(1), ObjectId::from(1usize));
        let scene = vec![SceneItemState {
            key: SceneItemKey::Surface(surface_key),
            surface_key: Some(surface_key),
            content_key: SceneItemContentKey::Buffer(buffer),
            bounds: RectI::new(80, 0, 80, 100).unwrap(),
            tex_transform: transform::Mat3::identity(),
            alpha: u8::MAX,
            alpha_multiplier: u32::MAX,
            mask: SceneItemMask::None,
            color_description_id: 0,
            render_intent: crate::color::RenderIntent::Perceptual,
            representation: crate::color::ColorRepresentation::default(),
            anr_dim: false,
        }];

        let selected = select_presentation_output_for_scene(&state, drm_id, &scene);

        assert_eq!(selected, Some(right));
        assert_ne!(selected, Some(left));
    }

    #[test]
    fn select_presentation_output_breaks_equal_overlap_by_lowest_output_id() {
        let mut state = state_for_tests();
        let drm_id = DrmId::from(0usize);
        let backend = BackendOutputRef::new(drm_id);
        let left = state.insert_output(test_output(backend, 1, 0, 0, 100, 100, ""));
        let right = state.insert_output(test_output(backend, 2, 100, 0, 100, 100, ""));
        let surface_key =
            Resolved::new(ClientId::from_raw(1), WlSurfaceId::from(2), ObjectId::from(2usize));
        let buffer =
            Resolved::new(ClientId::from_raw(1), WlBufferId::from(2), ObjectId::from(2usize));
        let scene = vec![SceneItemState {
            key: SceneItemKey::Surface(surface_key),
            surface_key: Some(surface_key),
            content_key: SceneItemContentKey::Buffer(buffer),
            bounds: RectI::new(50, 0, 100, 100).unwrap(),
            tex_transform: transform::Mat3::identity(),
            alpha: u8::MAX,
            alpha_multiplier: u32::MAX,
            mask: SceneItemMask::None,
            color_description_id: 0,
            render_intent: crate::color::RenderIntent::Perceptual,
            representation: crate::color::ColorRepresentation::default(),
            anr_dim: false,
        }];

        let selected = select_presentation_output_for_scene(&state, drm_id, &scene);

        assert_eq!(selected, Some(left));
        assert_ne!(selected, Some(right));
    }

    #[test]
    fn request_output_targets_logical_output_model_id() {
        let mut state = state_for_tests();
        let drm_id = DrmId::from(0usize);
        let backend = BackendOutputRef::new(drm_id);
        let left = state.insert_output(test_output(backend, 1, 0, 0, 100, 100, ""));
        let right = state.insert_output(test_output(backend, 2, 100, 0, 100, 100, ""));
        let mut dispatcher = Dispatcher::default();

        request_output(&state, right, &mut dispatcher);

        assert!(dispatcher.test_has_queued_action_for::<OutputSchedulerAction, _>(
            output_scheduler_id(right),
            |action| matches!(
                action,
                OutputSchedulerAction::RequestFrame { reason: RequestFrameReason::Damage }
            )
        ));
        assert!(!dispatcher.test_has_queued_action_for::<OutputSchedulerAction, _>(
            output_scheduler_id(left),
            |action| matches!(
                action,
                OutputSchedulerAction::RequestFrame { reason: RequestFrameReason::Damage }
            )
        ));
    }

    #[test]
    fn request_active_output_for_seat_targets_the_seats_output() {
        let mut state = state_for_tests();
        let drm_id = DrmId::from(0usize);
        let backend = BackendOutputRef::new(drm_id);
        let left = state.insert_output(test_output(backend, 1, 0, 0, 100, 100, ""));
        let right = state.insert_output(test_output(backend, 2, 100, 0, 100, 100, ""));
        let seat1 = state.seats.insert_test_seat("seat1");
        state.seats[seat1].pointer_pos = (150.0, 10.0);
        let mut dispatcher = Dispatcher::default();

        request_active_output_for_seat(&state, seat1, &mut dispatcher);

        let damage = |output| {
            dispatcher.test_has_queued_action_for::<OutputSchedulerAction, _>(
                output_scheduler_id(output),
                |action| {
                    matches!(
                        action,
                        OutputSchedulerAction::RequestFrame { reason: RequestFrameReason::Damage }
                    )
                },
            )
        };
        assert!(damage(right));
        assert!(!damage(left));
    }

    #[test]
    fn request_outputs_for_rects_marks_old_and_new_outputs() {
        let mut state = state_for_tests();
        let drm_id = DrmId::from(0usize);
        let backend = BackendOutputRef::new(drm_id);
        let left = state.insert_output(test_output(backend, 1, 0, 0, 100, 100, ""));
        let right = state.insert_output(test_output(backend, 2, 100, 0, 100, 100, ""));
        let mut dispatcher = Dispatcher::default();

        request_outputs_for_rects(
            &state,
            [RectI::new(0, 0, 100, 100).unwrap(), RectI::new(100, 0, 100, 100).unwrap()],
            &mut dispatcher,
        );

        assert!(dispatcher.test_has_queued_action_for::<OutputSchedulerAction, _>(
            output_scheduler_id(left),
            |action| matches!(
                action,
                OutputSchedulerAction::RequestFrame { reason: RequestFrameReason::Damage }
            )
        ));
        assert!(dispatcher.test_has_queued_action_for::<OutputSchedulerAction, _>(
            output_scheduler_id(right),
            |action| matches!(
                action,
                OutputSchedulerAction::RequestFrame { reason: RequestFrameReason::Damage }
            )
        ));
    }

    #[test]
    fn direct_scanout_requires_surface_without_compositor_processing() {
        let mut item = make_surface_scene_item(30, RectI::new(0, 0, 100, 100).unwrap(), Vec::new());
        item.alpha = 200;
        assert!(scene_item_requires_compositor_compositing(&item));
        assert!(super::scene_item_requires_non_color_compositing(&item));

        item.alpha = u8::MAX;
        item.alpha_multiplier = 1;
        assert!(scene_item_requires_compositor_compositing(&item));
        assert!(super::scene_item_requires_non_color_compositing(&item));

        item.alpha_multiplier = u32::MAX;
        item.mask = SceneItemMask::RoundedClip {
            clip: crate::state::RootSurfaceClip::new(
                RectI::new(0, 0, 100, 100).unwrap(),
                12,
                crate::config::RoundingPower::DEFAULT,
            ),
        };
        assert!(scene_item_requires_compositor_compositing(&item));
        assert!(super::scene_item_requires_non_color_compositing(&item));

        item.mask = SceneItemMask::None;
        item.alpha = u8::MAX;
        item.alpha_multiplier = u32::MAX;
        let manager = crate::color::ColorManager::new();
        item.color = super::surface_output_color(
            &manager.srgb_gamma22(),
            Some(&manager.windows_scrgb()),
            crate::color::RenderIntent::Perceptual,
            None,
        )
        .transform()
        .map(std::rc::Rc::new);
        assert!(scene_item_requires_compositor_compositing(&item));
        assert!(!super::scene_item_requires_non_color_compositing(&item));
        item.color = None;
        assert!(!scene_item_requires_compositor_compositing(&item));
        assert!(!super::scene_item_requires_non_color_compositing(&item));
    }

    #[test]
    fn push_scene_items_color_transform_offload_and_gpu_fallback() {
        let mut state = state_for_tests();
        let object_id = crate::test_support::insert_root_surface(&mut state, 10);
        let surface_key = crate::test_support::resolved_wl_surface(&state, object_id);
        let buf_id = crate::protocol_generated::WlBufferId::from(100);
        let buf_resolved = crate::clients::Resolved::new(
            crate::clients::ClientId::from_raw(1),
            buf_id,
            ObjectId::from(100usize),
        );
        let fd = OwnedFd::from(std::fs::File::open("/dev/null").unwrap());
        let dmabuf = crate::dmabuf::DmaBuf {
            id: crate::dmabuf::DmaBufId::next(),
            width: 100,
            height: 100,
            format: super::XRGB8888,
            modifier: Modifier::LINEAR,
            planes: Box::new([crate::dmabuf::DmaBufPlane { offset: 0, stride: 400, fd }]),
            sampling_device: None,
        };
        let attached = crate::buffer_content::AttachedBuffer {
            object: buf_resolved,
            content: crate::buffer_content::BufferContent::new_dmabuf(dmabuf, false, false),
        };
        let output_bounds = RectI::new(0, 0, 100, 100).unwrap();
        let output_color = state.color_manager.windows_scrgb();
        let surface_snapshot = crate::wayland_objects::wl_surface::SurfaceRenderState {
            surface: Some(surface_key),
            content_revision: 1,
            buffer: attached,
            x: 0,
            y: 0,
            width: 100,
            height: 100,
            tex_transform: transform::Mat3::identity(),
            damage: DamageRegion::from_rect(output_bounds),
            opaque_region: DamageRegion::from_rect(output_bounds),
            sync: crate::sync::SurfaceSyncState::default(),
            presentation_feedbacks: Vec::new(),
            inherit_root_clip: false,
            alpha_multiplier: u32::MAX,
            color_description: state.color_manager.srgb_gamma22(),
            render_intent: crate::color::RenderIntent::Perceptual,
            representation: crate::color::ColorRepresentation::default(),
            release_token: None,
        };

        // 1. No hardware color pipelines -> scanout/overlay disabled, GPU shader color transform kept.
        let mut fallback_items = Vec::new();
        super::push_scene_items_from_snapshots_with(
            &mut fallback_items,
            &mut state.objects,
            output_bounds,
            vec![surface_snapshot.clone()],
            true,
            None,
            false,
            u8::MAX,
            None,
            FractionalScale::ONE,
            FractionalScale::ONE,
            Some(&output_color),
            false,
            None,
            false,
            false,
            |_| None,
            |_, _| Some(crate::render::inert_texture()),
            |_| true,
            |_| false,
            false,
        );
        assert_eq!(fallback_items.len(), 1);
        assert!(fallback_items[0].color.is_some());
        assert!(!fallback_items[0].scanout_candidate);
        assert!(fallback_items[0].scanout_buffer.is_none());
        assert!(fallback_items[0].overlay_buffer.is_none());

        // 2. Matching primary and overlay color pipelines -> scanout and overlay eligible.
        let mut offload_items = Vec::new();
        super::push_scene_items_from_snapshots_with(
            &mut offload_items,
            &mut state.objects,
            output_bounds,
            vec![surface_snapshot],
            true,
            None,
            false,
            u8::MAX,
            None,
            FractionalScale::ONE,
            FractionalScale::ONE,
            Some(&output_color),
            false,
            None,
            false,
            false,
            |_| None,
            |_, _| Some(crate::render::inert_texture()),
            |_| true,
            |_| true,
            true,
        );
        assert_eq!(offload_items.len(), 1);
        assert!(offload_items[0].color.is_some());
        assert!(offload_items[0].scanout_candidate);
        assert!(offload_items[0].scanout_buffer.is_some());
        assert!(offload_items[0].overlay_buffer.is_some());
    }

    #[test]
    fn anr_unresponsive_surface_receives_dim_desat_color_transform_and_marks_scene_state() {
        use {
            crate::{
                protocol_generated::{XdgSurfaceId, XdgToplevelId, XdgWmBaseId},
                runner::Dispatcher,
                wayland_objects::{
                    wl_surface::Role,
                    xdg_surface::{xdg_toplevel::XdgToplevel, XdgSurface},
                    xdg_wm_base::XdgWmBase,
                },
            },
            std::time::{Duration, Instant},
        };

        let mut state = state_for_tests();
        let client_id = crate::clients::ClientId::from_raw(1);
        let wm_base_id = XdgWmBaseId::from(10);
        let wm_base_oid = state.insert_object(XdgWmBase::new(wm_base_id));
        let wm_base = crate::clients::Resolved::new(client_id, wm_base_id, wm_base_oid);

        let object_id = crate::test_support::insert_root_surface(&mut state, 10);
        let surface_key = crate::test_support::resolved_wl_surface(&state, object_id);
        let client = crate::clients::Client::new_for_tests(client_id);
        let mut dispatcher = Dispatcher::default();
        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            surface_key
                .ref_mut(&mut state)
                .set_role(Role::XdgSurface, &mut client_dispatcher)
                .unwrap();
        }
        let xdg_id = XdgSurfaceId::from(110);
        let xdg_oid = state.insert_object(XdgSurface::new(xdg_id, wm_base, surface_key, 7));
        let xdg_surface = crate::clients::Resolved::new(client_id, xdg_id, xdg_oid);
        surface_key
            .ref_mut(&mut state)
            .set_xdg_surface_impl(xdg_surface);

        let window = state.allocate_window_id();
        let toplevel_id = XdgToplevelId::from(210);
        let toplevel_obj = XdgToplevel::new(toplevel_id, xdg_surface, 7, window);
        let toplevel_oid = state.insert_object(toplevel_obj);
        let toplevel = crate::clients::Resolved::new(client_id, toplevel_id, toplevel_oid);
        toplevel.ref_mut(&mut state).bind_object_id(toplevel_oid);
        xdg_surface
            .ref_mut(&mut state)
            .test_assign_toplevel_role(toplevel);
        state.insert_window(window, surface_key, toplevel_oid);

        let buf_id = crate::protocol_generated::WlBufferId::from(100);
        let buf_resolved =
            crate::clients::Resolved::new(client_id, buf_id, ObjectId::from(100usize));
        let fd = OwnedFd::from(std::fs::File::open("/dev/null").unwrap());
        let dmabuf = crate::dmabuf::DmaBuf {
            id: crate::dmabuf::DmaBufId::next(),
            width: 100,
            height: 100,
            format: super::XRGB8888,
            modifier: Modifier::LINEAR,
            planes: Box::new([crate::dmabuf::DmaBufPlane { offset: 0, stride: 400, fd }]),
            sampling_device: None,
        };
        let attached = crate::buffer_content::AttachedBuffer {
            object: buf_resolved,
            content: crate::buffer_content::BufferContent::new_dmabuf(dmabuf, false, false),
        };
        let output_bounds = RectI::new(0, 0, 100, 100).unwrap();
        let output_color = state.color_manager.srgb_gamma22();
        let surface_snapshot = crate::wayland_objects::wl_surface::SurfaceRenderState {
            surface: Some(surface_key),
            content_revision: 1,
            buffer: attached,
            x: 0,
            y: 0,
            width: 100,
            height: 100,
            tex_transform: transform::Mat3::identity(),
            damage: DamageRegion::from_rect(output_bounds),
            opaque_region: DamageRegion::from_rect(output_bounds),
            sync: crate::sync::SurfaceSyncState::default(),
            presentation_feedbacks: Vec::new(),
            inherit_root_clip: false,
            alpha_multiplier: u32::MAX,
            color_description: state.color_manager.srgb_gamma22(),
            render_intent: crate::color::RenderIntent::Perceptual,
            representation: crate::color::ColorRepresentation::default(),
            release_token: None,
        };

        let responsive_anr_dim = crate::anr::is_surface_unresponsive(&state, surface_key);
        assert!(!responsive_anr_dim);
        let mut responsive_items = Vec::new();
        super::push_scene_items_from_snapshots_with(
            &mut responsive_items,
            &mut state.objects,
            output_bounds,
            vec![surface_snapshot.clone()],
            false,
            None,
            false,
            u8::MAX,
            None,
            FractionalScale::ONE,
            FractionalScale::ONE,
            Some(&output_color),
            false,
            None,
            responsive_anr_dim,
            false,
            |_| None,
            |_, _| Some(crate::render::inert_texture()),
            |_| false,
            |_| false,
            false,
        );
        assert_eq!(responsive_items.len(), 1);
        assert!(!responsive_items[0].state.anr_dim);
        assert!(responsive_items[0].color.is_none());

        let t0 = Instant::now();
        crate::anr::ping_window(&mut state, window, t0, &mut dispatcher);
        crate::anr::on_timer_fired(&mut state, t0 + Duration::from_millis(5000), &mut dispatcher);
        let unresponsive_anr_dim = crate::anr::is_surface_unresponsive(&state, surface_key);
        assert!(unresponsive_anr_dim);

        let mut unresponsive_items = Vec::new();
        super::push_scene_items_from_snapshots_with(
            &mut unresponsive_items,
            &mut state.objects,
            output_bounds,
            vec![surface_snapshot],
            false,
            None,
            false,
            u8::MAX,
            None,
            FractionalScale::ONE,
            FractionalScale::ONE,
            Some(&output_color),
            false,
            None,
            unresponsive_anr_dim,
            false,
            |_| None,
            |_, _| Some(crate::render::inert_texture()),
            |_| false,
            |_| false,
            false,
        );
        assert_eq!(unresponsive_items.len(), 1);
        assert!(unresponsive_items[0].state.anr_dim);
        let transform = unresponsive_items[0]
            .color
            .as_ref()
            .expect("unresponsive surface should carry dim/desat color transform");
        for row in 0..3 {
            for col in 0..3 {
                assert!(
                    (transform.matrix[row][col] - crate::anr::ANR_DIM_DESAT_MATRIX[row][col]).abs()
                        < 1e-12
                );
            }
            assert!((transform.matrix[row][3]).abs() < 1e-12);
        }
    }

    #[test]
    fn alpha_multiplier_below_one_is_not_opaque() {
        let region = DamageRegion::from_rect(RectI::new(0, 0, 10, 10).unwrap());
        let (kept, opaque) = opacity_hides_opaque_region(region.clone(), true, u8::MAX, u32::MAX);
        assert!(opaque);
        assert_eq!(kept.rects(), region.rects());
        let (cleared_mult, translucent_mult) =
            opacity_hides_opaque_region(region.clone(), true, u8::MAX, 1);
        assert!(!translucent_mult);
        assert!(cleared_mult.is_empty());
        let (cleared_alpha, translucent_alpha) =
            opacity_hides_opaque_region(region, true, 200, u32::MAX);
        assert!(!translucent_alpha);
        assert!(cleared_alpha.is_empty());
    }

    #[test]
    fn scale_scene_items_rounds_opaque_region_inward_at_fractional_scale() {
        let make_item = |bounds: RectI| SceneItem {
            state: SceneItemState {
                key: SceneItemKey::Cursor,
                surface_key: None,
                content_key: SceneItemContentKey::NamedCursor(CursorImageContentKey {
                    width: 1,
                    height: 1,
                    fingerprint: 1,
                }),
                bounds,
                tex_transform: transform::Mat3::identity(),
                alpha: u8::MAX,
                alpha_multiplier: u32::MAX,
                mask: SceneItemMask::None,
                color_description_id: 0,
                render_intent: crate::color::RenderIntent::Perceptual,
                representation: crate::color::ColorRepresentation::default(),
                anr_dim: false,
            },
            mask: SceneItemMask::None,
            texture: crate::render::inert_texture(),
            damage: DamageRegion::from_rect(bounds),
            sample_damage_padding: 0,
            state_has_alpha: false,
            alpha: u8::MAX,
            alpha_multiplier: u32::MAX,
            opaque_region: DamageRegion::from_rect(bounds),
            opaque: true,
            sync: crate::sync::SurfaceSyncState::default(),
            scanout_buffer: None,
            overlay_buffer: None,
            color: None,
            scanout_candidate: false,
            content_revision: 0,
            presentation_feedbacks: Vec::new(),
            release_token: None,
        };

        let mut items = vec![
            make_item(RectI::new(1, 1, 3, 3).unwrap()),
            make_item(RectI::new(1, 1, 1, 3).unwrap()),
        ];
        scale_scene_items(&mut items, FractionalScale::from_v120(150));

        assert!(items[0].opaque);
        assert_eq!(items[0].opaque_region.rects(), &[RectI::new(2, 2, 3, 3).unwrap()]);
        assert!(!items[1].opaque);
        assert!(items[1].opaque_region.is_empty());
    }

    #[test]
    fn culled_or_import_failed_or_offscreen_capture_surface_preserves_presentation_feedbacks() {
        let mut state = state_for_tests();
        let object_id = crate::test_support::insert_root_surface(&mut state, 10);
        let surface_key = crate::test_support::resolved_wl_surface(&state, object_id);
        let surface_rev = {
            let wl = state
                .objects
                .try_ref_object_mut::<WlSurface>(object_id)
                .unwrap();
            wl.test_map(ObjectId::from(100usize), 10, 20, 30, 40);
            wl.test_push_frame_callback_and_feedback();
            wl.content_revision()
        };

        let mut snapshots = Vec::new();
        super::collect_surface_snapshots(&mut state, surface_key, 0, 0, true, &mut snapshots);
        assert_eq!(snapshots.len(), 1);
        assert_eq!(
            state
                .objects
                .try_ref_object::<WlSurface>(object_id)
                .unwrap()
                .test_presentation_feedback_count(),
            1
        );

        let output_bounds = RectI::new(0, 0, 100, 100).unwrap();
        let offscreen_bounds = RectI::new(200, 200, 100, 100).unwrap();
        let output_color = state.color_manager.srgb_gamma22();

        // 1. Outside output_bounds (culled) with consume_for_output = true -> feedback stays.
        let mut items = Vec::new();
        super::push_scene_items_from_snapshots_with(
            &mut items,
            &mut state.objects,
            offscreen_bounds,
            snapshots.clone(),
            false,
            None,
            false,
            u8::MAX,
            None,
            FractionalScale::ONE,
            FractionalScale::ONE,
            Some(&output_color),
            true,
            None,
            false,
            false,
            |_| None,
            |_, _| Some(crate::render::inert_texture()),
            |_| false,
            |_| false,
            false,
        );
        assert!(items.is_empty());
        assert_eq!(
            state
                .objects
                .try_ref_object::<WlSurface>(object_id)
                .unwrap()
                .test_presentation_feedback_count(),
            1
        );

        // 2. Inside output_bounds with import_texture failing and consume_for_output = true -> feedback stays.
        super::push_scene_items_from_snapshots_with(
            &mut items,
            &mut state.objects,
            output_bounds,
            snapshots.clone(),
            false,
            None,
            false,
            u8::MAX,
            None,
            FractionalScale::ONE,
            FractionalScale::ONE,
            Some(&output_color),
            true,
            None,
            false,
            false,
            |_| None,
            |_, _| None,
            |_| false,
            |_| false,
            false,
        );
        assert!(items.is_empty());
        assert_eq!(
            state
                .objects
                .try_ref_object::<WlSurface>(object_id)
                .unwrap()
                .test_presentation_feedback_count(),
            1
        );

        // 3. Inside output_bounds with consume_for_output = false (offscreen capture):
        //    damage is full bounds even when last_surface_revision matches current,
        //    AND feedback stays on WlSurface.
        super::push_scene_items_from_snapshots_with(
            &mut items,
            &mut state.objects,
            output_bounds,
            snapshots.clone(),
            false,
            None,
            false,
            u8::MAX,
            None,
            FractionalScale::ONE,
            FractionalScale::ONE,
            Some(&output_color),
            false,
            None,
            false,
            false,
            |_| Some(surface_rev),
            |_, _| Some(crate::render::inert_texture()),
            |_| false,
            |_| false,
            false,
        );
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].damage.rects(), &[RectI::new(10, 20, 30, 40).unwrap()]);
        assert!(items[0].presentation_feedbacks.is_empty());
        assert_eq!(
            state
                .objects
                .try_ref_object::<WlSurface>(object_id)
                .unwrap()
                .test_presentation_feedback_count(),
            1
        );

        // 4. Inside output_bounds with consume_for_output = true and successful import -> feedback drained.
        items.clear();
        super::push_scene_items_from_snapshots_with(
            &mut items,
            &mut state.objects,
            output_bounds,
            snapshots,
            false,
            None,
            false,
            u8::MAX,
            None,
            FractionalScale::ONE,
            FractionalScale::ONE,
            Some(&output_color),
            true,
            None,
            false,
            false,
            |_| None,
            |_, _| Some(crate::render::inert_texture()),
            |_| false,
            |_| false,
            false,
        );
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].content_revision, surface_rev);
        assert_eq!(items[0].presentation_feedbacks.len(), 1);
        assert_eq!(
            state
                .objects
                .try_ref_object::<WlSurface>(object_id)
                .unwrap()
                .test_presentation_feedback_count(),
            0
        );
    }

    #[test]
    fn push_scene_items_marks_state_has_alpha_for_translucent_opaque_buffer() {
        let mut state = state_for_tests();
        let object_id = crate::test_support::insert_root_surface(&mut state, 10);
        let surface_key = crate::test_support::resolved_wl_surface(&state, object_id);
        let buf_id = crate::protocol_generated::WlBufferId::from(100);
        let pixels = vec![0u8; 30 * 40 * 4];
        let buf_object_id = state.insert_object(
            crate::wayland_objects::wl_buffer::WlBuffer::new(
                crate::wayland_objects::wl_buffer::NewWlBufferParams {
                    id: buf_id,
                    offset: 0,
                    width: 30,
                    height: 40,
                    stride: 30 * 4,
                    format: &super::XRGB8888,
                    mem: crate::wayland_objects::wl_shm_pool::shared_memory_from_bytes(&pixels),
                },
            )
            .unwrap(),
        );
        let buf_resolved = crate::clients::Resolved::new(
            crate::clients::ClientId::from_raw(1),
            buf_id,
            buf_object_id,
        );
        let attached =
            crate::buffer_content::AttachedBuffer::resolve(&state, buf_resolved).unwrap();
        {
            let wl = state
                .objects
                .try_ref_object_mut::<WlSurface>(object_id)
                .unwrap();
            wl.test_map(buf_object_id, 10, 20, 30, 40);
            wl.test_show_buffer(attached);
        }

        let mut snapshots = Vec::new();
        super::collect_surface_snapshots(&mut state, surface_key, 0, 0, true, &mut snapshots);
        assert_eq!(snapshots.len(), 1);
        assert!(!snapshots[0].buffer.content.format().has_alpha);

        let output_bounds = RectI::new(0, 0, 100, 100).unwrap();
        let output_color = state.color_manager.srgb_gamma22();
        let mut items = Vec::new();
        super::push_scene_items_from_snapshots_with(
            &mut items,
            &mut state.objects,
            output_bounds,
            snapshots,
            false,
            None,
            false,
            200,
            None,
            FractionalScale::ONE,
            FractionalScale::ONE,
            Some(&output_color),
            true,
            None,
            false,
            false,
            |_| None,
            |_, _| Some(crate::render::inert_texture()),
            |_| false,
            |_| false,
            false,
        );
        assert_eq!(items.len(), 1);
        assert!(items[0].state_has_alpha);
        assert!(!items[0].opaque);
        assert!(items[0].opaque_region.is_empty());
    }

    #[test]
    fn candidate_scanout_requires_full_opacity_no_dim_and_no_clip() {
        assert!(surface_allows_direct_scanout(None, u8::MAX, u32::MAX));
        assert!(!surface_allows_direct_scanout(None, 200, u32::MAX));
        assert!(!surface_allows_direct_scanout(None, u8::MAX, u32::MAX / 2));
        assert!(!surface_allows_direct_scanout(
            Some(crate::render::WindowClip::Frame(crate::state::RootSurfaceClip::new(
                RectI::new(0, 0, 100, 100).unwrap(),
                8,
                crate::config::RoundingPower::DEFAULT,
            ))),
            u8::MAX,
            u32::MAX,
        ));
    }

    #[test]
    fn scanout_sync_is_supported_gates_sync_file_and_timeline_on_allow_in_fence_fd() {
        let none = crate::sync::AcquireSync::None;
        assert!(scanout_sync_is_supported(&none, false));
        assert!(scanout_sync_is_supported(&none, true));
        assert!(matches!(
            resolve_scanout_acquire_fence(&none, false),
            Ok(ScanoutAcquireFence::None)
        ));
        assert!(matches!(
            resolve_scanout_acquire_fence(&none, true),
            Ok(ScanoutAcquireFence::None)
        ));

        let (sync_read_fd, _sync_write_fd) = nix::unistd::pipe().expect("pipe");
        let sync_file = crate::sync::AcquireSync::from_sync_file(sync_read_fd);
        assert!(!scanout_sync_is_supported(&sync_file, false));
        assert!(scanout_sync_is_supported(&sync_file, true));
        match resolve_scanout_acquire_fence(&sync_file, false) {
            Err(err) => assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput),
            Ok(_) => panic!("expected InvalidInput when IN_FENCE_FD is disallowed"),
        }
        assert!(matches!(
            resolve_scanout_acquire_fence(&sync_file, true),
            Ok(ScanoutAcquireFence::Borrowed(_))
        ));

        let (timeline_read_fd, _timeline_write_fd) = nix::unistd::pipe().expect("pipe");
        let timeline = crate::sync::SyncTimeline::new(
            DrmFd::from_owned(timeline_read_fd),
            crate::kms::SyncobjId::new(1).unwrap(),
        );
        let timeline_acquire = crate::sync::AcquireSync::TimelinePoint { timeline, point: 1 };
        assert!(!scanout_sync_is_supported(&timeline_acquire, false));
        assert!(scanout_sync_is_supported(&timeline_acquire, true));
        match resolve_scanout_acquire_fence(&timeline_acquire, false) {
            Err(err) => assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput),
            Ok(_) => panic!("expected InvalidInput when IN_FENCE_FD is disallowed"),
        }
        assert!(resolve_scanout_acquire_fence(&timeline_acquire, true).is_err());
    }

    #[test]
    fn scanout_fb_cache_reuses_live_entry_prunes_dead_and_bounds_lru() {
        let (read_fd, _write_fd) = nix::unistd::pipe().expect("pipe");
        let drm = DrmFd::from_owned(read_fd);
        let mut next_handle = 1u32;
        let mut make_fb = || {
            let handle = FbId::new(next_handle).expect("non-zero");
            next_handle += 1;
            DrmFrameBuffer { drm: drm.clone(), handle }
        };

        let mut cache = ScanoutFbCache::default();
        let buf1 = crate::buffer_content::BufferContent::new_single_pixel(0, 0, 0, u32::MAX);
        let id1 = DmaBufId::next();
        let mut creates = 0usize;

        let fb1 = cache
            .get_or_insert_with(id1, &buf1, || {
                creates += 1;
                Ok(make_fb())
            })
            .expect("first insert");
        assert_eq!(creates, 1);

        let fb1_hit = cache
            .get_or_insert_with(id1, &buf1, || {
                creates += 1;
                Ok(make_fb())
            })
            .expect("cache hit");
        assert_eq!(creates, 1);
        assert!(std::rc::Rc::ptr_eq(&fb1, &fb1_hit));

        let buf_dead = crate::buffer_content::BufferContent::new_single_pixel(1, 1, 1, u32::MAX);
        let id_dead = DmaBufId::next();
        let _fb_dead = cache
            .get_or_insert_with(id_dead, &buf_dead, || {
                creates += 1;
                Ok(make_fb())
            })
            .expect("dead insert");
        assert_eq!(creates, 2);
        drop(buf_dead);
        cache.prune();
        assert!(!cache.entries.iter().any(|entry| entry.id == id_dead));

        // Insert a second live entry, then refresh id1 so id2 becomes LRU.
        let buf2 = crate::buffer_content::BufferContent::new_single_pixel(2, 2, 2, u32::MAX);
        let id2 = DmaBufId::next();
        let held_fb2 = cache
            .get_or_insert_with(id2, &buf2, || {
                creates += 1;
                Ok(make_fb())
            })
            .expect("second insert");
        drop(fb1_hit);
        let _ = cache
            .get_or_insert_with(id1, &buf1, || panic!("id1 should still be cached"))
            .expect("refresh id1");

        // Fill up to MAX_ENTRIES (currently 2 entries: id2, id1), then insert 1 more to evict id2.
        let mut live_buffers = Vec::new();
        for _ in 2..=ScanoutFbCache::MAX_ENTRIES {
            let buf = crate::buffer_content::BufferContent::new_single_pixel(3, 3, 3, u32::MAX);
            let id = DmaBufId::next();
            let _ = cache
                .get_or_insert_with(id, &buf, || {
                    creates += 1;
                    Ok(make_fb())
                })
                .expect("fill cache");
            live_buffers.push(buf);
        }

        assert_eq!(cache.entries.len(), ScanoutFbCache::MAX_ENTRIES);
        assert!(!cache.entries.iter().any(|entry| entry.id == id2));
        assert!(cache.entries.iter().any(|entry| entry.id == id1));
        assert_eq!(std::rc::Rc::strong_count(&held_fb2), 1);
    }

    #[test]
    fn scanout_rejection_backoff_exponential_schedule_success_reset_and_clear() {
        let mut backoff = ScanoutRejectionBackoff::default();
        let buf = crate::buffer_content::BufferContent::new_single_pixel(0, 0, 0, u32::MAX);
        let id = DmaBufId::next();

        let expected_delays = [4u64, 8, 16, 32, 64, 64];
        for delay in expected_delays {
            backoff.record_rejection(id, &buf);
            assert!(backoff.is_backed_off(id));
            for _ in 0..(delay - 1) {
                backoff.advance_frame();
                assert!(backoff.is_backed_off(id));
            }
            backoff.advance_frame();
            assert!(!backoff.is_backed_off(id));
        }

        backoff.record_rejection(id, &buf);
        assert!(backoff.is_backed_off(id));
        backoff.record_success(id);
        assert!(!backoff.is_backed_off(id));

        backoff.record_rejection(id, &buf);
        assert!(backoff.is_backed_off(id));
        backoff.clear();
        assert!(!backoff.is_backed_off(id));

        let dead_buf = crate::buffer_content::BufferContent::new_single_pixel(1, 2, 3, u32::MAX);
        let dead_id = DmaBufId::next();
        backoff.record_rejection(dead_id, &dead_buf);
        assert!(backoff.is_backed_off(dead_id));
        drop(dead_buf);
        backoff.advance_frame();
        assert!(!backoff.is_backed_off(dead_id));
        assert!(backoff.entries.is_empty());
    }

    #[test]
    fn is_transient_scanout_error_classifies_eacces_eperm_ebusy_only() {
        assert!(is_transient_scanout_error(&std::io::Error::from_raw_os_error(libc::EACCES)));
        assert!(is_transient_scanout_error(&std::io::Error::from_raw_os_error(libc::EPERM)));
        assert!(is_transient_scanout_error(&std::io::Error::from_raw_os_error(libc::EBUSY)));
        assert!(!is_transient_scanout_error(&std::io::Error::from_raw_os_error(libc::EINVAL)));
        assert!(!is_transient_scanout_error(&std::io::Error::from_raw_os_error(libc::ENOSPC)));
        assert!(!is_transient_scanout_error(&std::io::Error::from_raw_os_error(libc::ENOTSUP)));
    }
}

#[cfg(test)]
mod surface_tree_render_tests {
    use {
        super::{collect_cursor_surface_snapshots, collect_surface_snapshots, peek_surface_tree},
        crate::{
            clients::ClientId,
            protocol_generated::{
                WlSubsurfaceId, WlSurfaceId, XdgPopupId, XdgSurfaceId, XdgWmBaseId,
            },
            state::ObjectId,
            test_support::{
                insert_root_surface as insert_surface,
                insert_wl_subsurface_client1 as insert_subsurface, resolved_wl_surface as root,
                state_for_tests,
            },
            wayland_objects::{
                wl_surface::WlSurface, xdg_popup::XdgPopup, xdg_positioner::PositionerState,
                xdg_surface::XdgSurface,
            },
        },
    };

    fn insert_test_xdg_surface(
        state: &mut crate::state::State,
        client_id: ClientId,
        wl_surface_id: WlSurfaceId,
        xdg_surface_id: XdgSurfaceId,
    ) -> (crate::clients::Resolved<WlSurfaceId>, crate::clients::Resolved<XdgSurfaceId>) {
        let surface_object_id = state.insert_object(WlSurface::new(wl_surface_id, client_id, 6));
        let wl_surface = crate::clients::Resolved::new(client_id, wl_surface_id, surface_object_id);
        state.register_root_surface(wl_surface);
        let xdg_surface_object_id = state.insert_object(XdgSurface::new(
            xdg_surface_id,
            crate::clients::Resolved::new(client_id, XdgWmBaseId::from(1), ObjectId::from(1usize)),
            wl_surface,
            7,
        ));
        let xdg_surface =
            crate::clients::Resolved::new(client_id, xdg_surface_id, xdg_surface_object_id);
        state
            .objects
            .get_mut(surface_object_id)
            .downcast_mut::<WlSurface>()
            .unwrap()
            .set_xdg_surface_impl(xdg_surface);
        (wl_surface, xdg_surface)
    }

    #[test]
    fn collect_surface_snapshots_walks_below_self_above() {
        let mut state = state_for_tests();
        let root_object_id = insert_surface(&mut state, 1);
        let below = insert_surface(&mut state, 2);
        let above = insert_surface(&mut state, 3);
        let root_resolved = root(&state, root_object_id);
        let below_resolved = root(&state, below);
        let above_resolved = root(&state, above);
        let below_subsurface =
            insert_subsurface(&mut state, WlSubsurfaceId::from(11), below, root_object_id);
        let above_subsurface =
            insert_subsurface(&mut state, WlSubsurfaceId::from(12), above, root_object_id);

        {
            let root_surface = state
                .objects
                .get_mut(root_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            root_surface.test_map(ObjectId::from(100usize), 10, 20, 50, 40);
            root_surface.add_pending_child(below_resolved);
            root_surface.add_pending_child(above_resolved);
            assert!(root_surface.restack_child_relative(below_resolved, None, false));
            assert!(root_surface.restack_child_relative(above_resolved, None, true));
        }
        {
            let below_surface = state
                .objects
                .get_mut(below)
                .downcast_mut::<WlSurface>()
                .unwrap();
            below_surface.assign_subsurface(below_subsurface, root_resolved);
            below_surface.set_subsurface_position(2, 3);
            below_surface.test_map(ObjectId::from(101usize), 0, 0, 10, 10);
        }
        {
            let above_surface = state
                .objects
                .get_mut(above)
                .downcast_mut::<WlSurface>()
                .unwrap();
            above_surface.assign_subsurface(above_subsurface, root_resolved);
            above_surface.set_subsurface_position(7, 8);
            above_surface.test_map(ObjectId::from(102usize), 0, 0, 10, 10);
        }
        assert!(root_resolved.apply_pending_tree_state(&mut state));

        let mut snapshots = Vec::new();
        let root_resolved = root(&state, root_object_id);
        collect_surface_snapshots(&mut state, root_resolved, 0, 0, true, &mut snapshots);

        let ids: Vec<_> = snapshots
            .iter()
            .map(|snapshot| snapshot.buffer.object.object_id())
            .collect();
        let positions: Vec<_> = snapshots
            .iter()
            .map(|snapshot| (snapshot.x, snapshot.y))
            .collect();
        assert_eq!(
            ids,
            vec![ObjectId::from(101usize), ObjectId::from(100usize), ObjectId::from(102usize),]
        );
        assert_eq!(positions, vec![(12, 23), (10, 20), (17, 28)]);
    }

    #[test]
    fn new_subsurface_defaults_above_parent() {
        let mut state = state_for_tests();
        let root_object_id = insert_surface(&mut state, 1);
        let child = insert_surface(&mut state, 2);
        let root_resolved = root(&state, root_object_id);
        let child_resolved = root(&state, child);
        let child_subsurface =
            insert_subsurface(&mut state, WlSubsurfaceId::from(31), child, root_object_id);

        {
            let root_surface = state
                .objects
                .get_mut(root_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            root_surface.test_map(ObjectId::from(120usize), 10, 20, 50, 40);
            root_surface.add_pending_child(child_resolved);
        }
        {
            let child_surface = state
                .objects
                .get_mut(child)
                .downcast_mut::<WlSurface>()
                .unwrap();
            child_surface.assign_subsurface(child_subsurface, root_resolved);
            child_surface.set_subsurface_position(3, 4);
            child_surface.test_map(ObjectId::from(121usize), 0, 0, 10, 10);
        }
        assert!(root_resolved.apply_pending_tree_state(&mut state));

        let mut snapshots = Vec::new();
        let root_resolved = root(&state, root_object_id);
        collect_surface_snapshots(&mut state, root_resolved, 0, 0, true, &mut snapshots);
        let ids: Vec<_> = snapshots
            .iter()
            .map(|snapshot| snapshot.buffer.object.object_id())
            .collect();
        assert_eq!(ids, vec![ObjectId::from(120usize), ObjectId::from(121usize)]);
    }

    #[test]
    fn collect_surface_snapshots_accumulates_nested_subsurface_offsets() {
        let mut state = state_for_tests();
        let root_object_id = insert_surface(&mut state, 1);
        let child = insert_surface(&mut state, 2);
        let grandchild = insert_surface(&mut state, 3);
        let root_resolved = root(&state, root_object_id);
        let child_resolved = root(&state, child);
        let grandchild_resolved = root(&state, grandchild);
        let child_subsurface =
            insert_subsurface(&mut state, WlSubsurfaceId::from(21), child, root_object_id);
        let grandchild_subsurface =
            insert_subsurface(&mut state, WlSubsurfaceId::from(22), grandchild, child);

        {
            let root_surface = state
                .objects
                .get_mut(root_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            root_surface.test_map(ObjectId::from(110usize), 100, 200, 40, 30);
            root_surface.add_pending_child(child_resolved);
        }
        {
            let child_surface = state
                .objects
                .get_mut(child)
                .downcast_mut::<WlSurface>()
                .unwrap();
            child_surface.assign_subsurface(child_subsurface, root_resolved);
            child_surface.set_subsurface_position(5, 7);
            child_surface.test_map(ObjectId::from(111usize), 1, 2, 20, 10);
            child_surface.add_pending_child(grandchild_resolved);
        }
        {
            let grandchild_surface = state
                .objects
                .get_mut(grandchild)
                .downcast_mut::<WlSurface>()
                .unwrap();
            grandchild_surface.assign_subsurface(grandchild_subsurface, child_resolved);
            grandchild_surface.set_subsurface_position(11, 13);
            grandchild_surface.test_map(ObjectId::from(112usize), 3, 4, 8, 6);
        }
        assert!(root_resolved.apply_pending_tree_state(&mut state));
        assert!(child_resolved.apply_pending_tree_state(&mut state));

        let mut snapshots = Vec::new();
        let root_resolved = root(&state, root_object_id);
        collect_surface_snapshots(&mut state, root_resolved, 0, 0, true, &mut snapshots);

        let positions: Vec<_> = snapshots
            .iter()
            .map(|snapshot| (snapshot.x, snapshot.y))
            .collect();
        assert_eq!(positions, vec![(100, 200), (106, 209), (120, 226)]);
    }

    #[test]
    fn collect_cursor_surface_snapshots_walks_cursor_subsurface_tree() {
        let mut state = state_for_tests();
        let root_object_id = insert_surface(&mut state, 1);
        let child = insert_surface(&mut state, 2);
        let root_resolved = root(&state, root_object_id);
        let child_resolved = root(&state, child);
        let child_subsurface =
            insert_subsurface(&mut state, WlSubsurfaceId::from(81), child, root_object_id);

        {
            let root_surface = state
                .objects
                .get_mut(root_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            root_surface.test_map(ObjectId::from(130usize), 10, 15, 20, 20);
            root_surface.add_pending_child(child_resolved);
            assert!(root_surface.restack_child_relative(child_resolved, None, true));
        }
        {
            let child_surface = state
                .objects
                .get_mut(child)
                .downcast_mut::<WlSurface>()
                .unwrap();
            child_surface.assign_subsurface(child_subsurface, root_resolved);
            child_surface.set_subsurface_position(4, 5);
            child_surface.test_map(ObjectId::from(131usize), 0, 0, 8, 9);
        }
        assert!(root_resolved.apply_pending_tree_state(&mut state));

        state.seats.seat0.set_cursor_surface(
            crate::clients::Resolved::new(
                ClientId::from_raw(1),
                WlSurfaceId::from(1),
                root_object_id,
            ),
            3,
            4,
        );
        let snapshots = collect_cursor_surface_snapshots(&mut state, crate::seats::SeatId::SEAT0);

        let ids: Vec<_> = snapshots
            .iter()
            .map(|snapshot| {
                snapshot
                    .surface
                    .expect("snapshot carries resolved surface")
                    .wayland_id()
            })
            .collect();
        assert_eq!(ids, vec![WlSurfaceId::from(1), WlSurfaceId::from(2)]);
    }

    #[test]
    fn collect_surface_snapshots_places_popups_relative_to_parent_without_root_clip() {
        let mut state = state_for_tests();
        let client_id = ClientId::from_raw(1);
        let (parent_wl, parent_xdg) = insert_test_xdg_surface(
            &mut state,
            client_id,
            WlSurfaceId::from(90),
            XdgSurfaceId::from(91),
        );
        let (popup_wl, popup_xdg) = insert_test_xdg_surface(
            &mut state,
            client_id,
            WlSurfaceId::from(92),
            XdgSurfaceId::from(93),
        );
        let (nested_wl, nested_xdg) = insert_test_xdg_surface(
            &mut state,
            client_id,
            WlSurfaceId::from(94),
            XdgSurfaceId::from(95),
        );

        state
            .objects
            .get_mut(parent_wl.object_id())
            .downcast_mut::<WlSurface>()
            .unwrap()
            .test_map(ObjectId::from(300usize), 640, 0, 640, 800);
        state
            .objects
            .get_mut(parent_wl.object_id())
            .downcast_mut::<WlSurface>()
            .unwrap()
            .set_root_position(640, 0);
        state
            .objects
            .get_mut(popup_wl.object_id())
            .downcast_mut::<WlSurface>()
            .unwrap()
            .test_map(ObjectId::from(301usize), 0, 0, 299, 457);
        state
            .objects
            .get_mut(nested_wl.object_id())
            .downcast_mut::<WlSurface>()
            .unwrap()
            .test_map(ObjectId::from(302usize), 0, 0, 110, 140);

        let popup_object_id = state.insert_object(XdgPopup::new(
            XdgPopupId::from(96),
            popup_xdg,
            Some(parent_xdg),
            PositionerState::default(),
            7,
        ));
        let popup = crate::clients::Resolved::new(client_id, XdgPopupId::from(96), popup_object_id);
        state
            .objects
            .get_mut(popup_object_id)
            .downcast_mut::<XdgPopup>()
            .unwrap()
            .apply_acked_configure(crate::region::RectI { x: 387, y: 40, width: 253, height: 411 });
        state
            .objects
            .get_mut(popup_xdg.object_id())
            .downcast_mut::<XdgSurface>()
            .unwrap()
            .test_set_current_window_geometry(Some(crate::region::RectI {
                x: 23,
                y: 21,
                width: 253,
                height: 411,
            }));
        state
            .objects
            .get_mut(popup_xdg.object_id())
            .downcast_mut::<XdgSurface>()
            .unwrap()
            .test_set_popup_role(popup);
        state
            .objects
            .get_mut(parent_xdg.object_id())
            .downcast_mut::<XdgSurface>()
            .unwrap()
            .add_popup_child(popup);

        let nested_popup_object_id = state.insert_object(XdgPopup::new(
            XdgPopupId::from(97),
            nested_xdg,
            Some(popup_xdg),
            PositionerState::default(),
            7,
        ));
        let nested_popup =
            crate::clients::Resolved::new(client_id, XdgPopupId::from(97), nested_popup_object_id);
        state
            .objects
            .get_mut(nested_popup_object_id)
            .downcast_mut::<XdgPopup>()
            .unwrap()
            .apply_acked_configure(crate::region::RectI { x: 50, y: 60, width: 100, height: 120 });
        state
            .objects
            .get_mut(nested_xdg.object_id())
            .downcast_mut::<XdgSurface>()
            .unwrap()
            .test_set_current_window_geometry(Some(crate::region::RectI {
                x: 5,
                y: 6,
                width: 100,
                height: 120,
            }));
        state
            .objects
            .get_mut(nested_xdg.object_id())
            .downcast_mut::<XdgSurface>()
            .unwrap()
            .test_set_popup_role(nested_popup);
        state
            .objects
            .get_mut(popup_xdg.object_id())
            .downcast_mut::<XdgSurface>()
            .unwrap()
            .add_popup_child(nested_popup);

        let mut snapshots = Vec::new();
        collect_surface_snapshots(&mut state, parent_wl, 0, 0, true, &mut snapshots);

        let positions: Vec<_> = snapshots
            .iter()
            .map(|snapshot| (snapshot.x, snapshot.y))
            .collect();
        let clip_flags: Vec<_> = snapshots
            .iter()
            .map(|snapshot| snapshot.inherit_root_clip)
            .collect();
        assert_eq!(positions, vec![(640, 0), (1004, 19), (1049, 73)]);
        assert_eq!(clip_flags, vec![true, false, false]);
    }

    #[test]
    fn collect_surface_snapshots_stops_at_max_surface_tree_depth() {
        use crate::wayland_objects::wl_surface::MAX_SURFACE_TREE_DEPTH;

        let mut state = state_for_tests();
        let total = MAX_SURFACE_TREE_DEPTH + 6;
        let mut object_ids = Vec::with_capacity(total);
        for i in 0..total {
            let object_id = insert_surface(&mut state, (i + 1) as u32);
            state
                .objects
                .get_mut(object_id)
                .downcast_mut::<WlSurface>()
                .unwrap()
                .test_map(ObjectId::from(1000 + i), 0, 0, 10, 10);
            object_ids.push(object_id);
        }

        for i in 1..total {
            let parent_id = object_ids[i - 1];
            let child_id = object_ids[i];
            let parent_resolved = root(&state, parent_id);
            let child_resolved = root(&state, child_id);
            let subsurface = insert_subsurface(
                &mut state,
                WlSubsurfaceId::from((1000 + i) as u32),
                child_id,
                parent_id,
            );
            state
                .objects
                .get_mut(child_id)
                .downcast_mut::<WlSurface>()
                .unwrap()
                .assign_subsurface(subsurface, parent_resolved);
            state
                .objects
                .get_mut(parent_id)
                .downcast_mut::<WlSurface>()
                .unwrap()
                .add_pending_child(child_resolved);
            assert!(parent_resolved.apply_pending_tree_state(&mut state));
        }

        let root_resolved = root(&state, object_ids[0]);
        let mut snapshots = Vec::new();
        collect_surface_snapshots(&mut state, root_resolved, 0, 0, true, &mut snapshots);
        assert_eq!(snapshots.len(), MAX_SURFACE_TREE_DEPTH + 1);

        let first_child = root(&state, object_ids[1]);
        let mut peeked = Vec::new();
        peek_surface_tree(&state, first_child, 0, 0, true, &mut peeked, 1);
        assert_eq!(peeked.len(), MAX_SURFACE_TREE_DEPTH);
    }
}

#[cfg(test)]
mod output_disable_tests {
    #[test]
    fn a_failed_disable_still_attempts_every_output() {
        let mut attempted = Vec::new();
        super::apply_output_disables(&[4, 9, 2], |crtc_id| {
            attempted.push(crtc_id);
            Err(format!("forced failure {crtc_id}"))
        });
        assert_eq!(attempted, [4, 9, 2]);
    }
}

#[cfg(test)]
mod crtc_assignment_tests {
    use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

    use crate::kms::{
        AtomicCommitFlags, AtomicReq, ConnectorId, ConnectorState, CrtcId, FbId, Mode, ModeFlags,
        ModeInfo, ModeTypeFlags, PlaneId, PlaneType, PropId,
    };

    use super::{
        append_cursor_hotspot_properties, append_pending_crtc_properties, assign_crtcs,
        build_multi_crtc_restore_request, crtcs_to_reset, filter_supported_connector_modes,
        intersect_scanout_modifiers, known_format, output_disable_request, output_pause_reset_plan,
        restore_crtcs_to_reset, scanout_max_bpc, stale_non_primary_planes, Connector,
        ConnectorHdrProperties, ConnectorInUse, ConnectorLinkStatus, ConnectorMaxBpc, Crtc,
        CrtcChoice, CrtcColorProperties, Drm, DrmFourcc, Geometry, Modifier, PendingCrtcCommit,
        Plane, PlaneFormat, Property, RestoreModesetTarget,
    };

    fn crtc_handle(id: u32) -> CrtcId {
        CrtcId::new(id).unwrap()
    }

    fn prop(id: u32) -> PropId {
        PropId::new(id).unwrap()
    }

    fn test_crtc(id: u32, index: usize, active: bool, primary: u32) -> (CrtcId, Crtc) {
        let handle = crtc_handle(id);
        let crtc = Crtc {
            handle,
            index,
            possible_planes: HashSet::from([PlaneId::new(primary).unwrap()]),
            active,
            active_prop: Some(prop(900)),
            current_mode: None,
            owned_mode_blob_id: None,
            mode_id_prop: Some(prop(901)),
            color: CrtcColorProperties {
                gamma_lut: None,
                gamma_lut_size: 0,
                degamma_lut: None,
                ctm: None,
            },
            vrr_enabled_prop: None,
            vrr_enabled: false,
        };
        (handle, crtc)
    }

    fn test_primary_plane(id: u32) -> (PlaneId, Plane) {
        let handle = PlaneId::new(id).unwrap();
        let value = |id| Property { value: 0, handle: prop(id) };
        let geometry = || Geometry {
            x: value(910),
            y: value(911),
            width: value(912),
            height: value(913),
        };
        let format = PlaneFormat {
            format: known_format(DrmFourcc::Xrgb8888).unwrap().clone(),
            modifiers: BTreeSet::from([Modifier::INVALID]),
        };
        let plane = Plane {
            handle,
            kind: PlaneType::Primary,
            crtc: geometry(),
            src: geometry(),
            formats: HashMap::from([(DrmFourcc::Xrgb8888, format)]),
            possible_crtcs: 0,
            crtc_handle: None,
            fb_id: prop(920),
            crtc_id: prop(921),
            in_fence_fd: None,
            fb_damage_clips: None,
            fb_handle: None,
            hotspot_x: None,
            hotspot_y: None,
            size_hints: Vec::new(),
            yuv: super::YuvPlaneProps::default(),
            zpos: None,
            color_pipelines: Default::default(),
        };
        (handle, plane)
    }

    fn test_connector(
        id: u32,
        state: ConnectorState,
        crtcs: &[u32],
        current: Option<u32>,
    ) -> (ConnectorId, Connector) {
        let handle = ConnectorId::new(id).unwrap();
        let connector = Connector {
            handler: handle,
            edid: None,
            crtcs: crtcs.iter().copied().map(crtc_handle).collect(),
            preferred_mode: None,
            modes: Vec::new(),
            state,
            mm_width: 0,
            mm_height: 0,
            model_name: None,
            manufacturer_id: String::new(),
            interface_name: format!("DP-{id}"),
            non_desktop: false,
            panel_orientation: None,
            vrr_capable: false,
            crtc_id_prop: Some(prop(930)),
            current_crtc: current.map(crtc_handle),
            max_bpc: None,
            cta: Default::default(),
            hdr: None,
            content_type_prop: None,
            link_status: None,
        };
        (handle, connector)
    }

    /// (connector id, CRTC id) of every selected output.
    fn selection(
        connectors: Vec<(ConnectorId, Connector)>,
        crtcs: &[(u32, bool)],
    ) -> Vec<(u32, u32)> {
        let planes: BTreeMap<_, _> = crtcs
            .iter()
            .map(|(id, _)| test_primary_plane(id + 100))
            .collect();
        let crtcs: BTreeMap<_, _> = crtcs
            .iter()
            .enumerate()
            .map(|(index, (id, active))| test_crtc(*id, index, *active, id + 100))
            .collect();
        let connectors: BTreeMap<_, _> = connectors.into_iter().collect();
        Drm::find_valid_connectors(&connectors, &crtcs, &planes, &HashSet::new())
            .iter()
            .map(|in_use| (in_use.connector.handler.raw(), in_use.crtc_id()))
            .collect()
    }

    #[test]
    fn a_connected_monitor_on_an_inactive_crtc_is_selected_and_needs_a_full_modeset() {
        use ConnectorState::Connected;

        let planes: BTreeMap<_, _> = [test_primary_plane(140)].into_iter().collect();
        let crtcs: BTreeMap<_, _> = [test_crtc(40, 0, false, 140)].into_iter().collect();
        let connectors: BTreeMap<_, _> = [test_connector(7, Connected, &[40], Some(40))]
            .into_iter()
            .collect();
        let selected = Drm::find_valid_connectors(&connectors, &crtcs, &planes, &HashSet::new());
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].crtc_id(), 40);
        assert!(!selected[0].inherits_live_crtc());
        assert_eq!(
            crtcs_to_reset(&selected, &crtcs, &connectors, &planes),
            BTreeSet::from([crtc_handle(40)])
        );

        // Routed nowhere and every CRTC off: still selected.
        let connectors: BTreeMap<_, _> = [test_connector(7, Connected, &[40], None)]
            .into_iter()
            .collect();
        assert_eq!(
            Drm::find_valid_connectors(&connectors, &crtcs, &planes, &HashSet::new()).len(),
            1
        );
    }

    #[test]
    fn a_monitor_already_lit_on_its_crtc_keeps_it_without_a_modeset() {
        use ConnectorState::Connected;

        let planes: BTreeMap<_, _> = [test_primary_plane(140), test_primary_plane(141)]
            .into_iter()
            .collect();
        let (_, crtc40) = test_crtc(40, 0, false, 140);
        let (_, mut crtc41) = test_crtc(41, 1, true, 141);
        crtc41.current_mode = Some(test_mode(1920, 1080));
        let crtcs: BTreeMap<_, _> = [(crtc40.handle, crtc40), (crtc41.handle, crtc41)]
            .into_iter()
            .collect();
        // The connector can use both CRTCs and is lit on the second one.
        let (conn_handle, mut conn) = test_connector(7, Connected, &[40, 41], Some(41));
        conn.preferred_mode = Some(test_mode(1920, 1080));
        let connectors: BTreeMap<_, _> = [(conn_handle, conn)].into_iter().collect();
        let selected = Drm::find_valid_connectors(&connectors, &crtcs, &planes, &HashSet::new());
        assert_eq!(selected[0].crtc_id(), 41);
        assert!(selected[0].inherits_live_crtc());
        assert!(crtcs_to_reset(&selected, &crtcs, &connectors, &planes).is_empty());
    }

    #[test]
    fn a_disconnected_connector_is_not_selected() {
        let connectors = vec![test_connector(7, ConnectorState::Disconnected, &[40], Some(40))];
        assert!(selection(connectors, &[(40, true)]).is_empty());
    }

    #[test]
    fn an_earlier_connector_with_a_choice_does_not_starve_a_later_one() {
        use ConnectorState::Connected;

        // Connector 7 can use both CRTCs; connector 8 only the first.
        let connectors = vec![
            test_connector(7, Connected, &[40, 41], None),
            test_connector(8, Connected, &[40], None),
        ];
        assert_eq!(selection(connectors, &[(40, false), (41, false)]), [(7, 41), (8, 40)]);

        // Even when connector 7 is currently lit on the contested CRTC.
        let connectors = vec![
            test_connector(7, Connected, &[40, 41], Some(40)),
            test_connector(8, Connected, &[40], None),
        ];
        assert_eq!(selection(connectors, &[(40, true), (41, false)]), [(7, 41), (8, 40)]);
    }

    #[test]
    fn a_moved_connector_resets_the_crtc_it_leaves() {
        use ConnectorState::Connected;

        let planes: BTreeMap<_, _> = [test_primary_plane(140), test_primary_plane(141)]
            .into_iter()
            .collect();
        let crtcs: BTreeMap<_, _> = [test_crtc(40, 0, true, 140), test_crtc(41, 1, false, 141)]
            .into_iter()
            .collect();
        let connectors: BTreeMap<_, _> = [
            test_connector(7, Connected, &[40, 41], Some(40)),
            test_connector(8, Connected, &[40], None),
        ]
        .into_iter()
        .collect();
        let selected = Drm::find_valid_connectors(&connectors, &crtcs, &planes, &HashSet::new());
        assert_eq!(
            crtcs_to_reset(&selected, &crtcs, &connectors, &planes),
            BTreeSet::from([crtc_handle(40), crtc_handle(41)])
        );
    }

    fn test_mode(width: u16, height: u16) -> Mode {
        Mode::from_raw(ModeInfo { hdisplay: width, vdisplay: height, ..ModeInfo::default() })
    }

    #[test]
    fn a_reprobe_reports_outputs_whose_monitor_left_or_changed() {
        use ConnectorState::{Connected, Disconnected};

        let with_modes = |(handle, mut connector): (ConnectorId, Connector),
                          modes: &[(u16, u16)]| {
            connector.modes = modes.iter().map(|(w, h)| test_mode(*w, *h)).collect();
            (handle, connector)
        };
        let connectors: BTreeMap<_, _> = [
            with_modes(test_connector(7, Connected, &[40], Some(40)), &[(1920, 1080), (1280, 720)]),
            with_modes(test_connector(8, Disconnected, &[41], Some(41)), &[]),
            // Another monitor on the same connector: the old mode is not offered.
            with_modes(test_connector(9, Connected, &[42], Some(42)), &[(2560, 1440)]),
        ]
        .into_iter()
        .collect();
        let handle = |id| ConnectorId::new(id).unwrap();
        let outputs = [
            (40, handle(7), test_mode(1920, 1080)),
            (41, handle(8), test_mode(1920, 1080)),
            (42, handle(9), test_mode(1920, 1080)),
            // The connector object itself is gone (MST).
            (43, handle(10), test_mode(1920, 1080)),
        ];
        assert_eq!(super::unplugged_outputs(outputs.into_iter(), &connectors), [41, 42, 43]);
    }

    #[test]
    fn assignment_keeps_current_crtcs_and_moves_one_only_when_needed() {
        let choice =
            |current, candidates: &[u32]| CrtcChoice { current, candidates: candidates.to_vec() };

        // Nothing contested: everyone keeps the current CRTC.
        assert_eq!(
            assign_crtcs(&[choice(Some(2), &[1, 2]), choice(Some(1), &[1, 2])]),
            [Some(2), Some(1)]
        );
        // A chain: the third connector fits only if the first two both move.
        assert_eq!(
            assign_crtcs(&[choice(Some(1), &[1, 2]), choice(Some(2), &[2, 3]), choice(None, &[1])]),
            [Some(2), Some(3), Some(1)]
        );
        // More connectors than CRTCs: the ones already lit stay, the extra one gets none.
        assert_eq!(assign_crtcs(&[choice(None, &[1]), choice(Some(1), &[1])]), [None, Some(1)]);
        // A current CRTC outside the candidates is not kept.
        assert_eq!(assign_crtcs(&[choice(Some(9), &[1])]), [Some(1)]);
    }

    #[test]
    fn primary_plane_modifiers_selects_per_format_modifiers_not_xrgb8888() {
        let (_, mut plane) = test_primary_plane(140);
        plane.formats.insert(
            DrmFourcc::Xrgb8888,
            PlaneFormat {
                format: known_format(DrmFourcc::Xrgb8888).unwrap().clone(),
                modifiers: BTreeSet::from([Modifier::LINEAR]),
            },
        );
        let ten_bit_modifier = Modifier(0x1234);
        plane.formats.insert(
            DrmFourcc::Xrgb2101010,
            PlaneFormat {
                format: known_format(DrmFourcc::Xrgb2101010).unwrap().clone(),
                modifiers: BTreeSet::from([ten_bit_modifier]),
            },
        );
        let (_, crtc) = test_crtc(40, 0, false, 140);
        let (_, connector) = test_connector(7, ConnectorState::Connected, &[40], None);
        let in_use = ConnectorInUse {
            crtc,
            connector,
            planes: vec![plane],
            primary_plane_index: 0,
            cursor_plane_index: None,
            overlay_plane_indices: Vec::new(),
        };

        assert_eq!(
            in_use.primary_plane_modifiers(DrmFourcc::Xrgb8888),
            Some(&BTreeSet::from([Modifier::LINEAR]))
        );
        let ten_bit_modifiers = in_use
            .primary_plane_modifiers(DrmFourcc::Xrgb2101010)
            .expect("Xrgb2101010 modifiers present");
        assert_eq!(ten_bit_modifiers, &BTreeSet::from([ten_bit_modifier]));
        assert_eq!(in_use.primary_plane_modifiers(DrmFourcc::Xbgr2101010), None);

        assert_eq!(
            intersect_scanout_modifiers(
                &[Modifier::LINEAR.0, ten_bit_modifier.0],
                ten_bit_modifiers
            ),
            vec![ten_bit_modifier]
        );
        assert!(intersect_scanout_modifiers(&[Modifier::LINEAR.0], ten_bit_modifiers).is_empty());
    }

    #[test]
    fn intersect_scanout_modifiers_handles_invalid_wildcard_without_mixing_invalid_and_explicit() {
        let wildcard = BTreeSet::from([Modifier::INVALID]);
        let custom = Modifier(0x1234);

        assert_eq!(
            intersect_scanout_modifiers(
                &[Modifier::INVALID.0, Modifier::LINEAR.0, custom.0],
                &wildcard,
            ),
            vec![Modifier::INVALID]
        );
        assert_eq!(
            intersect_scanout_modifiers(&[Modifier::LINEAR.0, custom.0], &wildcard),
            vec![Modifier::LINEAR]
        );
        assert_eq!(intersect_scanout_modifiers(&[custom.0], &wildcard), vec![custom]);
        assert!(intersect_scanout_modifiers(&[], &wildcard).is_empty());
    }

    fn test_typed_plane(
        id: u32,
        kind: PlaneType,
        fourcc: DrmFourcc,
        crtc_handle: Option<CrtcId>,
    ) -> (PlaneId, Plane) {
        let (handle, mut plane) = test_primary_plane(id);
        plane.kind = kind;
        plane.crtc_handle = crtc_handle;
        plane.formats = HashMap::from([(
            fourcc,
            PlaneFormat {
                format: known_format(fourcc).unwrap().clone(),
                modifiers: BTreeSet::from([Modifier::INVALID]),
            },
        )]);
        (handle, plane)
    }

    #[test]
    fn shared_primary_and_cursor_planes_are_claimed_disjointly_across_crtcs() {
        use ConnectorState::Connected;

        let p0 = PlaneId::new(100).unwrap();
        let p1 = PlaneId::new(101).unwrap();
        let c0 = PlaneId::new(200).unwrap();
        let o0 = PlaneId::new(300).unwrap();
        let planes: BTreeMap<_, _> = [
            test_primary_plane(100),
            test_primary_plane(101),
            test_typed_plane(200, PlaneType::Cursor, DrmFourcc::Argb8888, None),
            test_typed_plane(300, PlaneType::Overlay, DrmFourcc::Xrgb8888, Some(crtc_handle(40))),
        ]
        .into_iter()
        .collect();

        let (_, mut crtc0) = test_crtc(40, 0, false, 100);
        crtc0.possible_planes = HashSet::from([p0, p1, c0, o0]);
        let (_, mut crtc1) = test_crtc(41, 1, false, 100);
        crtc1.possible_planes = HashSet::from([p0, c0, o0]);
        let crtcs: BTreeMap<_, _> = [(crtc0.handle, crtc0), (crtc1.handle, crtc1)]
            .into_iter()
            .collect();

        let connectors: BTreeMap<_, _> =
            [test_connector(7, Connected, &[40], None), test_connector(8, Connected, &[41], None)]
                .into_iter()
                .collect();

        let selected = Drm::find_valid_connectors(&connectors, &crtcs, &planes, &HashSet::new());
        assert_eq!(selected.len(), 2);

        let out0 = selected
            .iter()
            .find(|o| o.crtc_id() == 40)
            .expect("CRTC 40 selected");
        let out1 = selected
            .iter()
            .find(|o| o.crtc_id() == 41)
            .expect("CRTC 41 selected");

        // CRTC 0 accepts {P0, P1} while CRTC 1 accepts only {P0}, so bipartite matching assigns
        // CRTC 0 -> P1 and CRTC 1 -> P0 with zero starvation.
        assert_eq!(out0.primary_plane().0.handle, p1);
        assert_eq!(out1.primary_plane().0.handle, p0);

        // Only one output can claim the single shared cursor plane.
        let cursor_claims: Vec<PlaneId> = selected
            .iter()
            .filter_map(|o| o.cursor_plane().map(|p| p.handle))
            .collect();
        assert_eq!(cursor_claims, vec![c0]);

        // CRTC 1's planes must NOT include CRTC 0's primary, CRTC 0's attached overlay, or an
        // unclaimed cursor plane if CRTC 0 owns it (and vice versa).
        let handles0: HashSet<PlaneId> = out0.planes.iter().map(|p| p.handle).collect();
        let handles1: HashSet<PlaneId> = out1.planes.iter().map(|p| p.handle).collect();
        assert!(handles0.is_disjoint(&handles1));
        assert!(handles0.contains(&o0));
        assert!(!handles1.contains(&p1));
        assert!(!handles1.contains(&o0));
    }

    #[test]
    fn hotplug_excludes_planes_already_claimed_by_existing_outputs() {
        use ConnectorState::Connected;

        let p0 = PlaneId::new(100).unwrap();
        let p2 = PlaneId::new(102).unwrap();
        let c0 = PlaneId::new(200).unwrap();
        let c2 = PlaneId::new(202).unwrap();
        let planes: BTreeMap<_, _> = [
            test_primary_plane(100),
            test_primary_plane(102),
            test_typed_plane(200, PlaneType::Cursor, DrmFourcc::Argb8888, None),
            test_typed_plane(202, PlaneType::Cursor, DrmFourcc::Argb8888, None),
        ]
        .into_iter()
        .collect();

        // CRTC 41 shares P0 and C0 with an already-live CRTC 40; CRTC 42 has free P2 and C2.
        let (_, mut crtc1) = test_crtc(41, 1, false, 100);
        crtc1.possible_planes = HashSet::from([p0, c0]);
        let (_, mut crtc2) = test_crtc(42, 2, false, 102);
        crtc2.possible_planes = HashSet::from([p2, c2]);
        let crtcs: BTreeMap<_, _> = [(crtc1.handle, crtc1), (crtc2.handle, crtc2)]
            .into_iter()
            .collect();

        let connectors: BTreeMap<_, _> = [test_connector(8, Connected, &[41, 42], None)]
            .into_iter()
            .collect();
        let claimed = HashSet::from([p0, c0]);

        let selected = Drm::find_valid_connectors(&connectors, &crtcs, &planes, &claimed);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].crtc_id(), 42);
        assert_eq!(selected[0].primary_plane().0.handle, p2);
        assert_eq!(selected[0].cursor_plane().map(|p| p.handle), Some(c2));
    }

    #[test]
    fn append_cursor_hotspot_properties_writes_signed_hotspot_and_zero_when_hidden() {
        let (_, mut plane) = test_typed_plane(200, PlaneType::Cursor, DrmFourcc::Argb8888, None);
        plane.hotspot_x = Some(prop(950));
        plane.hotspot_y = Some(prop(951));

        let mut shown = AtomicReq::new();
        append_cursor_hotspot_properties(&mut shown, &plane, Some((12, 18)));
        assert_eq!(shown.objects(), &[200]);
        assert_eq!(shown.count_props_per_object(), &[2]);
        assert_eq!(shown.props(), &[950, 951]);
        assert_eq!(shown.values(), &[12, 18]);

        let mut signed = AtomicReq::new();
        append_cursor_hotspot_properties(&mut signed, &plane, Some((-3, 7)));
        assert_eq!(signed.values(), &[(-3i64) as u64, 7]);

        let mut hidden = AtomicReq::new();
        append_cursor_hotspot_properties(&mut hidden, &plane, None);
        assert_eq!(hidden.objects(), &[200]);
        assert_eq!(hidden.count_props_per_object(), &[2]);
        assert_eq!(hidden.props(), &[950, 951]);
        assert_eq!(hidden.values(), &[0, 0]);
    }

    fn req_prop_value(req: &AtomicReq, obj_id: u32, prop_id: u32) -> Option<u64> {
        let pos = req.objects().iter().position(|&id| id == obj_id)?;
        let start: usize = req.count_props_per_object()[..pos]
            .iter()
            .map(|&count| count as usize)
            .sum();
        let end = start + req.count_props_per_object()[pos] as usize;
        req.props()[start..end]
            .iter()
            .position(|&prop| prop == prop_id)
            .map(|idx| req.values()[start + idx])
    }

    #[test]
    fn filter_supported_connector_modes_skips_interlaced_preferred_and_picks_progressive() {
        let make_mode = |width: u16, height: u16, flags: u32, mode_type: u32| -> Mode {
            Mode::from_raw(ModeInfo {
                clock: 148_500,
                hdisplay: width,
                vdisplay: height,
                htotal: width + 280,
                vtotal: height + 45,
                flags,
                type_: mode_type,
                ..ModeInfo::default()
            })
        };

        let interlaced_preferred =
            make_mode(1920, 1080, ModeFlags::INTERLACE.bits(), ModeTypeFlags::PREFERRED.bits());
        let progressive = make_mode(1920, 1080, 0, 0);
        let (modes, preferred) =
            filter_supported_connector_modes(&[interlaced_preferred, progressive]);
        assert_eq!(modes, vec![progressive]);
        assert_eq!(preferred, Some(progressive));
    }

    #[test]
    fn filter_supported_connector_modes_picks_highest_refresh_at_preferred_resolution() {
        let make_mode = |width: u16, height: u16, clock_khz: u32, mode_type: u32| -> Mode {
            Mode::from_raw(ModeInfo {
                clock: clock_khz,
                hdisplay: width,
                vdisplay: height,
                htotal: width + 160,
                vtotal: height + 62,
                type_: mode_type,
                ..ModeInfo::default()
            })
        };

        let uhd_60_preferred = make_mode(3840, 2160, 533_250, ModeTypeFlags::PREFERRED.bits());
        let uhd_120 = make_mode(3840, 2160, 1_066_500, 0);
        let uhd_240 = make_mode(3840, 2160, 2_133_000, 0);
        let fhd_360 = make_mode(1920, 1080, 900_000, 0);

        let all = [uhd_60_preferred, uhd_120, uhd_240, fhd_360];
        let (_modes, preferred) = filter_supported_connector_modes(&all);
        assert_eq!(preferred, Some(uhd_240));

        let ordered = super::preferred_resolution_modes_by_refresh(&all);
        assert_eq!(ordered, vec![uhd_240, uhd_120, uhd_60_preferred]);
    }

    #[test]
    fn non_desktop_connector_is_skipped_by_find_valid_connectors() {
        let planes: BTreeMap<_, _> = [test_primary_plane(140)].into_iter().collect();
        let crtcs: BTreeMap<_, _> = [test_crtc(40, 0, false, 140)].into_iter().collect();
        let (handle, mut connector) = test_connector(7, ConnectorState::Connected, &[40], Some(40));
        connector.non_desktop = true;
        let connectors: BTreeMap<_, _> = [(handle, connector)].into_iter().collect();
        assert!(
            Drm::find_valid_connectors(&connectors, &crtcs, &planes, &HashSet::new()).is_empty()
        );
    }

    #[test]
    fn scanout_max_bpc_normalizes_eight_bit_and_ten_bit() {
        let (_, plane) = test_primary_plane(140);
        let (_, crtc) = test_crtc(40, 0, false, 140);
        let (_, mut connector) = test_connector(7, ConnectorState::Connected, &[40], None);
        connector.max_bpc = Some(ConnectorMaxBpc { handle: prop(960), min: 6, max: 12 });
        let mut in_use = ConnectorInUse {
            crtc,
            connector,
            planes: vec![plane],
            primary_plane_index: 0,
            cursor_plane_index: None,
            overlay_plane_indices: Vec::new(),
        };

        assert_eq!(scanout_max_bpc(&in_use, DrmFourcc::Xrgb8888).map(|s| s.bits), Some(8));
        assert_eq!(scanout_max_bpc(&in_use, DrmFourcc::Xrgb2101010).map(|s| s.bits), Some(10));

        in_use.connector.max_bpc = Some(ConnectorMaxBpc { handle: prop(960), min: 10, max: 12 });
        assert!(scanout_max_bpc(&in_use, DrmFourcc::Xrgb8888).is_none());
        assert_eq!(scanout_max_bpc(&in_use, DrmFourcc::Xrgb2101010).map(|s| s.bits), Some(10));

        in_use.connector.max_bpc = Some(ConnectorMaxBpc { handle: prop(960), min: 6, max: 8 });
        assert_eq!(scanout_max_bpc(&in_use, DrmFourcc::Xrgb8888).map(|s| s.bits), Some(8));
        assert!(scanout_max_bpc(&in_use, DrmFourcc::Xrgb2101010).is_none());
    }

    #[test]
    fn output_disable_request_resets_vrr_max_bpc_hdr_and_crtc_color_props() {
        let (_, plane) = test_primary_plane(140);
        let (_, mut crtc) = test_crtc(40, 0, true, 140);
        let (_, mut connector) = test_connector(7, ConnectorState::Connected, &[40], Some(40));
        let base_in_use = ConnectorInUse {
            crtc: crtc.clone(),
            connector: connector.clone(),
            planes: vec![plane.clone()],
            primary_plane_index: 0,
            cursor_plane_index: None,
            overlay_plane_indices: Vec::new(),
        };
        let without_optional = output_disable_request(&base_in_use);
        assert_eq!(req_prop_value(&without_optional, 40, 961), None);
        assert_eq!(req_prop_value(&without_optional, 40, 964), None);
        assert_eq!(req_prop_value(&without_optional, 40, 965), None);
        assert_eq!(req_prop_value(&without_optional, 40, 966), None);
        assert_eq!(req_prop_value(&without_optional, 7, 962), None);
        assert_eq!(req_prop_value(&without_optional, 7, 967), None);
        assert_eq!(req_prop_value(&without_optional, 7, 968), None);

        crtc.vrr_enabled_prop = Some(prop(961));
        crtc.vrr_enabled = true;
        crtc.color = CrtcColorProperties {
            gamma_lut: Some(prop(964)),
            gamma_lut_size: 256,
            degamma_lut: Some(prop(965)),
            ctm: Some(prop(966)),
        };
        connector.max_bpc = Some(ConnectorMaxBpc { handle: prop(962), min: 6, max: 12 });
        connector.hdr = Some(ConnectorHdrProperties {
            colorspace: prop(967),
            default_colorspace: 3,
            bt2020_rgb: 9,
            metadata: prop(968),
        });
        let mut in_use = ConnectorInUse {
            crtc,
            connector,
            planes: vec![plane],
            primary_plane_index: 0,
            cursor_plane_index: None,
            overlay_plane_indices: Vec::new(),
        };

        let req = output_disable_request(&in_use);
        assert_eq!(req_prop_value(&req, 40, 961), Some(0));
        assert_eq!(req_prop_value(&req, 40, 964), Some(0));
        assert_eq!(req_prop_value(&req, 40, 965), Some(0));
        assert_eq!(req_prop_value(&req, 40, 966), Some(0));
        assert_eq!(req_prop_value(&req, 7, 962), Some(8));
        assert_eq!(req_prop_value(&req, 7, 967), Some(3));
        assert_eq!(req_prop_value(&req, 7, 968), Some(0));

        in_use.connector.max_bpc = Some(ConnectorMaxBpc { handle: prop(962), min: 10, max: 12 });
        let clamped = output_disable_request(&in_use);
        assert_eq!(req_prop_value(&clamped, 7, 962), Some(10));
    }

    #[test]
    fn output_pause_reset_plan_builds_nonmodeset_and_modeset_plans() {
        let make_in_use = || {
            let (_, plane) = test_primary_plane(140);
            let (_, crtc) = test_crtc(40, 0, true, 140);
            let (_, connector) = test_connector(7, ConnectorState::Connected, &[40], Some(40));
            ConnectorInUse {
                crtc,
                connector,
                planes: vec![plane],
                primary_plane_index: 0,
                cursor_plane_index: None,
                overlay_plane_indices: Vec::new(),
            }
        };

        // 1. Returns None when no resettable properties exist.
        assert!(output_pause_reset_plan(&make_in_use(), false).is_none());
        assert!(output_pause_reset_plan(&make_in_use(), true).is_none());

        // 2. NONBLOCK only and no fallback when only non-modeset properties exist.
        let mut nonmodeset_only = make_in_use();
        nonmodeset_only.crtc.vrr_enabled_prop = Some(prop(963));
        nonmodeset_only.crtc.color = CrtcColorProperties {
            gamma_lut: Some(prop(964)),
            gamma_lut_size: 256,
            degamma_lut: Some(prop(965)),
            ctm: Some(prop(966)),
        };
        let plan =
            output_pause_reset_plan(&nonmodeset_only, false).expect("non-modeset plan expected");
        assert_eq!(plan.full_flags, AtomicCommitFlags::NONBLOCK);
        assert_eq!(plan.nonmodeset_flags, AtomicCommitFlags::NONBLOCK);
        assert!(plan.nonmodeset_fallback.is_none());
        assert_eq!(req_prop_value(&plan.full, 40, 963), Some(0));
        assert_eq!(req_prop_value(&plan.full, 40, 964), Some(0));
        assert_eq!(req_prop_value(&plan.full, 40, 965), Some(0));
        assert_eq!(req_prop_value(&plan.full, 40, 966), Some(0));

        let blocking_plan = output_pause_reset_plan(&nonmodeset_only, true)
            .expect("blocking non-modeset plan expected");
        assert_eq!(blocking_plan.full_flags, AtomicCommitFlags::empty());
        assert_eq!(blocking_plan.nonmodeset_flags, AtomicCommitFlags::empty());
        assert!(blocking_plan.nonmodeset_fallback.is_none());

        // 3. NONBLOCK | ALLOW_MODESET and nonmodeset_fallback == Some(...) when both exist.
        let mut both = nonmodeset_only;
        both.connector.max_bpc = Some(ConnectorMaxBpc { handle: prop(962), min: 6, max: 12 });
        both.connector.hdr = Some(ConnectorHdrProperties {
            colorspace: prop(967),
            default_colorspace: 4,
            bt2020_rgb: 9,
            metadata: prop(968),
        });
        let plan = output_pause_reset_plan(&both, false).expect("combined plan expected");
        assert_eq!(plan.full_flags, AtomicCommitFlags::NONBLOCK | AtomicCommitFlags::ALLOW_MODESET);
        assert_eq!(plan.nonmodeset_flags, AtomicCommitFlags::NONBLOCK);
        assert_eq!(req_prop_value(&plan.full, 40, 963), Some(0));
        assert_eq!(req_prop_value(&plan.full, 40, 964), Some(0));
        assert_eq!(req_prop_value(&plan.full, 40, 965), Some(0));
        assert_eq!(req_prop_value(&plan.full, 40, 966), Some(0));
        assert_eq!(req_prop_value(&plan.full, 7, 962), Some(8));
        assert_eq!(req_prop_value(&plan.full, 7, 967), Some(4));
        assert_eq!(req_prop_value(&plan.full, 7, 968), Some(0));
        let fallback = plan
            .nonmodeset_fallback
            .as_ref()
            .expect("non-modeset fallback expected");
        assert_eq!(req_prop_value(fallback, 40, 963), Some(0));
        assert_eq!(req_prop_value(fallback, 40, 964), Some(0));
        assert_eq!(req_prop_value(fallback, 40, 965), Some(0));
        assert_eq!(req_prop_value(fallback, 40, 966), Some(0));
        assert_eq!(req_prop_value(fallback, 7, 962), None);
        assert_eq!(req_prop_value(fallback, 7, 967), None);
        assert_eq!(req_prop_value(fallback, 7, 968), None);

        let blocking_both =
            output_pause_reset_plan(&both, true).expect("blocking combined plan expected");
        assert_eq!(blocking_both.full_flags, AtomicCommitFlags::ALLOW_MODESET);
        assert_eq!(blocking_both.nonmodeset_flags, AtomicCommitFlags::empty());
        assert!(blocking_both.nonmodeset_fallback.is_some());

        // 4. NONBLOCK | ALLOW_MODESET and nonmodeset_fallback == None when only modeset props exist.
        let mut modeset_only = make_in_use();
        modeset_only.connector.max_bpc =
            Some(ConnectorMaxBpc { handle: prop(962), min: 10, max: 12 });
        modeset_only.connector.hdr = Some(ConnectorHdrProperties {
            colorspace: prop(967),
            default_colorspace: 5,
            bt2020_rgb: 9,
            metadata: prop(968),
        });
        let plan =
            output_pause_reset_plan(&modeset_only, false).expect("modeset-only plan expected");
        assert_eq!(plan.full_flags, AtomicCommitFlags::NONBLOCK | AtomicCommitFlags::ALLOW_MODESET);
        assert!(plan.nonmodeset_fallback.is_none());
        assert_eq!(req_prop_value(&plan.full, 7, 962), Some(10));
        assert_eq!(req_prop_value(&plan.full, 7, 967), Some(5));
        assert_eq!(req_prop_value(&plan.full, 7, 968), Some(0));
    }

    #[test]
    fn primary_plane_props_matches_plane_handles() {
        let (_, mut plane) = test_primary_plane(140);
        plane.src = Geometry {
            x: Property { value: 0, handle: prop(914) },
            y: Property { value: 0, handle: prop(915) },
            width: Property { value: 0, handle: prop(916) },
            height: Property { value: 0, handle: prop(917) },
        };
        plane.in_fence_fd = Some(prop(922));
        plane.fb_damage_clips = Some(prop(923));
        plane.color_pipelines.prop = Some(prop(924));

        let props = plane.commit_props();
        assert_eq!(props.handle, plane.handle);
        assert_eq!(props.fb_id, plane.fb_id);
        assert_eq!(props.crtc_id, plane.crtc_id);
        assert_eq!(props.in_fence_fd, Some(prop(922)));
        assert_eq!(props.fb_damage_clips, Some(prop(923)));
        assert_eq!(props.color_pipeline, Some(prop(924)));

        let (_, crtc) = test_crtc(40, 0, true, 140);
        let (_, connector) = test_connector(7, ConnectorState::Connected, &[40], Some(40));
        let in_use = ConnectorInUse {
            crtc,
            connector,
            planes: vec![plane],
            primary_plane_index: 0,
            cursor_plane_index: None,
            overlay_plane_indices: Vec::new(),
        };
        let mut req = AtomicReq::new();
        super::append_modeset_request(
            &mut req,
            &in_use,
            1,
            FbId::new(50).unwrap(),
            (1920, 1080),
            (1920, 1080),
            None,
        );
        assert_eq!(req_prop_value(&req, 140, 924), Some(0));
        assert_eq!(
            props.geometry_props,
            [
                prop(910),
                prop(911),
                prop(912),
                prop(913),
                prop(914),
                prop(915),
                prop(916),
                prop(917),
            ]
        );
    }

    #[test]
    fn same_drm_mode_distinguishes_timings_hskew_vscan_and_flags() {
        let mode_with = |edit: fn(&mut ModeInfo)| -> Mode {
            let mut raw = ModeInfo {
                clock: 148_500,
                hdisplay: 1920,
                hsync_start: 2008,
                hsync_end: 2052,
                htotal: 2200,
                vdisplay: 1080,
                vsync_start: 1084,
                vsync_end: 1089,
                vtotal: 1125,
                hskew: 0,
                vscan: 0,
                flags: ModeFlags::PHSYNC.bits(),
                ..ModeInfo::default()
            };
            edit(&mut raw);
            Mode::from_raw(raw)
        };

        let base = mode_with(|_| {});
        let same = mode_with(|_| {});
        assert!(super::same_drm_mode(&base, &same));

        let diff_clock = mode_with(|raw| raw.clock = 148_350);
        let diff_hsync = mode_with(|raw| raw.hsync_end = 2056);
        let diff_vsync = mode_with(|raw| raw.vtotal = 1126);
        let diff_hskew = mode_with(|raw| raw.hskew = 1);
        let diff_vscan = mode_with(|raw| raw.vscan = 2);
        let diff_flags = mode_with(|raw| raw.flags = ModeFlags::NHSYNC.bits());

        for variant in [diff_clock, diff_hsync, diff_vsync, diff_hskew, diff_vscan, diff_flags] {
            assert_eq!(variant.size(), base.size());
            assert!(!super::same_drm_mode(&base, &variant));
        }
    }

    #[test]
    fn unplugged_outputs_rejects_same_size_different_timing_and_non_desktop_swap() {
        use ConnectorState::Connected;

        let make_mode = |clock: u32, flags: u32| -> Mode {
            Mode::from_raw(ModeInfo {
                clock,
                hdisplay: 1920,
                hsync_start: 2008,
                hsync_end: 2052,
                htotal: 2200,
                vdisplay: 1080,
                vsync_start: 1084,
                vsync_end: 1089,
                vtotal: 1125,
                flags,
                ..ModeInfo::default()
            })
        };

        let old_mode = make_mode(148_500, ModeFlags::PHSYNC.bits());
        let diff_timing = make_mode(297_000, ModeFlags::NHSYNC.bits());

        let (h7, mut c7) = test_connector(7, Connected, &[40], Some(40));
        c7.modes = vec![diff_timing];

        let (h8, mut c8) = test_connector(8, Connected, &[41], Some(41));
        c8.modes = vec![old_mode];
        c8.non_desktop = true;

        let (h9, mut c9) = test_connector(9, Connected, &[42], Some(42));
        c9.modes = vec![old_mode];

        let connectors: BTreeMap<_, _> = [(h7, c7), (h8, c8), (h9, c9)].into_iter().collect();
        let outputs = [(40, h7, old_mode), (41, h8, old_mode), (42, h9, old_mode)];
        assert_eq!(super::unplugged_outputs(outputs.into_iter(), &connectors), [40, 41]);
    }

    #[test]
    fn resources_support_display_requires_both_crtcs_and_connectors() {
        let crtcs: BTreeMap<_, _> = [test_crtc(40, 0, false, 140)].into_iter().collect();
        let connectors: BTreeMap<_, _> =
            [test_connector(7, ConnectorState::Disconnected, &[40], None)]
                .into_iter()
                .collect();

        assert!(!super::resources_support_display(&BTreeMap::new(), &BTreeMap::new()));
        assert!(!super::resources_support_display(&crtcs, &BTreeMap::new()));
        assert!(!super::resources_support_display(&BTreeMap::new(), &connectors));
        assert!(super::resources_support_display(&crtcs, &connectors));
    }

    #[test]
    fn inherits_live_crtc_requires_matching_current_mode_timings() {
        let mode_with = |width: u16, height: u16, clock: u32, flags: u32| -> Mode {
            Mode::from_raw(ModeInfo {
                clock,
                hdisplay: width,
                vdisplay: height,
                flags,
                ..ModeInfo::default()
            })
        };

        let preferred = mode_with(1920, 1080, 148_500, ModeFlags::PHSYNC.bits());
        let (_, plane) = test_primary_plane(140);
        let (_, mut crtc) = test_crtc(40, 0, true, 140);
        crtc.current_mode = Some(preferred);
        let (_, mut connector) = test_connector(7, ConnectorState::Connected, &[40], Some(40));
        connector.preferred_mode = Some(preferred);

        let mut in_use = ConnectorInUse {
            crtc,
            connector,
            planes: vec![plane],
            primary_plane_index: 0,
            cursor_plane_index: None,
            overlay_plane_indices: Vec::new(),
        };
        assert!(in_use.inherits_live_crtc());

        in_use.crtc.current_mode = None;
        assert!(!in_use.inherits_live_crtc());

        in_use.crtc.current_mode = Some(mode_with(1280, 720, 148_500, ModeFlags::PHSYNC.bits()));
        assert!(!in_use.inherits_live_crtc());

        in_use.crtc.current_mode = Some(mode_with(1920, 1080, 148_350, ModeFlags::NHSYNC.bits()));
        assert!(!in_use.inherits_live_crtc());
    }

    #[test]
    fn crtcs_to_reset_includes_unused_active_and_routed_free_crtcs_without_touching_inherited() {
        use ConnectorState::{Connected, Disconnected};

        let mode = test_mode(1920, 1080);

        // CRTC 40: inherited by selected connector 7.
        // CRTC 41: unused active CRTC in free_crtcs.
        // CRTC 42: unused inactive CRTC in free_crtcs with a disconnected connector still routed.
        // CRTC 43: unused inactive CRTC in free_crtcs with a plane still attached.
        // CRTC 44: active CRTC with a routed connector and attached plane, NOT in free_crtcs (existing live output).
        let (_, p40) = test_primary_plane(140);
        let (_, p41) = test_primary_plane(141);
        let (_, p42) = test_primary_plane(142);
        let (_, mut p43) = test_primary_plane(143);
        p43.crtc_handle = Some(crtc_handle(43));
        let (_, mut p44) = test_primary_plane(144);
        p44.crtc_handle = Some(crtc_handle(44));
        let planes: BTreeMap<_, _> = [
            (p40.handle, p40),
            (p41.handle, p41),
            (p42.handle, p42),
            (p43.handle, p43),
            (p44.handle, p44),
        ]
        .into_iter()
        .collect();

        let (_, mut c40) = test_crtc(40, 0, true, 140);
        c40.current_mode = Some(mode);
        let (_, c41) = test_crtc(41, 1, true, 141);
        let (_, c42) = test_crtc(42, 2, false, 142);
        let (_, c43) = test_crtc(43, 3, false, 143);
        let (_, mut c44) = test_crtc(44, 4, true, 144);
        c44.current_mode = Some(mode);

        let free_crtcs: BTreeMap<_, _> =
            [(c40.handle, c40), (c41.handle, c41), (c42.handle, c42), (c43.handle, c43)]
                .into_iter()
                .collect();

        let (h7, mut conn7) = test_connector(7, Connected, &[40], Some(40));
        conn7.preferred_mode = Some(mode);
        let (h8, conn8) = test_connector(8, Disconnected, &[42], Some(42));
        let (h9, conn9) = test_connector(9, Connected, &[44], Some(44));
        let connectors: BTreeMap<_, _> = [(h7, conn7.clone()), (h8, conn8), (h9, conn9)]
            .into_iter()
            .collect();

        let free_connectors: BTreeMap<_, _> = [(h7, conn7)].into_iter().collect();
        let selected =
            Drm::find_valid_connectors(&free_connectors, &free_crtcs, &planes, &HashSet::new());
        assert_eq!(selected.len(), 1);
        assert!(selected[0].inherits_live_crtc());

        assert_eq!(
            crtcs_to_reset(&selected, &free_crtcs, &connectors, &planes),
            BTreeSet::from([crtc_handle(41), crtc_handle(42), crtc_handle(43)])
        );
    }

    #[test]
    fn stale_non_primary_planes_selects_overlays_on_inherited_crtcs_without_touching_primary_or_cursor(
    ) {
        let (primary_handle, primary) = test_primary_plane(140);
        let (cursor_handle, cursor) =
            test_typed_plane(240, PlaneType::Cursor, DrmFourcc::Argb8888, Some(crtc_handle(40)));
        let (overlay_handle, overlay) =
            test_typed_plane(340, PlaneType::Overlay, DrmFourcc::Xrgb8888, Some(crtc_handle(40)));

        let (_, crtc) = test_crtc(40, 0, true, 140);
        let (_, connector) = test_connector(7, ConnectorState::Connected, &[40], Some(40));
        let in_use = ConnectorInUse {
            crtc,
            connector,
            planes: vec![primary, cursor, overlay],
            primary_plane_index: 0,
            cursor_plane_index: Some(1),
            overlay_plane_indices: Vec::new(),
        };

        let overlays_only: Vec<_> = stale_non_primary_planes(&in_use, false)
            .into_iter()
            .map(|(handle, _, _)| handle)
            .collect();
        assert_eq!(overlays_only, vec![overlay_handle]);
        assert!(!overlays_only.contains(&primary_handle));
        assert!(!overlays_only.contains(&cursor_handle));

        let with_cursor: Vec<_> = stale_non_primary_planes(&in_use, true)
            .into_iter()
            .map(|(handle, _, _)| handle)
            .collect();
        assert_eq!(with_cursor, vec![cursor_handle, overlay_handle]);
        assert!(!with_cursor.contains(&primary_handle));
    }

    #[test]
    fn inherits_live_crtc_is_false_when_link_status_is_bad() {
        let mode = test_mode(1920, 1080);
        let (_, plane) = test_primary_plane(140);
        let (_, mut crtc) = test_crtc(40, 0, true, 140);
        crtc.current_mode = Some(mode);
        let (_, mut connector) = test_connector(7, ConnectorState::Connected, &[40], Some(40));
        connector.preferred_mode = Some(mode);
        connector.link_status =
            Some(ConnectorLinkStatus { handle: prop(990), good: 0, bad: 1, is_bad: false });

        let mut in_use = ConnectorInUse {
            crtc,
            connector,
            planes: vec![plane],
            primary_plane_index: 0,
            cursor_plane_index: None,
            overlay_plane_indices: Vec::new(),
        };
        assert!(in_use.inherits_live_crtc());

        in_use.connector.link_status.as_mut().unwrap().is_bad = true;
        assert!(!in_use.inherits_live_crtc());
    }

    #[test]
    fn append_pending_crtc_properties_writes_link_status_good_only_when_bad() {
        let crtc = crtc_handle(40);
        let connector = ConnectorId::new(7).unwrap();
        let link_status_prop = prop(990);

        let mut with_reset = AtomicReq::new();
        append_pending_crtc_properties(
            &mut with_reset,
            PendingCrtcCommit {
                crtc,
                active_prop: Some(prop(910)),
                mode_id_prop: Some(prop(911)),
                connector,
                connector_crtc_prop: Some(prop(930)),
                mode_blob_id: 55,
                link_status_good: Some((link_status_prop, 0)),
            },
        );
        assert_eq!(req_prop_value(&with_reset, 7, 990), Some(0));

        let mut without_reset = AtomicReq::new();
        append_pending_crtc_properties(
            &mut without_reset,
            PendingCrtcCommit {
                crtc,
                active_prop: Some(prop(910)),
                mode_id_prop: Some(prop(911)),
                connector,
                connector_crtc_prop: Some(prop(930)),
                mode_blob_id: 55,
                link_status_good: None,
            },
        );
        assert_eq!(req_prop_value(&without_reset, 7, 990), None);
    }

    #[test]
    fn build_multi_crtc_restore_request_combines_restored_crtcs_and_disables_unused_and_foreign_planes(
    ) {
        use ConnectorState::{Connected, Disconnected};

        // Restored CRTCs: 40 (primary 140, connector 7) and 41 (primary 141, connector 8).
        // Unused active CRTC: 42 (primary 142 attached, disconnected connector 9 routed).
        // Foreign connector 10 still routed to restored CRTC 40.
        // Foreign overlay plane 340 still attached to restored CRTC 40 (not in in_use40.planes).
        let (_, p40) = test_primary_plane(140);
        let (_, p41) = test_primary_plane(141);
        let (_, mut p42) = test_primary_plane(142);
        p42.crtc_handle = Some(crtc_handle(42));
        let (_, foreign_overlay) =
            test_typed_plane(340, PlaneType::Overlay, DrmFourcc::Xrgb8888, Some(crtc_handle(40)));
        let planes: BTreeMap<_, _> = [
            (p40.handle, p40.clone()),
            (p41.handle, p41.clone()),
            (p42.handle, p42),
            (foreign_overlay.handle, foreign_overlay),
        ]
        .into_iter()
        .collect();

        let (_, c40) = test_crtc(40, 0, true, 140);
        let (_, c41) = test_crtc(41, 1, true, 141);
        let (_, c42) = test_crtc(42, 2, true, 142);
        let crtcs: BTreeMap<_, _> =
            [(c40.handle, c40.clone()), (c41.handle, c41.clone()), (c42.handle, c42)]
                .into_iter()
                .collect();

        let (_, conn7) = test_connector(7, Connected, &[40], Some(40));
        let (_, conn8) = test_connector(8, Connected, &[41], Some(41));
        let (_, conn9) = test_connector(9, Disconnected, &[42], Some(42));
        let (_, conn10) = test_connector(10, Disconnected, &[40], Some(40));
        let connectors: BTreeMap<_, _> = [
            (conn7.handler, conn7.clone()),
            (conn8.handler, conn8.clone()),
            (conn9.handler, conn9),
            (conn10.handler, conn10),
        ]
        .into_iter()
        .collect();

        let in_use40 = ConnectorInUse {
            crtc: c40,
            connector: conn7,
            planes: vec![p40],
            primary_plane_index: 0,
            cursor_plane_index: None,
            overlay_plane_indices: Vec::new(),
        };
        let in_use41 = ConnectorInUse {
            crtc: c41,
            connector: conn8,
            planes: vec![p41],
            primary_plane_index: 0,
            cursor_plane_index: None,
            overlay_plane_indices: Vec::new(),
        };
        let targets = [
            RestoreModesetTarget {
                in_use: &in_use40,
                mode_blob_id: 700,
                fb: FbId::new(501).unwrap(),
                size: (1920, 1080),
                fb_size: (1920, 1080),
                max_bpc: None,
            },
            RestoreModesetTarget {
                in_use: &in_use41,
                mode_blob_id: 701,
                fb: FbId::new(502).unwrap(),
                size: (2560, 1440),
                fb_size: (2560, 1440),
                max_bpc: None,
            },
        ];
        let disabled = BTreeSet::from([crtc_handle(42)]);
        let req =
            build_multi_crtc_restore_request(&crtcs, &connectors, &planes, &disabled, &targets);

        // Unused CRTC 42 disabled, connector 9 unrouted, plane 142 detached.
        assert_eq!(req_prop_value(&req, 42, 900), Some(0));
        assert_eq!(req_prop_value(&req, 42, 901), Some(0));
        assert_eq!(req_prop_value(&req, 9, 930), Some(0));
        assert_eq!(req_prop_value(&req, 142, 920), Some(0));
        assert_eq!(req_prop_value(&req, 142, 921), Some(0));

        // Foreign connector 10 unrouted and foreign overlay 340 detached from CRTC 40.
        assert_eq!(req_prop_value(&req, 10, 930), Some(0));
        assert_eq!(req_prop_value(&req, 340, 920), Some(0));
        assert_eq!(req_prop_value(&req, 340, 921), Some(0));

        // Both restored CRTCs programmed with ACTIVE=1, MODE_ID, CRTC_ID, primary FB & CRTC.
        assert_eq!(req_prop_value(&req, 40, 900), Some(1));
        assert_eq!(req_prop_value(&req, 40, 901), Some(700));
        assert_eq!(req_prop_value(&req, 7, 930), Some(40));
        assert_eq!(req_prop_value(&req, 140, 920), Some(501));
        assert_eq!(req_prop_value(&req, 140, 921), Some(40));

        assert_eq!(req_prop_value(&req, 41, 900), Some(1));
        assert_eq!(req_prop_value(&req, 41, 901), Some(701));
        assert_eq!(req_prop_value(&req, 8, 930), Some(41));
        assert_eq!(req_prop_value(&req, 141, 920), Some(502));
        assert_eq!(req_prop_value(&req, 141, 921), Some(41));
    }

    #[test]
    fn restore_crtcs_to_reset_detects_unused_active_swapped_routing_and_foreign_planes() {
        use ConnectorState::Connected;

        let (_, mut p40) = test_primary_plane(140);
        p40.crtc_handle = Some(crtc_handle(40));
        let (_, mut p41) = test_primary_plane(141);
        p41.crtc_handle = Some(crtc_handle(41));
        let planes: BTreeMap<_, _> = [(p40.handle, p40.clone()), (p41.handle, p41.clone())]
            .into_iter()
            .collect();

        let (_, c40) = test_crtc(40, 0, true, 140);
        let (_, c41) = test_crtc(41, 1, true, 141);
        let crtcs: BTreeMap<_, _> = [(c40.handle, c40), (c41.handle, c41)].into_iter().collect();

        let (h7, conn7) = test_connector(7, Connected, &[40, 41], Some(40));
        let (h8, conn8) = test_connector(8, Connected, &[40, 41], Some(41));
        let connectors: BTreeMap<_, _> = [(h7, conn7), (h8, conn8)].into_iter().collect();

        let assignments = [(crtc_handle(40), h7), (crtc_handle(41), h8)];
        let owned_planes = BTreeMap::from([
            (crtc_handle(40), HashSet::from([p40.handle])),
            (crtc_handle(41), HashSet::from([p41.handle])),
        ]);

        // (a) Clean matching restore returns empty reset set.
        assert!(restore_crtcs_to_reset(&crtcs, &connectors, &planes, &assignments, &owned_planes)
            .is_empty());

        // (b) Unused active CRTC 42 is included.
        let mut crtcs_with_unused = crtcs.clone();
        let (_, c42) = test_crtc(42, 2, true, 142);
        crtcs_with_unused.insert(c42.handle, c42);
        assert_eq!(
            restore_crtcs_to_reset(
                &crtcs_with_unused,
                &connectors,
                &planes,
                &assignments,
                &owned_planes
            ),
            BTreeSet::from([crtc_handle(42)])
        );

        // (c) Swapped connector routing (connector 7 on CRTC 41 while retained on CRTC 40)
        // includes both conflicting CRTCs.
        let mut swapped_connectors = connectors.clone();
        swapped_connectors.get_mut(&h7).unwrap().current_crtc = Some(crtc_handle(41));
        assert_eq!(
            restore_crtcs_to_reset(
                &crtcs,
                &swapped_connectors,
                &planes,
                &[(crtc_handle(40), h7)],
                &BTreeMap::from([(crtc_handle(40), HashSet::from([p40.handle]))]),
            ),
            BTreeSet::from([crtc_handle(40), crtc_handle(41)])
        );

        // (d) Foreign overlay plane attached to a restored CRTC includes that CRTC.
        let mut planes_with_foreign = planes.clone();
        let (overlay_handle, overlay) =
            test_typed_plane(340, PlaneType::Overlay, DrmFourcc::Xrgb8888, Some(crtc_handle(40)));
        planes_with_foreign.insert(overlay_handle, overlay);
        assert_eq!(
            restore_crtcs_to_reset(
                &crtcs,
                &connectors,
                &planes_with_foreign,
                &assignments,
                &owned_planes
            ),
            BTreeSet::from([crtc_handle(40)])
        );
    }

    #[test]
    fn yuv_plane_props_resolves_bt601_bt709_bt2020_and_rejects_missing_or_identity() {
        use crate::color::{
            yuv::{CoefficientKind, Coefficients, VideoRange},
            ColorRepresentation,
        };

        let full_props = super::YuvPlaneProps {
            color_encoding: Some(prop(10)),
            encoding_bt601: Some(1),
            encoding_bt709: Some(2),
            encoding_bt2020: Some(3),
            color_range: Some(prop(11)),
            range_limited: Some(4),
            range_full: Some(5),
        };

        // Unset representation defaults to BT.709 + limited range.
        assert_eq!(full_props.resolve(ColorRepresentation::default()), Some((2, 4)));

        // Explicit BT.601, BT.709, BT.2020 with limited and full ranges.
        assert_eq!(
            full_props.resolve(ColorRepresentation {
                coefficients: Some(Coefficients {
                    kind: CoefficientKind::Bt601,
                    range: VideoRange::Full,
                }),
                ..Default::default()
            }),
            Some((1, 5))
        );
        assert_eq!(
            full_props.resolve(ColorRepresentation {
                coefficients: Some(Coefficients {
                    kind: CoefficientKind::Bt709,
                    range: VideoRange::Limited,
                }),
                ..Default::default()
            }),
            Some((2, 4))
        );
        assert_eq!(
            full_props.resolve(ColorRepresentation {
                coefficients: Some(Coefficients {
                    kind: CoefficientKind::Bt2020,
                    range: VideoRange::Full,
                }),
                ..Default::default()
            }),
            Some((3, 5))
        );

        // Identity rejects YUV offload resolution.
        assert_eq!(
            full_props.resolve(ColorRepresentation {
                coefficients: Some(Coefficients {
                    kind: CoefficientKind::Identity,
                    range: VideoRange::Full,
                }),
                ..Default::default()
            }),
            None
        );

        // Missing required enum value or property returns None.
        let missing_bt2020 = super::YuvPlaneProps { encoding_bt2020: None, ..full_props };
        assert_eq!(
            missing_bt2020.resolve(ColorRepresentation {
                coefficients: Some(Coefficients {
                    kind: CoefficientKind::Bt2020,
                    range: VideoRange::Limited,
                }),
                ..Default::default()
            }),
            None
        );
        assert_eq!(missing_bt2020.resolve(ColorRepresentation::default()), Some((2, 4)));

        let missing_range_prop = super::YuvPlaneProps { color_range: None, ..full_props };
        assert_eq!(missing_range_prop.resolve(ColorRepresentation::default()), None);
    }

    #[test]
    fn overlay_planes_claimed_above_primary_only_and_excluded_from_other_crtcs() {
        use ConnectorState::Connected;

        let p0 = PlaneId::new(100).unwrap();
        let o_underlay = PlaneId::new(300).unwrap();
        let o_same_z = PlaneId::new(301).unwrap();
        let o_above = PlaneId::new(302).unwrap();
        let o_no_z = PlaneId::new(303).unwrap();
        let o_other_crtc = PlaneId::new(304).unwrap();

        let (_, mut primary) = test_primary_plane(100);
        primary.zpos = Some(1);
        let (_, mut underlay) =
            test_typed_plane(300, PlaneType::Overlay, DrmFourcc::Xrgb8888, None);
        underlay.zpos = Some(0);
        let (_, mut same_z) = test_typed_plane(301, PlaneType::Overlay, DrmFourcc::Xrgb8888, None);
        same_z.zpos = Some(1);
        let (_, mut above) = test_typed_plane(302, PlaneType::Overlay, DrmFourcc::Xrgb8888, None);
        above.zpos = Some(2);
        let (_, no_z) = test_typed_plane(303, PlaneType::Overlay, DrmFourcc::Xrgb8888, None);
        let (_, mut other_crtc) =
            test_typed_plane(304, PlaneType::Overlay, DrmFourcc::Xrgb8888, Some(crtc_handle(41)));
        other_crtc.zpos = Some(3);

        let planes: BTreeMap<_, _> = [
            (p0, primary),
            (o_underlay, underlay),
            (o_same_z, same_z),
            (o_above, above),
            (o_no_z, no_z),
            (o_other_crtc, other_crtc),
        ]
        .into_iter()
        .collect();

        let (_, mut crtc0) = test_crtc(40, 0, false, 100);
        crtc0.possible_planes =
            HashSet::from([p0, o_underlay, o_same_z, o_above, o_no_z, o_other_crtc]);
        let crtcs: BTreeMap<_, _> = [(crtc0.handle, crtc0)].into_iter().collect();
        let connectors: BTreeMap<_, _> = [test_connector(7, Connected, &[40], None)]
            .into_iter()
            .collect();

        let selected = Drm::find_valid_connectors(&connectors, &crtcs, &planes, &HashSet::new());
        assert_eq!(selected.len(), 1);
        let overlays: Vec<PlaneId> = selected[0].overlay_planes().map(|p| p.handle).collect();
        assert_eq!(overlays, vec![o_above, o_no_z]);
    }
}

#[cfg(test)]
mod tearing_policy_tests {
    use crate::{
        clients::{ClientId, Resolved},
        config::RuntimeConfig,
        protocol_generated::{
            WlBufferId, WlSurfaceId, XdgPopupId, XdgSurfaceId, XdgWmBaseId, ZwlrLayerShellV1Id,
            ZwlrLayerSurfaceV1Id,
        },
        region::RectI,
        render::{EffectElement, FramePhase},
        state::{BackendOutputRef, DrmId, ObjectId, OutputId, TearingCandidateDenial},
        test_support::{state_for_tests, test_output},
        wayland_objects::{
            wl_surface::{PresentationHint, WlSurface},
            xdg_popup::XdgPopup,
            xdg_positioner::PositionerState,
            xdg_surface::XdgSurface,
            zwlr_layer_surface_v1::{LayerShellLayer, ZwlrLayerSurfaceV1},
        },
    };

    use super::{
        frame_tearing_decision, RecordedFrameElement, SceneItemContentKey, SceneItemKey,
        SceneItemMask, SceneItemState, TearingStopReason,
    };

    fn surface_item(surface: Resolved<WlSurfaceId>) -> SceneItemState {
        SceneItemState {
            key: SceneItemKey::Surface(surface),
            surface_key: Some(surface),
            content_key: SceneItemContentKey::Buffer(Resolved::new(
                ClientId::from_raw(1),
                WlBufferId::from(1u32),
                ObjectId::from(1usize),
            )),
            bounds: RectI::new(0, 0, 10, 10).unwrap(),
            tex_transform: crate::transform::Mat3::identity(),
            alpha: u8::MAX,
            alpha_multiplier: u32::MAX,
            mask: SceneItemMask::None,
            color_description_id: 0,
            render_intent: crate::color::RenderIntent::Perceptual,
            representation: crate::color::ColorRepresentation::default(),
            anr_dim: false,
        }
    }

    fn cursor_item() -> SceneItemState {
        SceneItemState {
            key: SceneItemKey::Cursor,
            surface_key: None,
            content_key: SceneItemContentKey::LockBlank { red: false },
            bounds: RectI::new(0, 0, 8, 8).unwrap(),
            tex_transform: crate::transform::Mat3::identity(),
            alpha: u8::MAX,
            alpha_multiplier: u32::MAX,
            mask: SceneItemMask::None,
            color_description_id: 0,
            render_intent: crate::color::RenderIntent::Perceptual,
            representation: crate::color::ColorRepresentation::default(),
            anr_dim: false,
        }
    }

    fn set_async_hint(state: &mut crate::state::State, surface: Resolved<WlSurfaceId>) {
        state
            .objects
            .get_mut(surface.object_id())
            .downcast_mut::<WlSurface>()
            .unwrap()
            .test_set_committed_presentation_hint(PresentationHint::Async);
    }

    fn mapped_root(state: &mut crate::state::State, raw: u32) -> (OutputId, Resolved<WlSurfaceId>) {
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id = state.insert_output(test_output(backend, 1, 0, 0, 100, 100, "DP-1"));
        let object_id =
            state.insert_object(WlSurface::new(WlSurfaceId::from(raw), ClientId::from_raw(1), 6));
        let surface = Resolved::new(ClientId::from_raw(1), WlSurfaceId::from(raw), object_id);
        state.register_root_surface(surface);
        (output_id, surface)
    }

    fn async_fullscreen(state: &mut crate::state::State) -> (OutputId, Resolved<WlSurfaceId>) {
        let (output_id, surface) = mapped_root(state, 41);
        let window = crate::test_support::insert_window(state, surface);
        let workspace_id = state.root_surface_workspace(surface).unwrap();
        assert!(state
            .workspaces
            .try_get_mut(workspace_id)
            .unwrap()
            .layout
            .set_fullscreen(Some(window)));
        assert!(state.root_surface_is_fullscreen(surface));
        set_async_hint(state, surface);
        (output_id, surface)
    }

    #[test]
    fn fullscreen_async_hint_can_tear_with_its_cursor() {
        let mut state = state_for_tests();
        let (output_id, surface) = async_fullscreen(&mut state);
        let scene = [surface_item(surface), cursor_item()];
        assert_eq!(state.output_tearing_candidate(output_id), Some(surface));
        assert!(frame_tearing_decision(&state, output_id, &scene, &[], false, false).is_ok());
        assert_eq!(
            frame_tearing_decision(&state, output_id, &scene, &[], true, false),
            Err(TearingStopReason::CompositedContent)
        );
        assert_eq!(
            frame_tearing_decision(&state, output_id, &scene, &[], false, true),
            Err(TearingStopReason::CompositedContent)
        );
        let effect = RecordedFrameElement::Effect {
            phase: FramePhase::OverWindow,
            element: EffectElement::DimOverlay {
                clip: crate::state::RootSurfaceClip::new(
                    RectI::new(0, 0, 10, 10).unwrap(),
                    0,
                    crate::config::RoundingPower::DEFAULT,
                ),
                alpha: 1,
            },
        };
        assert_eq!(
            frame_tearing_decision(&state, output_id, &scene, &[effect], false, false),
            Err(TearingStopReason::CompositedContent)
        );
    }

    #[test]
    fn a_secondary_seat_cursor_blocks_tearing_but_the_seat0_cursor_does_not() {
        let mut state = state_for_tests();
        let (output_id, surface) = async_fullscreen(&mut state);
        let mut secondary = cursor_item();
        secondary.key = SceneItemKey::SeatCursor(1, 0);
        assert!(!super::scene_blocks_tearing(&state, surface, &[cursor_item()]));
        assert!(super::scene_blocks_tearing(&state, surface, &[secondary.clone()]));
        assert!(!super::scene_blocks_tearing(
            &state,
            surface,
            &[surface_item(surface), cursor_item()]
        ));
        assert!(super::scene_blocks_tearing(
            &state,
            surface,
            &[surface_item(surface), secondary.clone()]
        ));
        assert!(frame_tearing_decision(
            &state,
            output_id,
            &[surface_item(surface), cursor_item()],
            &[],
            false,
            false
        )
        .is_ok());
        assert_eq!(
            frame_tearing_decision(
                &state,
                output_id,
                &[surface_item(surface), secondary],
                &[],
                false,
                false
            ),
            Err(TearingStopReason::CompositedContent)
        );
    }

    #[test]
    fn an_async_hint_without_fullscreen_does_not_tear() {
        let mut state = state_for_tests();
        let (output_id, surface) = mapped_root(&mut state, 41);
        set_async_hint(&mut state, surface);
        assert_eq!(state.classify_tearing_candidate(output_id), Err(TearingCandidateDenial::Hint));
        assert_eq!(
            frame_tearing_decision(&state, output_id, &[surface_item(surface)], &[], false, false),
            Err(TearingStopReason::Hint)
        );
    }

    #[test]
    fn a_layer_shell_surface_on_top_does_not_tear() {
        let mut state = state_for_tests();
        let (output_id, surface) = async_fullscreen(&mut state);
        let layer_wl_object =
            state.insert_object(WlSurface::new(WlSurfaceId::from(80), ClientId::from_raw(1), 6));
        let layer_wl = Resolved::new(ClientId::from_raw(1), WlSurfaceId::from(80), layer_wl_object);
        let layer_object = state.insert_object(ZwlrLayerSurfaceV1::new(
            ZwlrLayerSurfaceV1Id::from(81),
            Resolved::new(
                ClientId::from_raw(1),
                ZwlrLayerShellV1Id::from(82),
                ObjectId::from(82usize),
            ),
            5,
            layer_wl,
            Some(output_id),
            LayerShellLayer::Overlay,
            "notification".to_string(),
        ));
        let layer_surface =
            Resolved::new(ClientId::from_raw(1), ZwlrLayerSurfaceV1Id::from(81), layer_object);
        state
            .objects
            .get_mut(layer_wl_object)
            .downcast_mut::<WlSurface>()
            .unwrap()
            .set_layer_surface_impl(layer_surface);
        state.register_layer_surface_object(layer_surface);
        assert_eq!(state.root_surface_for_surface(layer_wl), Some(layer_wl));
        assert_eq!(
            frame_tearing_decision(
                &state,
                output_id,
                &[surface_item(surface), surface_item(layer_wl)],
                &[],
                false,
                false,
            ),
            Err(TearingStopReason::CompositedContent)
        );
    }

    #[test]
    fn a_per_output_override_of_false_does_not_tear() {
        let mut state = state_for_tests();
        let (output_id, surface) = async_fullscreen(&mut state);
        state.config =
            RuntimeConfig::parse_for_test("output \"DP-1\" { tearing #false; }\n", &state.xkb)
                .unwrap();
        assert_eq!(
            state.classify_tearing_candidate(output_id),
            Err(TearingCandidateDenial::Config)
        );
        assert_eq!(
            frame_tearing_decision(&state, output_id, &[surface_item(surface)], &[], false, false),
            Err(TearingStopReason::Config)
        );
    }

    #[test]
    fn a_popup_of_the_fullscreen_root_can_tear() {
        let mut state = state_for_tests();
        let (output_id, surface) = async_fullscreen(&mut state);
        let parent_xdg_object = state.insert_object(XdgSurface::new(
            XdgSurfaceId::from(50),
            Resolved::new(ClientId::from_raw(1), XdgWmBaseId::from(1u32), ObjectId::from(1usize)),
            surface,
            7,
        ));
        let parent_xdg =
            Resolved::new(ClientId::from_raw(1), XdgSurfaceId::from(50), parent_xdg_object);
        state
            .objects
            .get_mut(surface.object_id())
            .downcast_mut::<WlSurface>()
            .unwrap()
            .set_xdg_surface_impl(parent_xdg);

        let popup_wl_object =
            state.insert_object(WlSurface::new(WlSurfaceId::from(60), ClientId::from_raw(1), 6));
        let popup_wl = Resolved::new(ClientId::from_raw(1), WlSurfaceId::from(60), popup_wl_object);
        let popup_xdg_object = state.insert_object(XdgSurface::new(
            XdgSurfaceId::from(61),
            Resolved::new(ClientId::from_raw(1), XdgWmBaseId::from(1u32), ObjectId::from(1usize)),
            popup_wl,
            7,
        ));
        let popup_xdg =
            Resolved::new(ClientId::from_raw(1), XdgSurfaceId::from(61), popup_xdg_object);
        state
            .objects
            .get_mut(popup_wl_object)
            .downcast_mut::<WlSurface>()
            .unwrap()
            .set_xdg_surface_impl(popup_xdg);
        let popup_object = state.insert_object(XdgPopup::new(
            XdgPopupId::from(62),
            popup_xdg,
            Some(parent_xdg),
            PositionerState::default(),
            7,
        ));
        let popup = Resolved::new(ClientId::from_raw(1), XdgPopupId::from(62), popup_object);
        state
            .objects
            .get_mut(popup_xdg_object)
            .downcast_mut::<XdgSurface>()
            .unwrap()
            .test_set_popup_role(popup);

        assert_eq!(state.root_surface_for_surface(popup_wl), Some(surface));
        assert!(frame_tearing_decision(
            &state,
            output_id,
            &[surface_item(surface), surface_item(popup_wl), cursor_item()],
            &[],
            false,
            false,
        )
        .is_ok());
    }
}

#[cfg(test)]
mod overlay_tests {
    use {
        super::{
            append_overlay_items, RecordedFrameElement, SceneItem, SceneItemContentKey,
            SceneItemKey, SceneItemMask, SceneItemState,
        },
        crate::{
            clients::{ClientId, Resolved},
            protocol_generated::{WlBufferId, WlSurfaceId},
            region::{DamageRegion, RectI},
            render::FramePhase,
            state::ObjectId,
            transform,
        },
    };

    #[test]
    fn secondary_seat_cursor_items_get_unique_per_seat_keys() {
        let mut one = vec![scene_item(1), scene_item(2)];
        let mut two = vec![scene_item(1), scene_item(2)];
        for item in one.iter_mut().chain(two.iter_mut()) {
            item.state.key = SceneItemKey::Cursor;
        }
        super::assign_seat_cursor_keys(crate::seats::SeatId::from_raw(1), &mut one);
        super::assign_seat_cursor_keys(crate::seats::SeatId::from_raw(2), &mut two);
        let keys: Vec<_> = one
            .iter()
            .chain(two.iter())
            .map(|item| item.state.key)
            .collect();
        assert_eq!(
            keys,
            vec![
                SceneItemKey::SeatCursor(1, 0),
                SceneItemKey::SeatCursor(1, 1),
                SceneItemKey::SeatCursor(2, 0),
                SceneItemKey::SeatCursor(2, 1),
            ]
        );
        let unique: std::collections::BTreeSet<_> = keys.iter().collect();
        assert_eq!(unique.len(), keys.len());
    }

    #[test]
    fn seat_cursor_cache_keys_every_seat_including_seat0_by_seat_and_scale() {
        use crate::{seats::SeatId, state::FractionalScale};
        let scale = FractionalScale::from_v120(180);
        assert_eq!(super::seat_cursor_cache_key(SeatId::SEAT0, scale), (0, scale.as_v120()));
        assert_eq!(super::seat_cursor_cache_key(SeatId::from_raw(2), scale), (2, scale.as_v120()));
    }

    #[test]
    fn forgetting_a_seat_drops_only_its_cache_entries() {
        use crate::seats::SeatId;
        let mut cache = std::collections::BTreeMap::new();
        for key in [(1, 120), (1, 180), (2, 120), (3, 120)] {
            cache.insert(key, ());
        }
        assert!(super::seat_cursor_cache_has_seat(&cache, SeatId::from_raw(1)));
        assert!(!super::seat_cursor_cache_has_seat(&cache, SeatId::from_raw(4)));
        super::seat_cursor_cache_drop_seat(&mut cache, SeatId::from_raw(1));
        assert!(!super::seat_cursor_cache_has_seat(&cache, SeatId::from_raw(1)));
        assert_eq!(cache.keys().copied().collect::<Vec<_>>(), vec![(2, 120), (3, 120)]);
        super::seat_cursor_cache_drop_seat(&mut cache, SeatId::from_raw(4));
        assert_eq!(cache.len(), 2);
    }

    fn scene_item(surface_id: u32) -> SceneItem {
        let bounds = RectI::new(0, 0, 10, 10).unwrap();
        let surface_key = Resolved::new(
            ClientId::from_raw(1),
            WlSurfaceId::from(surface_id),
            ObjectId::from(surface_id as usize),
        );
        let buffer = Resolved::new(
            ClientId::from_raw(1),
            WlBufferId::from(surface_id.saturating_add(100)),
            ObjectId::from((surface_id as usize) + 100),
        );
        SceneItem {
            state: SceneItemState {
                key: SceneItemKey::Surface(surface_key),
                surface_key: Some(surface_key),
                content_key: SceneItemContentKey::Buffer(buffer),
                bounds,
                tex_transform: transform::Mat3::identity(),
                alpha: u8::MAX,
                alpha_multiplier: u32::MAX,
                mask: SceneItemMask::None,
                color_description_id: 0,
                render_intent: crate::color::RenderIntent::Perceptual,
                representation: crate::color::ColorRepresentation::default(),
                anr_dim: false,
            },
            mask: SceneItemMask::None,
            texture: crate::render::inert_texture(),
            damage: DamageRegion::from_rect(bounds),
            sample_damage_padding: 0,
            state_has_alpha: true,
            alpha: u8::MAX,
            alpha_multiplier: u32::MAX,
            opaque_region: DamageRegion::new(),
            opaque: false,
            sync: crate::sync::SurfaceSyncState::default(),
            scanout_buffer: None,
            overlay_buffer: None,
            color: None,
            scanout_candidate: false,
            content_revision: 0,
            presentation_feedbacks: Vec::new(),
            release_token: None,
        }
    }

    fn place(mut item: SceneItem, bounds: RectI) -> SceneItem {
        item.state.bounds = bounds;
        item.damage = DamageRegion::from_rect(bounds);
        item
    }

    fn cursor_item(bounds: RectI) -> SceneItem {
        let mut cursor = place(scene_item(0), bounds);
        cursor.state.key = SceneItemKey::Cursor;
        cursor.state.surface_key = None;
        cursor.state.content_key =
            SceneItemContentKey::NamedCursor(crate::cursor::CursorImageContentKey {
                width: bounds.width,
                height: bounds.height,
                fingerprint: 7,
            });
        cursor.state_has_alpha = true;
        cursor
    }

    fn painted_item_keys(
        items: &[SceneItem],
        frame_elements: &[RecordedFrameElement],
    ) -> Vec<SceneItemKey> {
        let recipe = super::build_output_frame_recipe(items, frame_elements, None, &[]);
        let textures: Vec<_> = recipe
            .elements
            .iter()
            .filter_map(|element| match element {
                crate::render::FrameElement::Texture { element, .. } => Some(element),
                crate::render::FrameElement::Effect { .. } => None,
            })
            .collect();
        let indices: Vec<_> = frame_elements
            .iter()
            .filter_map(|element| match element {
                RecordedFrameElement::Texture { item_index, .. } => Some(*item_index),
                RecordedFrameElement::Effect { .. } => None,
            })
            .collect();
        assert_eq!(textures.len(), indices.len());
        for (texture, index) in textures.iter().zip(&indices) {
            let bounds = items[*index].state.bounds;
            assert_eq!(
                (texture.x, texture.y, texture.width, texture.height),
                (bounds.x, bounds.y, bounds.width, bounds.height)
            );
        }
        indices
            .into_iter()
            .map(|index| items[index].state.key)
            .collect()
    }

    #[test]
    fn append_overlay_items_records_only_new_items_as_overlay() {
        let mut items = vec![scene_item(1)];
        let mut frame_elements =
            vec![RecordedFrameElement::Texture { phase: FramePhase::Content, item_index: 0 }];

        append_overlay_items(&mut items, &mut frame_elements, |items| {
            items.push(scene_item(2));
            items.push(scene_item(3));
        });

        assert_eq!(items.len(), 3);
        assert_eq!(
            frame_elements,
            vec![
                RecordedFrameElement::Texture { phase: FramePhase::Content, item_index: 0 },
                RecordedFrameElement::Texture { phase: FramePhase::Overlay, item_index: 1 },
                RecordedFrameElement::Texture { phase: FramePhase::Overlay, item_index: 2 },
            ]
        );
    }

    #[test]
    fn append_overlay_items_with_nothing_appended_records_nothing() {
        let mut items = vec![scene_item(1)];
        let mut frame_elements =
            vec![RecordedFrameElement::Texture { phase: FramePhase::Content, item_index: 0 }];
        let key_before = items[0].state.key;
        let elements_before = frame_elements.clone();

        append_overlay_items(&mut items, &mut frame_elements, |_| {});

        assert_eq!(items.len(), 1);
        assert_eq!(items[0].state.key, key_before);
        assert_eq!(frame_elements, elements_before);
    }

    #[test]
    fn overlay_step_is_skipped_while_session_is_locked() {
        let mut state = crate::test_support::state_for_tests();
        state
            .session_lock
            .set_phase_for_tests(crate::session_lock::SessionLockPhase::Locked);
        let mut items = Vec::new();
        let mut frame_elements = Vec::new();
        let bounds = RectI::new(0, 0, 100, 100).unwrap();

        super::collect_overlay_render_items(
            &mut state,
            crate::state::DrmId::from(0usize),
            0,
            crate::state::OutputId::from(0usize),
            bounds,
            &mut items,
            &mut frame_elements,
        );

        assert!(items.is_empty());
        assert!(frame_elements.is_empty());
    }

    #[test]
    fn overlays_paint_above_content_and_below_software_cursor() {
        let content_bounds = RectI::new(0, 0, 200, 100).unwrap();
        let ime_bounds = RectI::new(8, 12, 40, 20).unwrap();
        let icon_bounds = RectI::new(30, 40, 170, 108).unwrap();
        let cursor_bounds = RectI::new(12, 18, 24, 24).unwrap();
        let content = place(scene_item(1), content_bounds);
        let content_key = content.state.key;
        let mut items = vec![content];
        let mut frame_elements =
            vec![RecordedFrameElement::Texture { phase: FramePhase::Content, item_index: 0 }];
        append_overlay_items(&mut items, &mut frame_elements, |items| {
            items.push(place(scene_item(2), ime_bounds));
            items.push(place(scene_item(3), icon_bounds));
        });
        let ime_key = items[1].state.key;
        let icon_key = items[2].state.key;
        let mut software_cursor_items = vec![cursor_item(cursor_bounds)];

        super::render_planner::incorporate_software_cursor(
            &mut items,
            &mut software_cursor_items,
            &mut frame_elements,
            false,
        );

        assert_eq!(
            painted_item_keys(&items, &frame_elements),
            vec![content_key, ime_key, icon_key, SceneItemKey::Cursor]
        );
    }

    #[test]
    fn seat0_and_secondary_cursors_paint_in_order() {
        let content_bounds = RectI::new(0, 0, 200, 100).unwrap();
        let content = place(scene_item(1), content_bounds);
        let content_key = content.state.key;
        let mut items = vec![content];
        let mut frame_elements =
            vec![RecordedFrameElement::Texture { phase: FramePhase::Content, item_index: 0 }];
        let mut secondary = place(scene_item(2), RectI::new(40, 40, 24, 24).unwrap());
        secondary.state.key = SceneItemKey::SeatCursor(1, 0);
        append_overlay_items(&mut items, &mut frame_elements, |items| items.push(secondary));
        let mut software_cursor_items = vec![cursor_item(RectI::new(12, 18, 24, 24).unwrap())];

        super::render_planner::incorporate_software_cursor(
            &mut items,
            &mut software_cursor_items,
            &mut frame_elements,
            false,
        );

        assert_eq!(
            painted_item_keys(&items, &frame_elements),
            vec![content_key, SceneItemKey::SeatCursor(1, 0), SceneItemKey::Cursor]
        );
    }

    #[test]
    fn secondary_cursor_seats_lists_seats_with_a_pointer() {
        let mut state = crate::test_support::state_for_tests();
        let seat1 = state.seats.insert_test_seat("seat1");
        let seat2 = state.seats.insert_test_seat("seat2");
        state.seats[seat1].virtual_pointers = 1;
        for seat in [seat1, seat2] {
            state.seats[seat].set_cursor_surface(
                crate::clients::Resolved::new(
                    crate::clients::ClientId::from_raw(1),
                    crate::protocol_generated::WlSurfaceId::from(1),
                    crate::state::ObjectId::from(1usize),
                ),
                0,
                0,
            );
        }

        assert_eq!(super::secondary_cursor_seats(&state), vec![seat1]);
    }

    #[test]
    fn seat0_draws_cursor_follows_pointer_devices() {
        let mut state = crate::test_support::state_for_tests();
        assert!(super::seat0_draws_cursor(&state));

        let seat1 = state.seats.insert_test_seat("seat1");
        state.inputs.insert(crate::libinput::Input::test_new(
            crate::config::InputDeviceInfo {
                name: "Mouse".into(),
                sysname: "event3".into(),
                id_path: None,
            },
            true,
            false,
            seat1,
        ));
        assert!(!super::seat0_draws_cursor(&state));

        state.seats.seat0.virtual_pointers = 1;
        assert!(super::seat0_draws_cursor(&state));
    }

    #[test]
    fn seat0_cursor_plane_request_is_withheld_while_seat0_has_no_pointer() {
        let mut state = crate::test_support::state_for_tests();
        let output_id = state.insert_output(crate::test_support::test_output_drm0_wh(100, 100));
        assert!(state.seats.seat0.test_install_default_cursor());
        // Ungated: the request exists, so the gate below is what removes it.
        assert!(super::seat0_draws_cursor(&state));
        assert!(super::seat0_cursor_plane_request(&mut state, output_id, 0).is_some());

        let seat1 = state.seats.insert_test_seat("seat1");
        state.inputs.insert(crate::libinput::Input::test_new(
            crate::config::InputDeviceInfo {
                name: "Mouse".into(),
                sysname: "event3".into(),
                id_path: None,
            },
            true,
            false,
            seat1,
        ));
        assert!(!super::seat0_draws_cursor(&state));
        assert!(super::seat0_cursor_plane_request(&mut state, output_id, 0).is_none());
        // capture_cursor_overlay goes through the same gate.
        assert!(super::capture_cursor_overlay(&mut state, output_id).is_none());

        state.seats.seat0.virtual_pointers = 1;
        assert!(super::capture_cursor_overlay(&mut state, output_id).is_some());
    }

    #[test]
    fn lock_cursor_allowed_for_option_b_cases() {
        use crate::{
            clients::{Client, ClientId},
            input::types::{SurfaceFocus, SurfaceFocusPick, SurfaceRect},
            protocol_generated::{ExtSessionLockSurfaceV1Id, ExtSessionLockV1Id, WlSurfaceId},
            wayland_objects::{
                ext_session_lock_surface_v1::ExtSessionLockSurfaceV1,
                ext_session_lock_v1::ExtSessionLockV1, wl_surface::WlSurface,
            },
        };

        let lock_client = Some(ClientId::from_raw(1));
        let other_client = Some(ClientId::from_raw(2));

        // 1. Unlocked / Abandoned (`lock_owner == None`) -> false
        assert!(!super::lock_cursor_allowed_for_seat(None, true, lock_client, true, None));
        // 2. Unmapped black-blank output (`shows_lock_surface == false`) -> false
        assert!(!super::lock_cursor_allowed_for_seat(lock_client, false, lock_client, true, None));
        // 3. Pointer not on a mapped lock surface (`pointer_focus == None`) -> false
        assert!(!super::lock_cursor_allowed_for_seat(lock_client, true, None, true, None));
        // 4. Pointer on desktop client (`pointer_focus == Some(2)`) -> false
        assert!(!super::lock_cursor_allowed_for_seat(lock_client, true, other_client, true, None));
        // 5. Cursor explicitly hidden (`cursor_is_visible == false`) -> false
        assert!(!super::lock_cursor_allowed_for_seat(lock_client, true, lock_client, false, None));
        // 6. Stale desktop client cursor (`cursor_owner == Some(2)`) -> false
        assert!(!super::lock_cursor_allowed_for_seat(
            lock_client,
            true,
            lock_client,
            true,
            other_client
        ));
        // 7. Compositor default cursor over mapped lock surface -> true
        assert!(super::lock_cursor_allowed_for_seat(lock_client, true, lock_client, true, None));
        // 8. Lock client's own cursor over mapped lock surface -> true
        assert!(super::lock_cursor_allowed_for_seat(
            lock_client,
            true,
            lock_client,
            true,
            lock_client
        ));

        // State-level check with mapped vs unmapped output.
        let mut state = crate::test_support::state_for_tests();
        let mapped_output = state.insert_output(crate::test_support::test_output_drm0_wh(800, 600));
        let unmapped_output =
            state.insert_output(crate::test_support::test_output_drm0_wh(800, 600));
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let (lock, _) = client.insert_object(
            &mut state,
            ExtSessionLockV1::new(ExtSessionLockV1Id::from(1), client.client_id()),
        );
        let (wl_surface, _) = client
            .insert_object(&mut state, WlSurface::new(WlSurfaceId::from(2), client.client_id(), 6));
        let (lock_surface, _) = client.insert_object(
            &mut state,
            ExtSessionLockSurfaceV1::new(
                ExtSessionLockSurfaceV1Id::from(3),
                lock,
                wl_surface,
                mapped_output,
            ),
        );
        state.session_lock.install(
            client.client_id(),
            lock,
            false,
            crate::session_lock::PreLockFocus::default(),
            [mapped_output, unmapped_output],
        );
        assert!(state
            .session_lock
            .assign_surface(mapped_output, lock_surface));
        assert!(state.session_lock.note_mapped(mapped_output));
        state.seats.seat0.pointer_focus = Some(SurfaceFocusPick {
            target: SurfaceFocus::new(wl_surface),
            rect: SurfaceRect { x: 0, y: 0, width: 800, height: 600 },
        });
        assert!(state.seats.seat0.test_install_default_cursor());

        assert!(super::seat0_lock_cursor_allowed(&state, mapped_output));
        assert!(!super::seat0_lock_cursor_allowed(&state, unmapped_output));
    }

    #[test]
    fn overlays_still_paint_when_cursor_is_on_a_hardware_plane() {
        let content = place(scene_item(1), RectI::new(0, 0, 200, 100).unwrap());
        let content_key = content.state.key;
        let mut items = vec![content];
        let mut frame_elements =
            vec![RecordedFrameElement::Texture { phase: FramePhase::Content, item_index: 0 }];
        append_overlay_items(&mut items, &mut frame_elements, |items| {
            items.push(place(scene_item(2), RectI::new(8, 12, 40, 20).unwrap()));
            items.push(place(scene_item(3), RectI::new(30, 40, 170, 108).unwrap()));
        });
        let ime_key = items[1].state.key;
        let icon_key = items[2].state.key;
        let mut software_cursor_items = vec![cursor_item(RectI::new(12, 18, 24, 24).unwrap())];

        super::render_planner::incorporate_software_cursor(
            &mut items,
            &mut software_cursor_items,
            &mut frame_elements,
            true,
        );

        assert_eq!(
            painted_item_keys(&items, &frame_elements),
            vec![content_key, ime_key, icon_key]
        );
        assert!(items
            .iter()
            .all(|item| !matches!(item.state.key, SceneItemKey::Cursor)));
    }

    #[test]
    #[should_panic(expected = "has no frame element")]
    fn recipe_guard_rejects_item_without_frame_element() {
        let items = vec![scene_item(1), scene_item(2)];
        let frame_elements =
            vec![RecordedFrameElement::Texture { phase: FramePhase::Content, item_index: 0 }];
        let _ = super::build_output_frame_recipe(&items, &frame_elements, None, &[]);
    }

    #[test]
    fn recipe_guard_accepts_fully_recorded_scene() {
        let items = vec![scene_item(1), scene_item(2)];
        let frame_elements = vec![
            RecordedFrameElement::Texture { phase: FramePhase::Content, item_index: 0 },
            RecordedFrameElement::Texture { phase: FramePhase::Content, item_index: 1 },
        ];
        let recipe = super::build_output_frame_recipe(&items, &frame_elements, None, &[]);
        assert_eq!(recipe.elements.len(), 2);
    }

    #[test]
    fn build_output_frame_recipe_skips_promoted_overlay_items_cleanly() {
        let items = vec![
            place(scene_item(1), RectI::new(0, 0, 100, 100).unwrap()),
            place(scene_item(2), RectI::new(10, 10, 20, 20).unwrap()),
            place(scene_item(3), RectI::new(40, 10, 30, 30).unwrap()),
        ];
        let frame_elements = vec![
            RecordedFrameElement::Texture { phase: FramePhase::Content, item_index: 0 },
            RecordedFrameElement::Texture { phase: FramePhase::Content, item_index: 1 },
            RecordedFrameElement::Texture { phase: FramePhase::Content, item_index: 2 },
        ];
        let recipe = super::build_output_frame_recipe(&items, &frame_elements, None, &[1]);
        assert_eq!(recipe.elements.len(), 2);
        let widths: Vec<i32> = recipe
            .elements
            .iter()
            .map(|element| match element {
                crate::render::FrameElement::Texture { element, .. } => element.width,
                crate::render::FrameElement::Effect { .. } => unreachable!(),
            })
            .collect();
        assert_eq!(widths, vec![100, 30]);
    }
}

#[cfg(test)]
mod property_blob_tests {
    use {
        super::{
            rearm_output_color_and_vrr_for_restore, reusable_hdr_blob_id, CrtcColorProperties,
            DrmFd, HeldHdrBlob, OutputColorState, ProgrammedHdr, PropertyBlobGuard,
        },
        crate::{kms::PropId, state::ColorTransformMatrix},
    };

    fn prop(id: u32) -> PropId {
        PropId::new(id).unwrap()
    }

    #[test]
    fn property_blob_guard_disarm_clears_id_without_double_drop() {
        let (read_fd, _write_fd) = nix::unistd::pipe().expect("pipe");
        let mut guard = PropertyBlobGuard::new(DrmFd::from_owned(read_fd), 123);
        assert_eq!(guard.id(), Some(123));
        assert_eq!(guard.disarm(), Some(123));
        assert_eq!(guard.id(), None);
        assert_eq!(guard.disarm(), None);
    }

    #[test]
    fn output_color_state_apply_committed_blobs_stores_ctm_even_when_not_dirty() {
        let mut color_state = OutputColorState::default();
        assert!(!color_state.ctm_dirty);
        assert_eq!(color_state.ctm_blob_id, None);

        let (old_gamma, old_ctm) = color_state.apply_committed_color_blobs(None, Some(42), false);
        assert_eq!(old_gamma, None);
        assert_eq!(old_ctm, None);
        assert_eq!(color_state.ctm_blob_id, Some(42));

        let (old_gamma, old_ctm) = color_state.apply_committed_color_blobs(None, Some(43), false);
        assert_eq!(old_gamma, None);
        assert_eq!(old_ctm, Some(42));
        assert_eq!(color_state.ctm_blob_id, Some(43));
    }

    #[test]
    fn reusable_hdr_blob_id_matches_only_identical_payload() {
        let old = [1u8; 32];
        let new = [2u8; 32];
        let held = Some(HeldHdrBlob { id: 77, bytes: old });
        assert_eq!(reusable_hdr_blob_id(held, old), Some(77));
        assert_eq!(reusable_hdr_blob_id(held, new), None);
        assert_eq!(reusable_hdr_blob_id(None, old), None);
    }

    #[test]
    fn output_color_state_arm_for_crtc_properties_sets_dirty_only_for_present_props() {
        let mut empty = OutputColorState::default();
        empty.arm_for_crtc_properties(&CrtcColorProperties::default());
        assert!(!empty.gamma_dirty);
        assert!(!empty.degamma_dirty);
        assert!(!empty.ctm_dirty);

        let mut partial = OutputColorState::default();
        partial.arm_for_crtc_properties(&CrtcColorProperties {
            gamma_lut: Some(prop(1)),
            gamma_lut_size: 256,
            degamma_lut: None,
            ctm: Some(prop(3)),
        });
        assert!(partial.gamma_dirty);
        assert!(!partial.degamma_dirty);
        assert!(partial.ctm_dirty);

        let mut all = OutputColorState::default();
        all.arm_for_crtc_properties(&CrtcColorProperties {
            gamma_lut: Some(prop(1)),
            gamma_lut_size: 256,
            degamma_lut: Some(prop(2)),
            ctm: Some(prop(3)),
        });
        assert!(all.gamma_dirty);
        assert!(all.degamma_dirty);
        assert!(all.ctm_dirty);

        all.apply_committed_color_blobs(Some(10), Some(20), true);
        assert!(!all.gamma_dirty);
        assert!(!all.degamma_dirty);
        assert!(!all.ctm_dirty);
    }

    #[test]
    fn rearm_output_color_and_vrr_for_restore_resets_hdr_vrr_content_type_and_color_dirty() {
        let mut programmed_content_type = Some(4);
        let mut programmed_hdr = Some(ProgrammedHdr::On([9u8; 32]));
        let mut committed_vrr_enabled = Some(true);
        let lut = vec![0, 0, 0, 65535, 65535, 65535];
        let ctm = ColorTransformMatrix::identity();
        let mut color_state = OutputColorState {
            gamma_lut: Some(lut.clone()),
            ctm: Some(ctm),
            gamma_dirty: false,
            degamma_dirty: false,
            ctm_dirty: false,
            gamma_blob_id: Some(11),
            ctm_blob_id: Some(12),
        };
        let props = CrtcColorProperties {
            gamma_lut: Some(prop(1)),
            gamma_lut_size: 2,
            degamma_lut: Some(prop(2)),
            ctm: Some(prop(3)),
        };

        rearm_output_color_and_vrr_for_restore(
            &mut programmed_content_type,
            &mut programmed_hdr,
            &mut committed_vrr_enabled,
            &mut color_state,
            &props,
        );

        assert_eq!(programmed_content_type, None);
        assert_eq!(programmed_hdr, None);
        assert_eq!(committed_vrr_enabled, None);
        assert!(color_state.gamma_dirty);
        assert!(color_state.degamma_dirty);
        assert!(color_state.ctm_dirty);
        assert_eq!(color_state.gamma_lut.as_deref(), Some(lut.as_slice()));
        assert_eq!(color_state.ctm, Some(ctm));
    }

    #[test]
    fn commit_pause_reset_with_retry_retries_eintr_only_when_blocking() {
        let mut blocking_calls = 0usize;
        let result = super::commit_pause_reset_with_retry(true, || {
            blocking_calls += 1;
            if blocking_calls < 3 {
                Err(std::io::Error::from_raw_os_error(libc::EINTR))
            } else {
                Ok(())
            }
        });
        assert!(result.is_ok());
        assert_eq!(blocking_calls, 3);

        let mut nonblocking_calls = 0usize;
        let result = super::commit_pause_reset_with_retry(false, || {
            nonblocking_calls += 1;
            Err(std::io::Error::from_raw_os_error(libc::EINTR))
        });
        assert_eq!(result.unwrap_err().raw_os_error(), Some(libc::EINTR));
        assert_eq!(nonblocking_calls, 1);

        let mut non_eintr_calls = 0usize;
        let result = super::commit_pause_reset_with_retry(true, || {
            non_eintr_calls += 1;
            Err(std::io::Error::from_raw_os_error(libc::EACCES))
        });
        assert_eq!(result.unwrap_err().raw_os_error(), Some(libc::EACCES));
        assert_eq!(non_eintr_calls, 1);
    }

    #[test]
    fn apply_committed_color_blobs_preserves_ctm_blob_when_not_dirty() {
        let mut color_state = OutputColorState {
            gamma_lut: None,
            ctm: Some(ColorTransformMatrix::identity()),
            gamma_dirty: false,
            degamma_dirty: false,
            ctm_dirty: false,
            gamma_blob_id: None,
            ctm_blob_id: Some(77),
        };
        let (old_gamma, old_ctm) = color_state.apply_committed_color_blobs(None, None, false);
        assert_eq!(old_gamma, None);
        assert_eq!(old_ctm, None);
        assert_eq!(color_state.ctm_blob_id, Some(77));
        assert!(!color_state.ctm_dirty);
    }
}

#[cfg(test)]
mod phase_tests {
    use std::time::Instant;

    use crate::{
        runner::{Dispatcher, Phase},
        scheduler::frame_clock::{ClockDecision, ClockDisposition, FrameClockMode},
        state::OutputId,
    };

    use super::{DrmAction, VisualAnimationPumpAction};

    #[test]
    fn drm_and_animation_pump_action_phases_and_kick_coalescing() {
        let now = Instant::now();
        let output_id = OutputId::from(1usize);
        let decision = ClockDecision {
            target_present: Some(now),
            latest_render_start: now,
            latest_submit_or_commit: now,
            mode: FrameClockMode::Fixed,
            disposition: ClockDisposition::RenderNow,
        };

        let mut dispatcher = Dispatcher::default();

        dispatcher.dispatch_to(output_id, DrmAction::RenderFrame { decision });
        dispatcher.dispatch_to(
            output_id,
            DrmAction::FlipComplete {
                sequence: 1,
                tv_sec: 0,
                tv_usec: 0,
                crtc_id: 1,
                submission_token: 1,
                generation: 1,
            },
        );
        dispatcher.dispatch_to(output_id, DrmAction::FlipWatchdog);
        dispatcher.dispatch_to(output_id, DrmAction::SessionChanged { active: true });
        dispatcher.dispatch_to(output_id, DrmAction::SyncPower);

        assert_eq!(
            dispatcher
                .test_queued_phase::<DrmAction>(|a| matches!(a, DrmAction::RenderFrame { .. })),
            Some(Phase::Present)
        );
        assert_eq!(
            dispatcher
                .test_queued_phase::<DrmAction>(|a| matches!(a, DrmAction::FlipComplete { .. })),
            Some(Phase::EventHandling)
        );
        assert_eq!(
            dispatcher.test_queued_phase::<DrmAction>(|a| matches!(a, DrmAction::FlipWatchdog)),
            Some(Phase::EventHandling)
        );
        assert_eq!(
            dispatcher
                .test_queued_phase::<DrmAction>(|a| matches!(a, DrmAction::SessionChanged { .. })),
            Some(Phase::EventHandling)
        );
        assert_eq!(
            dispatcher.test_queued_phase::<DrmAction>(|a| matches!(a, DrmAction::SyncPower)),
            Some(Phase::EventHandling)
        );

        dispatcher.dispatch(VisualAnimationPumpAction::Kick);
        dispatcher.dispatch(VisualAnimationPumpAction::Kick);
        assert_eq!(
            dispatcher.test_count_queued_action::<VisualAnimationPumpAction>(|a| matches!(
                a,
                VisualAnimationPumpAction::Kick
            )),
            1
        );
        assert_eq!(
            dispatcher.test_queued_phase::<VisualAnimationPumpAction>(|a| matches!(
                a,
                VisualAnimationPumpAction::Kick
            )),
            Some(Phase::Present)
        );

        dispatcher
            .dispatch(VisualAnimationPumpAction::KickOutput { output_id, sample_at: Some(now) });
        dispatcher
            .dispatch(VisualAnimationPumpAction::KickOutput { output_id, sample_at: Some(now) });
        assert_eq!(
            dispatcher.test_count_queued_action::<VisualAnimationPumpAction>(|a| matches!(
                a,
                VisualAnimationPumpAction::KickOutput { .. }
            )),
            2
        );
        assert_eq!(
            dispatcher.test_queued_phase::<VisualAnimationPumpAction>(|a| matches!(
                a,
                VisualAnimationPumpAction::KickOutput { .. }
            )),
            Some(Phase::Present)
        );
    }

    #[test]
    fn compute_mirror_letterbox_preserves_aspect_ratio_for_same_wider_and_taller_targets() {
        // 16:9 -> 16:9 exact fit
        let (rect, scale) = super::compute_mirror_letterbox(1920, 1080, 1920, 1080);
        assert_eq!(rect, crate::region::RectI::new(0, 0, 1920, 1080).unwrap());
        assert!((scale - 1.0).abs() < 1e-9);

        // 16:9 -> 4:3 letterbox (bars top & bottom)
        let (rect, scale) = super::compute_mirror_letterbox(1920, 1080, 1600, 1200);
        assert_eq!(rect, crate::region::RectI::new(0, 150, 1600, 900).unwrap());
        assert!((scale - (1600.0 / 1920.0)).abs() < 1e-9);

        // 4:3 -> 16:9 pillarbox (bars left & right)
        let (rect, scale) = super::compute_mirror_letterbox(1600, 1200, 1920, 1080);
        assert_eq!(rect, crate::region::RectI::new(240, 0, 1440, 1080).unwrap());
        assert!((scale - 0.9).abs() < 1e-9);

        // 4K -> 1080p downscale
        let (rect, scale) = super::compute_mirror_letterbox(3840, 2160, 1920, 1080);
        assert_eq!(rect, crate::region::RectI::new(0, 0, 1920, 1080).unwrap());
        assert!((scale - 0.5).abs() < 1e-9);
    }

    #[test]
    fn resolve_hw_kms_target_size_checks_mode_fractional_and_limits() {
        use crate::config::SupersampleMode;

        // Auto with fractional candidate within DRM and GPU limits -> Some
        assert_eq!(
            super::resolve_hw_kms_target_size(
                SupersampleMode::Auto,
                Some((5120, 2880)),
                (16384, 16384),
                16384,
            ),
            Some((5120, 2880))
        );

        // Off or Gpu -> None (M3a)
        assert_eq!(
            super::resolve_hw_kms_target_size(
                SupersampleMode::Off,
                Some((5120, 2880)),
                (16384, 16384),
                16384,
            ),
            None
        );
        assert_eq!(
            super::resolve_hw_kms_target_size(
                SupersampleMode::Gpu,
                Some((5120, 2880)),
                (16384, 16384),
                16384,
            ),
            None
        );

        // Non-fractional / missing candidate or non-positive dims -> None
        assert_eq!(
            super::resolve_hw_kms_target_size(SupersampleMode::Auto, None, (16384, 16384), 16384,),
            None
        );
        assert_eq!(
            super::resolve_hw_kms_target_size(
                SupersampleMode::Auto,
                Some((0, 2880)),
                (16384, 16384),
                16384,
            ),
            None
        );

        // gpu_max == 0 conservatively declines
        assert_eq!(
            super::resolve_hw_kms_target_size(
                SupersampleMode::Auto,
                Some((5120, 2880)),
                (16384, 16384),
                0,
            ),
            None
        );

        // Exceeds drm_max or gpu_max -> None
        assert_eq!(
            super::resolve_hw_kms_target_size(
                SupersampleMode::Auto,
                Some((5120, 2880)),
                (4096, 4096),
                16384,
            ),
            None
        );
        assert_eq!(
            super::resolve_hw_kms_target_size(
                SupersampleMode::Auto,
                Some((5120, 2880)),
                (16384, 16384),
                4096,
            ),
            None
        );

        // Exact boundary match -> Some
        assert_eq!(
            super::resolve_hw_kms_target_size(
                SupersampleMode::Auto,
                Some((5120, 2880)),
                (5120, 2880),
                5120,
            ),
            Some((5120, 2880))
        );
    }

    #[test]
    fn scale_damage_rect_to_crtc_maps_2x_damage_into_mode_bounds() {
        use crate::region::RectI;

        // Full 5120x2880 -> 3840x2160
        assert_eq!(
            super::scale_damage_rect_to_crtc(
                RectI::new(0, 0, 5120, 2880).unwrap(),
                (5120, 2880),
                (3840, 2160),
            ),
            Some(RectI::new(0, 0, 3840, 2160).unwrap())
        );

        // Fractional sub-rect rounds outward and stays inside CRTC bounds
        // [2..5) * 3/4 = [1.5..3.75) -> [1..4) => x=1, w=3
        assert_eq!(
            super::scale_damage_rect_to_crtc(
                RectI::new(2, 2, 3, 3).unwrap(),
                (5120, 2880),
                (3840, 2160),
            ),
            Some(RectI::new(1, 1, 3, 3).unwrap())
        );

        // Edge pixel clamps cleanly to mode bounds
        assert_eq!(
            super::scale_damage_rect_to_crtc(
                RectI::new(5119, 2879, 10, 10).unwrap(),
                (5120, 2880),
                (3840, 2160),
            ),
            Some(RectI::new(3839, 2159, 1, 1).unwrap())
        );

        // Out-of-bounds rect returns None
        assert_eq!(
            super::scale_damage_rect_to_crtc(
                RectI::new(5120, 0, 10, 10).unwrap(),
                (5120, 2880),
                (3840, 2160),
            ),
            None
        );
    }

    #[test]
    fn inhibit_overlays_true_when_supersample_active() {
        assert!(!super::should_inhibit_overlays(false, false, false, false, false, false));
        assert!(super::should_inhibit_overlays(false, false, false, false, false, true));
    }

    #[test]
    fn shm_capture_downsamples_2x_buffer_to_crtc_rect() {
        use crate::region::RectI;

        // 4x4 render buffer downsampled to 2x2 CRTC buffer (and sub-rect 1x1 at (1,1))
        let mut src_pixels = Vec::with_capacity(4 * 4 * 4);
        for y in 0..4usize {
            for x in 0..4usize {
                // Top-left 2x2: (10,20,30,255); bottom-right 2x2: (200,100,50,255); others: (40,80,120,255)
                let px = if x < 2 && y < 2 {
                    [10u8, 20, 30, 255]
                } else if x >= 2 && y >= 2 {
                    [200u8, 100, 50, 255]
                } else {
                    [40u8, 80, 120, 255]
                };
                src_pixels.extend_from_slice(&px);
            }
        }
        let mut requested_rect = None;
        let (bytes, read_ok) = super::read_output_capture_rect_with(
            |rect, stride, dst| {
                requested_rect = Some(rect);
                assert_eq!(rect, RectI::new(0, 0, 4, 4).unwrap());
                assert_eq!(stride, 16);
                dst.copy_from_slice(&src_pixels);
                true
            },
            (4, 4),
            (2, 2),
            crate::capture::CapturePixelRect { x: 0, y: 0, width: 2, height: 2 },
            8,
            crate::capture::CaptureCursor::Hidden,
            None,
        );
        assert!(read_ok);
        assert_eq!(requested_rect, Some(RectI::new(0, 0, 4, 4).unwrap()));
        assert_eq!(
            bytes,
            vec![10, 20, 30, 255, 40, 80, 120, 255, 40, 80, 120, 255, 200, 100, 50, 255,]
        );
    }

    #[test]
    fn resolve_supersample_auto_falls_back_to_gpu_2pass_when_hw_kms_rejected() {
        use crate::config::SupersampleMode;

        // Auto with hw-kms ineligible (exceeds drm_max) -> gpu-2pass engages if supported & fits gpu_max.
        assert_eq!(
            super::resolve_hw_kms_target_size(
                SupersampleMode::Auto,
                Some((5120, 2880)),
                (4096, 4096),
                16384,
            ),
            None
        );
        assert_eq!(
            super::resolve_gpu_supersample_size(
                SupersampleMode::Auto,
                Some((5120, 2880)),
                16384,
                true,
                false,
                false,
            ),
            Some((5120, 2880))
        );

        // Auto when hw-kms TEST_ONLY was rejected (hw_kms_active=false, hw_kms_deferred=false) -> gpu-2pass.
        assert_eq!(
            super::resolve_gpu_supersample_size(
                SupersampleMode::Auto,
                Some((5120, 2880)),
                16384,
                true,
                false,
                false,
            ),
            Some((5120, 2880))
        );

        // Auto when hw-kms probe was deferred (VT inactive) -> do not engage gpu-2pass yet.
        assert_eq!(
            super::resolve_gpu_supersample_size(
                SupersampleMode::Auto,
                Some((5120, 2880)),
                16384,
                true,
                false,
                true,
            ),
            None
        );

        // Auto when hw-kms is active -> gpu-2pass stays off.
        assert_eq!(
            super::resolve_gpu_supersample_size(
                SupersampleMode::Auto,
                Some((5120, 2880)),
                16384,
                true,
                true,
                false,
            ),
            None
        );

        // Auto when renderer does not support gpu-2pass (e.g. amdgpu / GLES 2) -> falls back to native.
        assert_eq!(
            super::resolve_gpu_supersample_size(
                SupersampleMode::Auto,
                Some((5120, 2880)),
                16384,
                false,
                false,
                false,
            ),
            None
        );
    }

    #[test]
    fn resolve_supersample_gpu_mode_uses_gpu_2pass_and_skips_when_unsupported() {
        use crate::config::SupersampleMode;

        // Gpu mode never selects hw-kms.
        assert_eq!(
            super::resolve_hw_kms_target_size(
                SupersampleMode::Gpu,
                Some((5120, 2880)),
                (16384, 16384),
                16384,
            ),
            None
        );

        // Gpu mode with supported renderer & CRTC-sized buffer -> Some((5120, 2880)).
        assert_eq!(
            super::resolve_gpu_supersample_size(
                SupersampleMode::Gpu,
                Some((5120, 2880)),
                16384,
                true,
                false,
                false,
            ),
            Some((5120, 2880))
        );

        // Unsupported renderer (e.g. amdgpu / GLES 2) -> None (native fractional scaling).
        assert_eq!(
            super::resolve_gpu_supersample_size(
                SupersampleMode::Gpu,
                Some((5120, 2880)),
                16384,
                false,
                false,
                false,
            ),
            None
        );

        // Scanout buffer still at hw-kms size -> None until reverted to CRTC size.
        assert_eq!(
            super::resolve_gpu_supersample_size(
                SupersampleMode::Gpu,
                Some((5120, 2880)),
                16384,
                true,
                true,
                false,
            ),
            None
        );

        // Exceeds gpu_max or missing candidate -> None.
        assert_eq!(
            super::resolve_gpu_supersample_size(
                SupersampleMode::Gpu,
                Some((5120, 2880)),
                4096,
                true,
                false,
                false,
            ),
            None
        );
        assert_eq!(
            super::resolve_gpu_supersample_size(
                SupersampleMode::Gpu,
                None,
                16384,
                true,
                false,
                false,
            ),
            None
        );

        // Off mode -> always None.
        assert_eq!(
            super::resolve_gpu_supersample_size(
                SupersampleMode::Off,
                Some((5120, 2880)),
                16384,
                true,
                false,
                false,
            ),
            None
        );
    }

    #[test]
    fn gpu_2pass_scales_fb_damage_clips_to_crtc_buffer() {
        use crate::region::{DamageRegion, RectI};

        let output_bounds = RectI::new(0, 0, 5120, 2880).unwrap();
        let buf_size = (3840, 2160);

        let mut damage = DamageRegion::new();
        damage.add_rect(RectI::new(2, 2, 3, 3).unwrap());
        damage.add_rect(RectI::new(5119, 2879, 10, 10).unwrap());

        let rects = super::kms_submit::fb_damage_clips_rects(&damage, output_bounds, buf_size);
        assert_eq!(rects.len(), 2);
        assert_eq!([rects[0].x1, rects[0].y1, rects[0].x2, rects[0].y2], [1, 1, 4, 4]);
        assert_eq!([rects[1].x1, rects[1].y1, rects[1].x2, rects[1].y2], [3839, 2159, 3840, 2160]);

        // Native 1:1 output_bounds == buf_size keeps rects unscaled.
        let native_bounds = RectI::new(0, 0, 3840, 2160).unwrap();
        let native_damage = DamageRegion::from_rect(RectI::new(10, 20, 100, 50).unwrap());
        let native_rects =
            super::kms_submit::fb_damage_clips_rects(&native_damage, native_bounds, buf_size);
        assert_eq!(native_rects.len(), 1);
        assert_eq!(
            [native_rects[0].x1, native_rects[0].y1, native_rects[0].x2, native_rects[0].y2],
            [10, 20, 110, 70]
        );
    }
}
