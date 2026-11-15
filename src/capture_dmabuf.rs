//! DMA-BUF capture: which client dma-bufs a capture accepts, importing them as render
//! targets, the GPU copy, and waiting for that copy before `ready`.
//!
//! An output copy samples the frame tema just rendered and draws the captured rect, then the
//! cursor, into the client's buffer (jay `gfx_api.rs` `copy_texture`, Hyprland
//! `ScreenshareFrame.cpp` `copyDmabuf`). A toplevel copy draws the toplevel's recipe straight
//! into the client's buffer. See ARCHITECTURE.md 5.8.

use std::{
    io,
    os::fd::{AsRawFd, OwnedFd},
    sync::atomic::{AtomicU64, Ordering},
};

use drm::buffer::DrmFourcc;

use crate::{
    buffer_content::BufferContent,
    capture::{CaptureJobId, CaptureTarget, ToplevelKey},
    dmabuf::DmaBuf,
    drm::FormatKind,
    io_uring::{model::IoUringAction, ring::RingId},
    protocol_generated::Array,
    render::{FormatSupport, Renderer},
    runner::{Dispatcher, Model, Redispatcher},
    state::{DrmId, State},
};

model_instance_id!(pub(crate) CaptureFenceWaiterId => CaptureFenceWaiter);

pub(crate) fn fresh_fence_waiter_id() -> CaptureFenceWaiterId {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    CaptureFenceWaiterId::from(NEXT_ID.fetch_add(1, Ordering::Relaxed))
}

/// Polls the fence of one dma-buf capture copy, then completes the job.
pub(crate) struct CaptureFenceWaiter {
    waiter_id: CaptureFenceWaiterId,
    job_id: CaptureJobId,
    fence: OwnedFd,
    /// The pending poll.
    op_id: Option<RingId>,
}

#[derive(Debug)]
pub(crate) enum CaptureFenceWaiterAction {
    Start,
    Ready,
    Failed,
    Stop,
}

impl CaptureFenceWaiter {
    pub(crate) fn new(
        waiter_id: CaptureFenceWaiterId,
        job_id: CaptureJobId,
        fence: OwnedFd,
    ) -> Self {
        Self { waiter_id, job_id, fence, op_id: None }
    }
}

impl Model for CaptureFenceWaiter {
    type Action = CaptureFenceWaiterAction;

    const START: Option<Self::Action> = Some(CaptureFenceWaiterAction::Start);
    const STOP: Option<Self::Action> = Some(CaptureFenceWaiterAction::Stop);

    fn process(
        &mut self,
        state: &mut State,
        action: Self::Action,
        dispatcher: &mut Dispatcher,
    ) -> std::result::Result<(), crate::runner::ModelFailure> {
        match action {
            CaptureFenceWaiterAction::Start => {
                let op_id = RingId::fresh();
                self.op_id = Some(op_id);
                dispatcher.dispatch(IoUringAction::Poll {
                    id: Some(op_id),
                    fd: self.fence.as_raw_fd(),
                    dispatch_to: Redispatcher::to_instance(
                        self.waiter_id,
                        |result: io::Result<crate::io_uring::ring::PollCompleted>| match result {
                            Ok(_) => CaptureFenceWaiterAction::Ready,
                            Err(error) => {
                                log::warn!("capture fence poll failed: {:?}", error);
                                CaptureFenceWaiterAction::Failed
                            }
                        },
                    ),
                });
            }
            CaptureFenceWaiterAction::Ready => {
                // A poll is multishot: remove it.
                if let Some(op_id) = self.op_id.take() {
                    dispatcher.dispatch(IoUringAction::PollRemove { target: op_id });
                }
                crate::capture::finish_dmabuf_capture(state, dispatcher, self.job_id, true);
                dispatcher.stop_model(self.waiter_id);
            }
            CaptureFenceWaiterAction::Failed => {
                self.op_id = None;
                crate::capture::finish_dmabuf_capture(state, dispatcher, self.job_id, false);
                dispatcher.stop_model(self.waiter_id);
            }
            CaptureFenceWaiterAction::Stop => {
                if let Some(op_id) = self.op_id.take() {
                    dispatcher.dispatch(IoUringAction::PollRemove { target: op_id });
                }
            }
        }
        Ok(())
    }
}

/// Formats every capture can write, in advertising order. Same pair and order as
/// `crate::drm::shm_capture_formats`.
const CAPTURE_FOURCCS_8BIT: [DrmFourcc; 2] = [DrmFourcc::Argb8888, DrmFourcc::Xrgb8888];
/// Added after the 8-bit pair when the source output renders 10-bit.
const CAPTURE_FOURCCS_10BIT: [DrmFourcc; 2] = [DrmFourcc::Xrgb2101010, DrmFourcc::Xbgr2101010];

/// One advertised dma-buf format and the modifiers a client may allocate it with.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CaptureDmabufFormat {
    pub fourcc: DrmFourcc,
    /// Sorted, no duplicates, never empty.
    pub modifiers: Vec<u64>,
}

/// Where and how a client allocates a dma-buf for one capture source.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CaptureDmabufConstraints {
    /// The device that draws the copy.
    pub drm_id: DrmId,
    /// Sent as `dmabuf_device`: the device's render node, like linux-dmabuf `main_device`.
    pub device: libc::dev_t,
    /// Never empty.
    pub formats: Vec<CaptureDmabufFormat>,
}

/// Why a dma-buf cannot receive a capture.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CaptureDmabufError {
    NotDmabuf,
    /// No DRM device can draw this source, or it renders no capture format.
    NoDevice,
    Size,
    Format,
    Modifier,
}

/// Formats a capture can write, with the modifiers the renderer can both draw into and
/// sample (linux-dmabuf `create` test-imports the buffer for sampling).
pub(crate) fn capture_dmabuf_formats(
    render_formats: &[FormatSupport],
    sample_formats: &[FormatSupport],
    ten_bit_source: bool,
) -> Vec<CaptureDmabufFormat> {
    let mut wanted: Vec<DrmFourcc> = CAPTURE_FOURCCS_8BIT.to_vec();
    if ten_bit_source {
        wanted.extend(CAPTURE_FOURCCS_10BIT);
    }
    wanted
        .into_iter()
        .filter_map(|fourcc| {
            let render = render_formats
                .iter()
                .find(|format| format.fourcc == fourcc)?;
            let sample = sample_formats
                .iter()
                .find(|format| format.fourcc == fourcc)?;
            let mut modifiers: Vec<u64> = render
                .modifiers
                .iter()
                .copied()
                .filter(|modifier| sample.modifiers.contains(modifier))
                .collect();
            modifiers.sort_unstable();
            modifiers.dedup();
            if modifiers.is_empty() {
                return None;
            }
            Some(CaptureDmabufFormat { fourcc, modifiers })
        })
        .collect()
}

/// Whether `dmabuf` (an output render buffer) can be sampled as a texture. Probed once per
/// render buffer; an output whose buffer cannot be sampled stays SHM-only. The first failure
/// is logged at info, later ones (the second buffer, other outputs, mode changes) at debug.
pub(crate) fn probe_capture_sampleable(renderer: &mut dyn Renderer, dmabuf: &DmaBuf) -> bool {
    static LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    match renderer.test_import_dmabuf(dmabuf) {
        Ok(()) => true,
        Err(error) => {
            if LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                log::debug!("output buffer cannot be sampled; dma-buf capture is off: {error}");
            } else {
                log::info!("output buffer cannot be sampled; dma-buf capture is off: {error}");
            }
            false
        }
    }
}

/// Device that draws a toplevel capture: the one behind its primary output, else the first.
pub(crate) fn toplevel_dmabuf_device(state: &State, key: ToplevelKey) -> Option<DrmId> {
    let from_output = crate::capture::toplevel_rendered_bounds(state, key)
        .and_then(|bounds| state.primary_output_for_rect(bounds, None))
        .and_then(|output_id| state.outputs.try_get(output_id))
        .map(|output| output.backend.drm_id);
    from_output.or_else(|| state.drm.iter().next().map(|(drm_id, _)| drm_id))
}

/// Dma-buf constraints for a capture source. `None` keeps the source SHM-only.
pub(crate) fn dmabuf_constraints(
    state: &State,
    target: CaptureTarget,
) -> Option<CaptureDmabufConstraints> {
    #[cfg(test)]
    if let Some(constraints) = &state.capture_dmabuf_override {
        return Some(constraints.clone());
    }
    let (drm_id, ten_bit_source) = match target {
        CaptureTarget::Output(output_id) => {
            let output = state.outputs.try_get(output_id)?;
            let drm_id = output.backend.drm_id;
            let drm = state.drm.try_get(drm_id)?;
            if !drm.output_buffer_sampleable(output.drm_crtc_id) {
                return None;
            }
            let pq = output.color_description.transfer_function()
                == crate::color::TransferFunction::St2084Pq;
            let ten_bit = !pq
                && drm
                    .output_render_format(output.drm_crtc_id)
                    .is_some_and(|format| format.kind == FormatKind::Rgb10);
            (drm_id, ten_bit)
        }
        CaptureTarget::Toplevel(key) => (toplevel_dmabuf_device(state, key)?, false),
    };
    let drm = state.drm.try_get(drm_id)?;
    let device = crate::dmabuf_feedback::render_dev_t(drm)?;
    let formats = capture_dmabuf_formats(
        drm.capture_render_formats(),
        drm.capture_sample_formats(),
        ten_bit_source,
    );
    if formats.is_empty() {
        return None;
    }
    Some(CaptureDmabufConstraints { drm_id, device, formats })
}

/// Constraints an ext-image-copy session advertises. A cursor session stays SHM-only.
pub(crate) fn session_dmabuf_constraints(
    state: &State,
    target: CaptureTarget,
    cursor: bool,
) -> Option<CaptureDmabufConstraints> {
    if cursor {
        return None;
    }
    dmabuf_constraints(state, target)
}

/// Check a destination against `constraints`. `check_modifier` is off for wlr-screencopy,
/// which never advertises modifiers.
pub(crate) fn validate_capture_dmabuf(
    content: &BufferContent,
    width: i32,
    height: i32,
    constraints: &CaptureDmabufConstraints,
    check_modifier: bool,
) -> Result<(), CaptureDmabufError> {
    let Some(dmabuf) = content.dmabuf() else {
        return Err(CaptureDmabufError::NotDmabuf);
    };
    if content.import_rejected() {
        return Err(CaptureDmabufError::Format);
    }
    if dmabuf.width != width || dmabuf.height != height {
        return Err(CaptureDmabufError::Size);
    }
    let Some(format) = constraints
        .formats
        .iter()
        .find(|format| format.fourcc == dmabuf.format.drm)
    else {
        return Err(CaptureDmabufError::Format);
    };
    if check_modifier && !format.modifiers.contains(&dmabuf.modifier.0) {
        return Err(CaptureDmabufError::Modifier);
    }
    Ok(())
}

/// `dmabuf_device` payload: the `dev_t` in native byte order.
pub(crate) fn device_array(device: libc::dev_t) -> Array {
    Array(device.to_ne_bytes().to_vec())
}

/// `dmabuf_format` modifiers payload: each `u64` in native byte order.
pub(crate) fn modifier_array(modifiers: &[u64]) -> Array {
    Array(
        modifiers
            .iter()
            .flat_map(|modifier| modifier.to_ne_bytes())
            .collect(),
    )
}

/// Constraints for tests: DRM id 1 (the device of `test_output_drm1`), dev_t `0xe280`.
#[cfg(test)]
pub(crate) fn test_constraints(formats: &[(DrmFourcc, &[u64])]) -> CaptureDmabufConstraints {
    CaptureDmabufConstraints {
        drm_id: DrmId::from(1usize),
        device: 0xe280,
        formats: formats
            .iter()
            .map(|(fourcc, modifiers)| CaptureDmabufFormat {
                fourcc: *fourcc,
                modifiers: modifiers.to_vec(),
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn content(
        width: i32,
        height: i32,
        format: &'static crate::drm::Format,
        modifier: u64,
    ) -> std::rc::Rc<BufferContent> {
        let fd = std::os::fd::OwnedFd::from(std::fs::File::open("/dev/null").unwrap());
        BufferContent::new_dmabuf(
            crate::dmabuf::DmaBuf {
                id: crate::dmabuf::DmaBufId::next(),
                width,
                height,
                format,
                modifier: crate::drm::Modifier(modifier),
                planes: Box::new([crate::dmabuf::DmaBufPlane {
                    offset: 0,
                    stride: (width as u32) * 4,
                    fd,
                }]),
                sampling_device: None,
            },
            false,
            false,
        )
    }

    #[test]
    fn capture_formats_follow_the_renderer_and_the_source_depth() {
        let render_formats = vec![
            FormatSupport { fourcc: DrmFourcc::Xrgb8888, modifiers: vec![5, 0, 5] },
            FormatSupport { fourcc: DrmFourcc::Argb8888, modifiers: vec![] },
            FormatSupport { fourcc: DrmFourcc::Xrgb2101010, modifiers: vec![0] },
        ];
        let sample_formats = render_formats.clone();
        assert_eq!(
            capture_dmabuf_formats(&render_formats, &sample_formats, false),
            vec![CaptureDmabufFormat { fourcc: DrmFourcc::Xrgb8888, modifiers: vec![0, 5] }]
        );
        assert_eq!(
            capture_dmabuf_formats(&render_formats, &sample_formats, true),
            vec![
                CaptureDmabufFormat { fourcc: DrmFourcc::Xrgb8888, modifiers: vec![0, 5] },
                CaptureDmabufFormat { fourcc: DrmFourcc::Xrgb2101010, modifiers: vec![0] },
            ]
        );
    }

    #[test]
    fn a_render_only_modifier_is_not_advertised() {
        let render_formats = vec![
            FormatSupport { fourcc: DrmFourcc::Xrgb8888, modifiers: vec![5, 0, 5] },
            FormatSupport { fourcc: DrmFourcc::Argb8888, modifiers: vec![] },
            FormatSupport { fourcc: DrmFourcc::Xrgb2101010, modifiers: vec![0] },
        ];
        let sample_formats =
            vec![FormatSupport { fourcc: DrmFourcc::Xrgb8888, modifiers: vec![0] }];
        assert_eq!(
            capture_dmabuf_formats(&render_formats, &sample_formats, true),
            vec![CaptureDmabufFormat { fourcc: DrmFourcc::Xrgb8888, modifiers: vec![0] }]
        );
    }

    #[test]
    fn an_unsampleable_output_buffer_is_detected() {
        let c = content(4, 2, crate::drm::XRGB8888, 0);
        assert!(probe_capture_sampleable(
            &mut crate::render::mock::MockRenderer::default(),
            c.dmabuf().unwrap()
        ));
        let mut renderer = crate::render::mock::MockRenderer::default();
        renderer.fail_dmabuf_import();
        assert!(!probe_capture_sampleable(&mut renderer, c.dmabuf().unwrap()));
    }

    #[test]
    fn a_dmabuf_is_checked_for_size_format_and_modifier() {
        let c = test_constraints(&[(DrmFourcc::Xrgb8888, &[0])]);
        assert_eq!(
            validate_capture_dmabuf(&content(4, 2, crate::drm::XRGB8888, 0), 4, 2, &c, true),
            Ok(())
        );
        assert_eq!(
            validate_capture_dmabuf(&content(4, 2, crate::drm::XRGB8888, 0), 4, 3, &c, true),
            Err(CaptureDmabufError::Size)
        );
        assert_eq!(
            validate_capture_dmabuf(&content(4, 2, crate::drm::ARGB8888, 0), 4, 2, &c, true),
            Err(CaptureDmabufError::Format)
        );
        assert_eq!(
            validate_capture_dmabuf(
                &content(4, 2, crate::drm::XRGB8888, 0x0100_0000_0000_0001),
                4,
                2,
                &c,
                true
            ),
            Err(CaptureDmabufError::Modifier)
        );
        assert_eq!(
            validate_capture_dmabuf(
                &content(4, 2, crate::drm::XRGB8888, 0x0100_0000_0000_0001),
                4,
                2,
                &c,
                false
            ),
            Ok(())
        );
        let shm = BufferContent::new_single_pixel(0, 0, 0, u32::MAX);
        assert_eq!(
            validate_capture_dmabuf(&shm, 4, 2, &c, true),
            Err(CaptureDmabufError::NotDmabuf)
        );
    }

    #[test]
    fn no_device_and_no_override_means_shm_only() {
        let state = crate::test_support::state_for_tests();
        assert!(dmabuf_constraints(
            &state,
            CaptureTarget::Output(crate::state::OutputId::from(0usize))
        )
        .is_none());
    }

    #[test]
    fn the_test_override_replaces_the_drm_lookup() {
        let mut state = crate::test_support::state_for_tests();
        state.capture_dmabuf_override = Some(test_constraints(&[(DrmFourcc::Argb8888, &[0])]));
        let target = CaptureTarget::Output(crate::state::OutputId::from(0usize));
        assert_eq!(
            dmabuf_constraints(&state, target),
            Some(test_constraints(&[(DrmFourcc::Argb8888, &[0])]))
        );
        assert!(session_dmabuf_constraints(&state, target, true).is_none());
        assert!(session_dmabuf_constraints(&state, target, false).is_some());
    }

    #[test]
    fn arrays_are_native_endian() {
        assert_eq!(device_array(0x0102).0, 0x0102u64.to_ne_bytes().to_vec());
        let modifiers = modifier_array(&[1, 2]);
        assert_eq!(modifiers.0.len(), 16);
        assert_eq!(modifiers.0[..8], 1u64.to_ne_bytes());
    }
}
