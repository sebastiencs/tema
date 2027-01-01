//! DMA-BUF capture: which client dma-bufs a capture accepts, importing them as render
//! targets, the GPU copy, and waiting for that copy before `ready`.
//!
//! An output copy samples the frame tema just rendered and draws the captured rect, then the
//! cursor, into the client's buffer (jay `gfx_api.rs` `copy_texture`, Hyprland
//! `ScreenshareFrame.cpp` `copyDmabuf`). A toplevel copy draws the toplevel's recipe straight
//! into the client's buffer. See ARCHITECTURE.md 5.8.

use std::{
    io,
    os::fd::{AsFd, AsRawFd, OwnedFd},
    rc::{Rc, Weak},
    sync::atomic::{AtomicU64, Ordering},
};

use crate::{
    buffer_content::BufferContent,
    capture::{CaptureCursorImage, CaptureJobId, CapturePixelRect, CaptureTarget, ToplevelKey},
    dmabuf::{DmaBuf, DmaBufId},
    drm::FormatKind,
    io_uring::{model::IoUringAction, ring::RingId},
    kms::DrmFourcc,
    protocol_generated::Array,
    region::{DamageRegion, RectI},
    render::{
        FormatSupport, FrameElement, FramePhase, OutputFrameRecipe, RenderFrame, RenderSyncMode,
        RenderTarget, Renderer, RendererError, ShmImage, Texture, TextureElement, TextureMask,
        TextureSource,
    },
    runner::{Dispatcher, Model, ModelAction, Redispatcher},
    state::{DrmId, Output, State},
    sync::AcquireSync,
    transform::{Mat3, OutputPresentationTransform},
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

impl ModelAction for CaptureFenceWaiterAction {}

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
    type State = State;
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
        .and_then(Output::drm_id);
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
            let Some((drm_id, crtc_id)) = output.drm_ref() else {
                return None;
            };
            let drm = state.drm.try_get(drm_id)?;
            if !drm.output_buffer_sampleable(crtc_id) {
                return None;
            }
            let pq = output.color_description.transfer_function()
                == crate::color::TransferFunction::St2084Pq;
            let ten_bit = !pq
                && drm
                    .output_render_format(crtc_id)
                    .is_some_and(|format| format.kind == FormatKind::Rgb10);
            (drm_id, ten_bit)
        }
        CaptureTarget::Toplevel(key) => {
            let drm_id = toplevel_dmabuf_device(state, key)?;
            // No enabled, powered output on this device: SHM only.
            crate::capture::toplevel_dmabuf_render_output(state, key, drm_id)?;
            (drm_id, false)
        }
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

/// linux-dmabuf's main device: the first device of the feedback table. wlr-screencopy
/// clients allocate there because the protocol names no device.
pub(crate) fn linux_dmabuf_main_device(state: &State) -> Option<libc::dev_t> {
    #[cfg(test)]
    if let Some(device) = state.dmabuf_main_device_override {
        return Some(device);
    }
    crate::dmabuf_feedback::collect_devices(state)
        .first()
        .map(|device| device.dev)
}

/// The one `linux_dmabuf` format wlr-screencopy offers for an output: XRGB8888 when the
/// device renders it, else the first capture format. `None` keeps the frame SHM-only, also
/// when the output's device is not the main device.
pub(crate) fn screencopy_dmabuf_format(
    state: &State,
    output_id: crate::state::OutputId,
) -> Option<u32> {
    let constraints = dmabuf_constraints(state, CaptureTarget::Output(output_id))?;
    if Some(constraints.device) != linux_dmabuf_main_device(state) {
        return None;
    }
    let fourcc = constraints
        .formats
        .iter()
        .map(|format| format.fourcc)
        .find(|fourcc| *fourcc == DrmFourcc::Xrgb8888)
        .or_else(|| constraints.formats.first().map(|format| format.fourcc))?;
    Some(fourcc as u32)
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

/// Imported client capture buffers kept per DRM device.
pub(crate) const CAPTURE_TARGET_CACHE_LIMIT: usize = 16;

/// One client dma-buf imported as a render target.
#[derive(Debug)]
struct CaptureTargetEntry {
    id: DmaBufId,
    content: Weak<BufferContent>,
    target: Box<dyn RenderTarget>,
    /// Fence of the last render into `target`. The entry outlives its buffer until it signals.
    last_fence: Option<Rc<OwnedFd>>,
}

/// Client capture buffers of one DRM device, imported once and reused while the
/// `wl_buffer` lives. Oldest idle entries go first past the limit.
#[derive(Debug, Default)]
pub(crate) struct CaptureTargetCache {
    entries: Vec<CaptureTargetEntry>,
}

impl CaptureTargetCache {
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Drop entries whose buffer is gone and whose last render finished.
    pub(crate) fn prune(&mut self) {
        self.entries.retain(|entry| {
            entry.content.strong_count() > 0 || !fence_done(entry.last_fence.as_deref())
        });
    }

    /// Release transient per-target scratch caches on all live capture targets.
    pub(crate) fn trim_targets(&mut self) {
        self.prune();
        for entry in &mut self.entries {
            entry.target.trim_caches();
        }
    }

    /// Wait for every render still on the GPU, then drop every target. The device
    /// context must be current.
    pub(crate) fn clear_blocking(&mut self) {
        for entry in &self.entries {
            if let Some(fence) = entry.last_fence.as_deref() {
                if let Err(error) = crate::sync::wait_sync_file_cpu(fence.as_fd()) {
                    log::warn!("capture target fence wait failed: {error}");
                }
            }
        }
        self.entries.clear();
    }

    /// Index of the target for `content`, importing it on first use.
    fn index_for(
        &mut self,
        renderer: &mut dyn Renderer,
        content: &Rc<BufferContent>,
    ) -> Result<usize, RendererError> {
        renderer.make_current();
        self.prune();
        let Some(dmabuf) = content.dmabuf() else {
            return Err(RendererError::ImportFailed);
        };
        if let Some(index) = self.entries.iter().position(|entry| entry.id == dmabuf.id) {
            let entry = self.entries.remove(index);
            self.entries.push(entry);
            return Ok(self.entries.len() - 1);
        }
        let target = renderer.import_output_target(dmabuf)?;
        if target.width() != dmabuf.width || target.height() != dmabuf.height {
            return Err(RendererError::TargetFailed);
        }
        self.evict_to(CAPTURE_TARGET_CACHE_LIMIT - 1);
        self.entries.push(CaptureTargetEntry {
            id: dmabuf.id,
            content: Rc::downgrade(content),
            target,
            last_fence: None,
        });
        Ok(self.entries.len() - 1)
    }

    /// Drop the oldest idle entries until at most `keep` remain. Busy entries stay.
    fn evict_to(&mut self, keep: usize) {
        while self.entries.len() > keep {
            let Some(index) = self
                .entries
                .iter()
                .position(|entry| fence_done(entry.last_fence.as_deref()))
            else {
                break;
            };
            self.entries.remove(index);
        }
    }
}

/// `true` when there is no fence or it already signaled.
fn fence_done(fence: Option<&OwnedFd>) -> bool {
    let Some(fence) = fence else {
        return true;
    };
    let mut pfd = libc::pollfd { fd: fence.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    let ready = unsafe { libc::poll(&mut pfd, 1, 0) };
    // An errored fence reports POLLERR or POLLHUP; it will never signal, so treat it as done.
    ready > 0 && pfd.revents != 0
}

/// Explicit fence when the renderer can export one, else a blocking render.
pub(crate) fn capture_sync_mode(renderer: &dyn Renderer) -> RenderSyncMode {
    if renderer.capabilities().explicit_sync {
        RenderSyncMode::ExplicitInFence
    } else {
        RenderSyncMode::BlockingFinishFallback
    }
}

/// Make the next render wait for the output render that produced the copy's source.
pub(crate) fn wait_for_source_render(renderer: &mut dyn Renderer, fence: Option<&OwnedFd>) {
    let Some(fence) = fence else {
        return;
    };
    let copy = match fence.try_clone() {
        Ok(copy) => copy,
        Err(error) => {
            log::warn!("output fence dup failed ({error}); waiting on the CPU");
            if let Err(error) = crate::sync::wait_sync_file_cpu(fence.as_fd()) {
                log::warn!("output fence CPU wait failed: {error}");
            }
            return;
        }
    };
    if let Err(error) = renderer.wait_acquire(&AcquireSync::from_sync_file(copy)) {
        log::warn!("capture copy could not wait for the output render: {error}");
    }
}

/// One full-alpha textured quad for a capture recipe. `damage` covers the whole target.
fn copy_element(
    texture: Rc<dyn Texture>,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    target_width: i32,
    target_height: i32,
    blend: bool,
) -> FrameElement {
    let damage = RectI::new(0, 0, target_width.max(1), target_height.max(1))
        .map(DamageRegion::from_rect)
        .unwrap_or_else(DamageRegion::new);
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

/// Copy `rect` (in physical CRTC pixels) of an output buffer (`source`) drawn into
/// `crtc_width` x `crtc_height` destination space, then draw the cursor at `place` (CRTC pixels).
pub(crate) fn output_copy_recipe(
    source: Rc<dyn Texture>,
    crtc_width: i32,
    crtc_height: i32,
    rect: CapturePixelRect,
    cursor: Option<(Rc<dyn Texture>, CapturePixelRect)>,
) -> OutputFrameRecipe {
    let mut elements = vec![copy_element(
        source,
        -rect.x,
        -rect.y,
        crtc_width,
        crtc_height,
        rect.width,
        rect.height,
        false,
    )];
    if let Some((texture, place)) = cursor {
        elements.push(copy_element(
            texture,
            place.x - rect.x,
            place.y - rect.y,
            place.width,
            place.height,
            rect.width,
            rect.height,
            true,
        ));
    }
    OutputFrameRecipe { elements }
}

/// Upload the oriented cursor. `None` (logged) leaves the copy without a cursor.
fn cursor_texture(
    renderer: &mut dyn Renderer,
    cursor: &CaptureCursorImage,
) -> Option<(Rc<dyn Texture>, CapturePixelRect)> {
    let pixels = crate::capture::oriented_cursor_pixels(cursor)?;
    match renderer.import_shm(ShmImage {
        bytes: &pixels.argb,
        width: pixels.width,
        height: pixels.height,
        stride: pixels.stride,
        fourcc: DrmFourcc::Argb8888,
    }) {
        Ok(texture) => Some((texture, pixels.place)),
        Err(error) => {
            log::warn!("capture cursor upload failed: {error}");
            None
        }
    }
}

/// Tell implicit-sync readers of the client buffer to wait for our copy.
fn attach_write_fence(dmabuf: &DmaBuf, fence: &OwnedFd) {
    for plane in dmabuf.planes.iter() {
        if let Err(error) =
            crate::dmabuf::import_sync_file(&plane.fd, crate::dmabuf::DMA_BUF_SYNC_WRITE, fence)
        {
            log::debug!("capture buffer did not take an implicit write fence: {error}");
            return;
        }
    }
}

/// Make the next render wait until every earlier reader and writer of the client buffer is
/// done. Vulkan `draw::paint` waits only for the fences of sampled textures, never for its
/// target's, and the client may still be reading the previous frame from this buffer.
fn wait_for_previous_users(renderer: &mut dyn Renderer, dmabuf: &DmaBuf) {
    for plane in dmabuf.planes.iter() {
        match crate::dmabuf::export_sync_file(&plane.fd, crate::dmabuf::DMA_BUF_SYNC_WRITE) {
            Ok(fence) => {
                if let Err(error) = renderer.wait_acquire(&AcquireSync::from_sync_file(fence)) {
                    log::debug!("capture buffer wait failed: {error}");
                }
            }
            Err(error) if crate::dmabuf::sync_file_export_unsupported(&error) => return,
            Err(error) => {
                log::debug!("capture buffer fences could not be exported: {error}");
                return;
            }
        }
    }
}

/// Draw `recipe` into the client buffer behind `content`. `Ok(Some(fence))` while the GPU
/// still writes, `Ok(None)` when it already finished.
fn render_into(
    renderer: &mut dyn Renderer,
    cache: &mut CaptureTargetCache,
    content: &Rc<BufferContent>,
    recipe: &OutputFrameRecipe,
    sync_mode: RenderSyncMode,
    blur_reference: Option<(i32, i32)>,
    source_fence: Option<&OwnedFd>,
) -> Result<Option<OwnedFd>, RendererError> {
    // Import and size check first: a wait queued before a failure would stay in Vulkan's
    // pending acquires and delay an unrelated later render.
    let index = cache.index_for(renderer, content)?;
    let Some(full) =
        RectI::new(0, 0, cache.entries[index].target.width(), cache.entries[index].target.height())
    else {
        return Err(RendererError::RenderFailed);
    };
    let damage = DamageRegion::from_rect(full);
    wait_for_source_render(renderer, source_fence);
    if let Some(dmabuf) = content.dmabuf() {
        wait_for_previous_users(renderer, dmabuf);
    }
    let result = {
        let target: &mut dyn RenderTarget = &mut *cache.entries[index].target;
        renderer.render(
            target,
            RenderFrame {
                recipe,
                damage: &damage,
                preserve_contents: false,
                presentation_transform: OutputPresentationTransform::FlipY,
                sync_mode,
                blur_reference,
                clear_color: Some([0.0, 0.0, 0.0, 0.0]),
                linear_blend: None,
                supersample: None,
                supersample_damage: None,
            },
        )
    };
    let completion = match result {
        Ok(completion) => completion,
        Err(error) => {
            log::warn!("capture render into a client dma-buf failed: {error}");
            cache.entries.remove(index);
            return Err(error);
        }
    };
    let Some(fence) = completion.in_fence_fd else {
        cache.entries[index].last_fence = None;
        return Ok(None);
    };
    if let Some(dmabuf) = content.dmabuf() {
        attach_write_fence(dmabuf, &fence);
    }
    match fence.try_clone() {
        Ok(copy) => {
            cache.entries[index].last_fence = Some(Rc::new(fence));
            Ok(Some(copy))
        }
        Err(error) => {
            log::warn!("capture fence dup failed ({error}); waiting on the CPU");
            if let Err(error) = crate::sync::wait_sync_file_cpu(fence.as_fd()) {
                log::warn!("capture fence CPU wait failed: {error}");
            }
            cache.entries[index].last_fence = None;
            Ok(None)
        }
    }
}

/// Output capture: copy `rect` (in physical CRTC pixels) of the output buffer `source` into
/// `content`, scaling `source` into `crtc_size` and drawing `cursor` when given. `source_fence`
/// is the output render's fence; the copy waits for it once the client buffer is imported.
pub(crate) fn copy_output_to_dmabuf(
    renderer: &mut dyn Renderer,
    cache: &mut CaptureTargetCache,
    source: Rc<dyn Texture>,
    crtc_size: (i32, i32),
    content: &Rc<BufferContent>,
    rect: CapturePixelRect,
    cursor: Option<&CaptureCursorImage>,
    sync_mode: RenderSyncMode,
    source_fence: Option<&OwnedFd>,
) -> Result<Option<OwnedFd>, RendererError> {
    let cursor = cursor.and_then(|cursor| cursor_texture(renderer, cursor));
    let recipe = output_copy_recipe(source, crtc_size.0, crtc_size.1, rect, cursor);
    render_into(renderer, cache, content, &recipe, sync_mode, None, source_fence)
}

/// Toplevel capture: draw the toplevel's recipe, then the cursor, into `content`.
/// `blur_reference` is the output size, as on the SHM path.
pub(crate) fn render_toplevel_to_dmabuf(
    renderer: &mut dyn Renderer,
    cache: &mut CaptureTargetCache,
    content: &Rc<BufferContent>,
    mut recipe: OutputFrameRecipe,
    cursor: Option<&CaptureCursorImage>,
    sync_mode: RenderSyncMode,
    blur_reference: (i32, i32),
) -> Result<Option<OwnedFd>, RendererError> {
    if let Some((texture, place)) = cursor.and_then(|cursor| cursor_texture(renderer, cursor)) {
        let (width, height) = content.dimensions();
        recipe.elements.push(copy_element(
            texture,
            place.x,
            place.y,
            place.width,
            place.height,
            width,
            height,
            true,
        ));
    }
    render_into(renderer, cache, content, &recipe, sync_mode, Some(blur_reference), None)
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
    fn screencopy_prefers_xrgb8888() {
        let mut state = crate::test_support::state_for_tests();
        state.dmabuf_main_device_override = Some(0xe280);
        state.capture_dmabuf_override =
            Some(test_constraints(&[(DrmFourcc::Argb8888, &[0]), (DrmFourcc::Xrgb8888, &[0])]));
        assert_eq!(
            screencopy_dmabuf_format(&state, crate::state::OutputId::from(0usize)),
            Some(DrmFourcc::Xrgb8888 as u32)
        );
    }

    #[test]
    fn screencopy_falls_back_to_the_first_format() {
        let mut state = crate::test_support::state_for_tests();
        state.dmabuf_main_device_override = Some(0xe280);
        state.capture_dmabuf_override = Some(test_constraints(&[(DrmFourcc::Argb8888, &[0])]));
        assert_eq!(
            screencopy_dmabuf_format(&state, crate::state::OutputId::from(0usize)),
            Some(DrmFourcc::Argb8888 as u32)
        );
    }

    #[test]
    fn screencopy_without_constraints_offers_no_dmabuf() {
        let state = crate::test_support::state_for_tests();
        assert_eq!(screencopy_dmabuf_format(&state, crate::state::OutputId::from(0usize)), None);
    }

    #[test]
    fn screencopy_on_another_gpu_offers_no_dmabuf() {
        let mut state = crate::test_support::state_for_tests();
        state.dmabuf_main_device_override = Some(0x1234);
        state.capture_dmabuf_override =
            Some(test_constraints(&[(DrmFourcc::Argb8888, &[0]), (DrmFourcc::Xrgb8888, &[0])]));
        assert_eq!(screencopy_dmabuf_format(&state, crate::state::OutputId::from(0usize)), None);
    }

    #[test]
    fn arrays_are_native_endian() {
        assert_eq!(device_array(0x0102).0, 0x0102u64.to_ne_bytes().to_vec());
        let modifiers = modifier_array(&[1, 2]);
        assert_eq!(modifiers.0.len(), 16);
        assert_eq!(modifiers.0[..8], 1u64.to_ne_bytes());
    }

    fn pipe_pair() -> (OwnedFd, OwnedFd) {
        use std::os::fd::FromRawFd;
        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
    }

    fn dev_null_fence() -> OwnedFd {
        OwnedFd::from(std::fs::File::open("/dev/null").unwrap())
    }

    fn test_cursor() -> CaptureCursorImage {
        CaptureCursorImage {
            local_x: 0,
            local_y: 0,
            width: 1,
            height: 1,
            pixel_width: 1,
            pixel_height: 1,
            stride: 4,
            argb: vec![1, 2, 3, 255],
            mode_width: 4,
            mode_height: 2,
            scale: crate::state::FractionalScale::ONE,
            transform: 0,
        }
    }

    #[test]
    fn the_output_copy_recipe_crops_the_source_and_places_the_cursor() {
        let recipe = output_copy_recipe(
            crate::render::inert_texture(),
            640,
            480,
            CapturePixelRect { x: 10, y: 20, width: 100, height: 50 },
            Some((
                crate::render::inert_texture(),
                CapturePixelRect { x: 30, y: 25, width: 24, height: 24 },
            )),
        );
        assert_eq!(recipe.elements.len(), 2);
        let FrameElement::Texture { element: source, .. } = &recipe.elements[0] else {
            panic!("the source is a texture element");
        };
        assert_eq!((source.x, source.y, source.width, source.height), (-10, -20, 640, 480));
        assert!(!source.blend);
        assert_eq!(source.damage.extents(), RectI::new(0, 0, 100, 50));
        let FrameElement::Texture { element: cursor, .. } = &recipe.elements[1] else {
            panic!("the cursor is a texture element");
        };
        assert_eq!((cursor.x, cursor.y, cursor.width, cursor.height), (20, 5, 24, 24));
        assert!(cursor.blend);
        assert_eq!(cursor.damage.extents(), RectI::new(0, 0, 100, 50));

        let without = output_copy_recipe(
            crate::render::inert_texture(),
            640,
            480,
            CapturePixelRect { x: 0, y: 0, width: 100, height: 50 },
            None,
        );
        assert_eq!(without.elements.len(), 1);
    }

    #[test]
    fn output_copy_recipe_scales_2x_source_into_crtc_bounds() {
        let recipe = output_copy_recipe(
            crate::render::inert_texture(),
            3840,
            2160,
            CapturePixelRect { x: 100, y: 50, width: 800, height: 600 },
            Some((
                crate::render::inert_texture(),
                CapturePixelRect { x: 120, y: 70, width: 32, height: 32 },
            )),
        );
        assert_eq!(recipe.elements.len(), 2);
        let FrameElement::Texture { element: source, .. } = &recipe.elements[0] else {
            panic!("the source is a texture element");
        };
        assert_eq!((source.x, source.y, source.width, source.height), (-100, -50, 3840, 2160));
        assert_eq!(source.damage.extents(), RectI::new(0, 0, 800, 600));
        let FrameElement::Texture { element: cursor, .. } = &recipe.elements[1] else {
            panic!("the cursor is a texture element");
        };
        assert_eq!((cursor.x, cursor.y, cursor.width, cursor.height), (20, 20, 32, 32));
        assert_eq!(cursor.damage.extents(), RectI::new(0, 0, 800, 600));
    }

    #[test]
    fn a_capture_target_is_imported_once_and_dropped_with_its_buffer() {
        let mut renderer = crate::render::mock::MockRenderer::default();
        let mut cache = CaptureTargetCache::default();
        let c = content(4, 2, crate::drm::XRGB8888, 0);
        let rect = CapturePixelRect { x: 0, y: 0, width: 4, height: 2 };
        for _ in 0..2 {
            let result = copy_output_to_dmabuf(
                &mut renderer,
                &mut cache,
                crate::render::inert_texture(),
                (4, 2),
                &c,
                rect,
                None,
                RenderSyncMode::BlockingFinishFallback,
                None,
            );
            assert!(result.unwrap().is_none());
        }
        assert_eq!(renderer.output_import_count(), 1);
        assert_eq!(renderer.live_targets(), 1);
        assert_eq!(renderer.rendered_element_counts(), vec![1, 1]);
        assert!(!cache.is_empty());
        drop(c);
        cache.prune();
        assert!(cache.is_empty());
        assert_eq!(cache.len(), 0);
        assert_eq!(renderer.live_targets(), 0);
    }

    #[test]
    fn a_busy_target_outlives_its_buffer_until_the_fence_signals() {
        let mut renderer = crate::render::mock::MockRenderer::default();
        let mut cache = CaptureTargetCache::default();
        let c = content(4, 2, crate::drm::XRGB8888, 0);
        let rect = CapturePixelRect { x: 0, y: 0, width: 4, height: 2 };
        copy_output_to_dmabuf(
            &mut renderer,
            &mut cache,
            crate::render::inert_texture(),
            (4, 2),
            &c,
            rect,
            None,
            RenderSyncMode::BlockingFinishFallback,
            None,
        )
        .unwrap();
        let (read, write) = pipe_pair();
        cache.entries[0].last_fence = Some(Rc::new(read));
        drop(c);
        cache.prune();
        assert_eq!(cache.len(), 1);
        assert_eq!(unsafe { libc::write(write.as_raw_fd(), [1u8].as_ptr().cast(), 1) }, 1);
        cache.prune();
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn the_cache_keeps_at_most_sixteen_idle_targets() {
        let mut renderer = crate::render::mock::MockRenderer::default();
        let mut cache = CaptureTargetCache::default();
        let contents: Vec<_> = (0..17)
            .map(|_| content(4, 2, crate::drm::XRGB8888, 0))
            .collect();
        let rect = CapturePixelRect { x: 0, y: 0, width: 4, height: 2 };
        for c in &contents {
            copy_output_to_dmabuf(
                &mut renderer,
                &mut cache,
                crate::render::inert_texture(),
                (4, 2),
                c,
                rect,
                None,
                RenderSyncMode::BlockingFinishFallback,
                None,
            )
            .unwrap();
        }
        assert_eq!(cache.len(), CAPTURE_TARGET_CACHE_LIMIT);
        assert_eq!(renderer.live_targets(), 16);
    }

    #[test]
    fn an_explicit_fence_is_returned_and_kept() {
        let mut renderer = crate::render::mock::MockRenderer::default();
        renderer.return_explicit_fences();
        let mut cache = CaptureTargetCache::default();
        let c = content(4, 2, crate::drm::XRGB8888, 0);
        let rect = CapturePixelRect { x: 0, y: 0, width: 4, height: 2 };
        let result = copy_output_to_dmabuf(
            &mut renderer,
            &mut cache,
            crate::render::inert_texture(),
            (4, 2),
            &c,
            rect,
            None,
            RenderSyncMode::ExplicitInFence,
            None,
        );
        assert!(result.unwrap().is_some());
        assert!(cache.entries[0].last_fence.is_some());
    }

    #[test]
    fn a_failed_render_drops_the_target() {
        let mut renderer = crate::render::mock::MockRenderer::default();
        renderer.fail_render();
        let mut cache = CaptureTargetCache::default();
        let c = content(4, 2, crate::drm::XRGB8888, 0);
        let rect = CapturePixelRect { x: 0, y: 0, width: 4, height: 2 };
        let result = copy_output_to_dmabuf(
            &mut renderer,
            &mut cache,
            crate::render::inert_texture(),
            (4, 2),
            &c,
            rect,
            None,
            RenderSyncMode::BlockingFinishFallback,
            None,
        );
        assert!(matches!(result, Err(RendererError::RenderFailed)));
        assert_eq!(cache.len(), 0);
        assert_eq!(renderer.live_targets(), 0);
    }

    #[test]
    fn an_import_failure_or_a_size_mismatch_is_reported() {
        let rect = CapturePixelRect { x: 0, y: 0, width: 4, height: 2 };
        let c = content(4, 2, crate::drm::XRGB8888, 0);

        let mut renderer = crate::render::mock::MockRenderer::default();
        renderer.fail_output_import_at(0);
        let mut cache = CaptureTargetCache::default();
        let result = copy_output_to_dmabuf(
            &mut renderer,
            &mut cache,
            crate::render::inert_texture(),
            (4, 2),
            &c,
            rect,
            None,
            RenderSyncMode::BlockingFinishFallback,
            None,
        );
        assert!(matches!(result, Err(RendererError::TargetFailed)));

        let mut renderer = crate::render::mock::MockRenderer::default();
        renderer.override_target_size(8, 8);
        let mut cache = CaptureTargetCache::default();
        let result = copy_output_to_dmabuf(
            &mut renderer,
            &mut cache,
            crate::render::inert_texture(),
            (4, 2),
            &c,
            rect,
            None,
            RenderSyncMode::BlockingFinishFallback,
            None,
        );
        assert!(matches!(result, Err(RendererError::TargetFailed)));
        assert_eq!(renderer.live_targets(), 0);
    }

    #[test]
    fn a_painted_copy_uploads_and_draws_the_cursor() {
        let mut renderer = crate::render::mock::MockRenderer::default();
        let mut cache = CaptureTargetCache::default();
        let c = content(4, 2, crate::drm::XRGB8888, 0);
        let rect = CapturePixelRect { x: 0, y: 0, width: 4, height: 2 };
        let cursor = test_cursor();
        copy_output_to_dmabuf(
            &mut renderer,
            &mut cache,
            crate::render::inert_texture(),
            (4, 2),
            &c,
            rect,
            Some(&cursor),
            RenderSyncMode::BlockingFinishFallback,
            None,
        )
        .unwrap();
        assert_eq!(renderer.rendered_element_counts(), vec![2]);
        assert_eq!(renderer.shm_import_count(), 1);
    }

    #[test]
    fn a_failed_import_queues_no_wait() {
        let rect = CapturePixelRect { x: 0, y: 0, width: 4, height: 2 };
        let c = content(4, 2, crate::drm::XRGB8888, 0);
        let fence = dev_null_fence();

        let mut renderer = crate::render::mock::MockRenderer::default();
        renderer.fail_output_import_at(0);
        let mut cache = CaptureTargetCache::default();
        let result = copy_output_to_dmabuf(
            &mut renderer,
            &mut cache,
            crate::render::inert_texture(),
            (4, 2),
            &c,
            rect,
            None,
            RenderSyncMode::BlockingFinishFallback,
            Some(&fence),
        );
        assert!(matches!(result, Err(RendererError::TargetFailed)));
        assert_eq!(renderer.wait_acquire_count(), 0);

        let mut renderer = crate::render::mock::MockRenderer::default();
        let mut cache = CaptureTargetCache::default();
        copy_output_to_dmabuf(
            &mut renderer,
            &mut cache,
            crate::render::inert_texture(),
            (4, 2),
            &c,
            rect,
            None,
            RenderSyncMode::BlockingFinishFallback,
            Some(&fence),
        )
        .unwrap();
        assert_eq!(renderer.wait_acquire_count(), 1);
    }

    #[test]
    fn the_copy_waits_for_the_output_render_fence() {
        let mut renderer = crate::render::mock::MockRenderer::default();
        wait_for_source_render(&mut renderer, None);
        assert_eq!(renderer.wait_acquire_count(), 0);
        let fence = dev_null_fence();
        wait_for_source_render(&mut renderer, Some(&fence));
        assert_eq!(renderer.wait_acquire_count(), 1);
    }

    #[test]
    fn toplevel_render_appends_the_cursor() {
        let mut renderer = crate::render::mock::MockRenderer::default();
        let mut cache = CaptureTargetCache::default();
        let c = content(4, 2, crate::drm::XRGB8888, 0);
        let cursor = test_cursor();
        let result = render_toplevel_to_dmabuf(
            &mut renderer,
            &mut cache,
            &c,
            OutputFrameRecipe::default(),
            Some(&cursor),
            RenderSyncMode::BlockingFinishFallback,
            (4, 2),
        );
        assert!(result.unwrap().is_none());
        assert_eq!(renderer.rendered_element_counts(), vec![1]);

        let recipe = OutputFrameRecipe {
            elements: vec![copy_element(crate::render::inert_texture(), 0, 0, 4, 2, 4, 2, false)],
        };
        render_toplevel_to_dmabuf(
            &mut renderer,
            &mut cache,
            &c,
            recipe,
            None,
            RenderSyncMode::BlockingFinishFallback,
            (4, 2),
        )
        .unwrap();
        assert_eq!(renderer.rendered_element_counts(), vec![1, 1]);
    }

    #[test]
    fn the_client_buffer_wait_is_skipped_when_the_kernel_cannot_export() {
        let mut renderer = crate::render::mock::MockRenderer::default();
        let mut cache = CaptureTargetCache::default();
        let c = content(4, 2, crate::drm::XRGB8888, 0);
        let rect = CapturePixelRect { x: 0, y: 0, width: 4, height: 2 };
        copy_output_to_dmabuf(
            &mut renderer,
            &mut cache,
            crate::render::inert_texture(),
            (4, 2),
            &c,
            rect,
            None,
            RenderSyncMode::BlockingFinishFallback,
            None,
        )
        .unwrap();
        assert_eq!(renderer.wait_acquire_count(), 0);
    }

    #[test]
    fn capture_sync_mode_follows_the_renderer() {
        let renderer = crate::render::mock::MockRenderer::default();
        assert!(matches!(capture_sync_mode(&renderer), RenderSyncMode::BlockingFinishFallback));
    }
}
