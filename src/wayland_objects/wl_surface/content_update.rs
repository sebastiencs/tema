use {super::*, std::os::fd::OwnedFd};

/// One `wl_surface.commit` (or several merged synchronized commits), captured
/// at request time and applied when ready.
#[derive(Debug)]
pub(crate) struct ContentUpdate {
    /// `WlSurface::next_update_seq` of the first commit merged into this update.
    pub(super) first_seq: u64,
    /// Same, of the last one.
    pub(super) last_seq: u64,
    /// `WlSurface::role_epoch` when captured.
    pub(super) role_epoch: u64,
    pub(super) payload: SurfaceCommitPayload,
    pub(super) frame_callbacks: Vec<Resolved<WlCallbackId>>,
    pub(super) presentation_feedbacks: Vec<SurfacePresentationFeedback>,
    pub(super) pointer_constraints: Vec<PointerConstraintUpdate>,
    pub(super) xwayland_serial: Option<u64>,
    /// The acquire wait failed or could not be set up; apply without it.
    pub(super) acquire_forced: bool,
    /// Write fences of the attached dma-buf, taken at capture when the commit
    /// has no explicit sync. Only unsignaled ones are kept. The update waits
    /// until all of them signal.
    pub(super) implicit_fences: Vec<Rc<OwnedFd>>,
    /// Async SHM upload state for this commit.
    pub(super) shm_upload: AsyncShmUploadState,
    /// The role part of the commit, applied only while the role object of
    /// `role_epoch` is still the surface's role.
    pub(super) role: RoleUpdate,
    /// The subsurface stack and child positions at capture.
    pub(super) tree: TreeUpdate,
    /// The cached updates of synchronized children, taken at capture.
    pub(super) children: Vec<ChildUpdate>,
    /// The commit set a fifo barrier: applying it sets the surface's barrier.
    pub(super) fifo_set_barrier: bool,
    /// The commit waits while its surface holds a fifo barrier.
    pub(super) fifo_wait_barrier: bool,
    /// The commit may not apply before this time (commit timing).
    pub(super) commit_target: Option<Instant>,
    /// The surface's `wp_content_type_v1` type at capture.
    pub(super) content_type: ContentType,
    /// Test-only: the readiness check holds this update until it is released.
    #[cfg(test)]
    pub(super) test_hold: bool,
}

#[derive(Debug, Default)]
pub(super) enum AsyncShmUploadState {
    /// Not yet evaluated / scheduled for async SHM upload.
    #[default]
    Pending,
    /// No async SHM upload needed (non-SHM, cursor, empty damage, no async DRM, or fallback).
    Done,
    /// Waiting for an in-flight async SHM upload on `drm_id`.
    InFlight {
        drm_id: crate::state::DrmId,
        transfer_id: crate::render::AsyncShmTransferId,
        /// Retained buffer content for damage-only commits (`payload.buffer == None`)
        /// so the SHM backing stays alive while the upload runs.
        _retained_buffer: Option<Rc<crate::buffer_content::BufferContent>>,
        uploaded_damage: crate::render::AsyncShmDamage,
    },
    /// Async upload completed; promote `back` -> `front` on commit apply.
    ReadyToCommit { drm_id: crate::state::DrmId, uploaded_damage: crate::render::AsyncShmDamage },
    /// Client's unsealed SHM file was truncated; disconnect with `wl_shm.invalid_fd`.
    Truncated,
}

/// A synchronized child's cached update, carried by its parent's update.
#[derive(Debug)]
pub(crate) struct ChildUpdate {
    pub(super) surface: Resolved<WlSurfaceId>,
    pub(super) update: Box<ContentUpdate>,
}

/// The subsurface tree as it was pending when the commit was captured.
#[derive(Clone, Debug, Default)]
pub(crate) struct TreeUpdate {
    pub(super) stack: Vec<StackEntry>,
    /// (child surface, its `wl_subsurface` at capture, pending position).
    pub(super) positions: Vec<(Resolved<WlSurfaceId>, Resolved<WlSubsurfaceId>, (i32, i32))>,
}

#[derive(Clone, Debug)]
pub(crate) struct PointerConstraintUpdate {
    pub(super) seat: crate::seats::SeatId,
    pub(super) constraint: SurfacePointerConstraint,
    pub(super) region: Option<Option<RegionValue>>,
    pub(super) hint: Option<(f32, f32)>,
}

/// The role part of a captured commit.
#[derive(Clone, Debug, Default)]
pub(crate) enum RoleUpdate {
    #[default]
    None,
    Xdg {
        xdg_surface: Resolved<XdgSurfaceId>,
        capture: crate::wayland_objects::xdg_surface::XdgCommitCapture,
    },
    Layer {
        layer_surface: Resolved<ZwlrLayerSurfaceV1Id>,
        capture: crate::wayland_objects::zwlr_layer_surface_v1::LayerCommitCapture,
    },
}

impl ContentUpdate {
    pub(super) fn new(
        seq: u64,
        role_epoch: u64,
        payload: SurfaceCommitPayload,
        frame_callbacks: Vec<Resolved<WlCallbackId>>,
        presentation_feedbacks: Vec<SurfacePresentationFeedback>,
    ) -> Self {
        Self {
            first_seq: seq,
            last_seq: seq,
            role_epoch,
            payload,
            frame_callbacks,
            presentation_feedbacks,
            pointer_constraints: Vec::new(),
            xwayland_serial: None,
            acquire_forced: false,
            implicit_fences: Vec::new(),
            shm_upload: AsyncShmUploadState::Pending,
            role: RoleUpdate::None,
            tree: TreeUpdate::default(),
            children: Vec::new(),
            fifo_set_barrier: false,
            fifo_wait_barrier: false,
            commit_target: None,
            content_type: ContentType::None,
            #[cfg(test)]
            test_hold: false,
        }
    }

    #[cfg(test)]
    pub(super) fn test_new(
        payload: SurfaceCommitPayload,
        frame_callbacks: Vec<Resolved<WlCallbackId>>,
        presentation_feedbacks: Vec<SurfacePresentationFeedback>,
    ) -> Self {
        Self::new(1, 0, payload, frame_callbacks, presentation_feedbacks)
    }

    /// Folds a later commit of the same surface into this update. Returns the
    /// presentation feedback that the newer commit superseded.
    pub(super) fn merge(
        &mut self,
        next: ContentUpdate,
        retired: &mut Vec<RetiredBufferCandidate>,
    ) -> Vec<SurfacePresentationFeedback> {
        let payload = next.payload;
        let cached = &mut self.payload;
        if payload.buffer.is_some() {
            self.implicit_fences = next.implicit_fences;
            if let Some(old_buffer) = cached.buffer.as_ref().and_then(|b| b.as_ref()) {
                if payload.buffer.as_ref().and_then(|b| b.as_ref()) != Some(old_buffer) {
                    // Always retired, even without release callbacks, so the
                    // replaced buffer gets its wl_buffer.release.
                    retired.push(RetiredBufferCandidate {
                        buffer: old_buffer.object,
                        sync: cached.sync.clone(),
                        release_callbacks: std::mem::take(&mut cached.release_callbacks),
                    });
                }
            }
            cached.buffer = payload.buffer;
            cached.offset = payload.offset;
            cached.sync = payload.sync;
            cached.release_callbacks.extend(payload.release_callbacks);
        } else {
            cached.release_callbacks.extend(payload.release_callbacks);
        }
        cached.buffer_transform = payload.buffer_transform;
        cached.buffer_scale = payload.buffer_scale;
        cached.viewport = payload.viewport;
        cached.presentation_hint = payload.presentation_hint;
        cached.alpha_multiplier = payload.alpha_multiplier;
        cached.blur_region = payload.blur_region.clone();
        if payload.color.is_some() {
            cached.color = payload.color;
        }
        cached.representation.merge(payload.representation);
        cached.damage_surface.extend(payload.damage_surface);
        cached.damage_buffer.extend(payload.damage_buffer);
        cached.input_region = payload.input_region;
        cached.opaque_region = payload.opaque_region;
        cached.wire_inputs = payload.wire_inputs;

        self.frame_callbacks.extend(next.frame_callbacks);
        self.last_seq = next.last_seq;
        self.role_epoch = next.role_epoch;
        if next.xwayland_serial.is_some() {
            self.xwayland_serial = next.xwayland_serial;
        }
        for next_constraint in next.pointer_constraints {
            match self.pointer_constraints.iter_mut().find(|current| {
                current.seat == next_constraint.seat
                    && current.constraint == next_constraint.constraint
            }) {
                Some(current) => {
                    current.region = next_constraint.region.or(current.region.take());
                    current.hint = next_constraint.hint.or(current.hint);
                }
                None => {
                    self.pointer_constraints
                        .retain(|current| current.seat != next_constraint.seat);
                    self.pointer_constraints.push(next_constraint);
                }
            }
        }
        self.acquire_forced |= next.acquire_forced;
        self.shm_upload = AsyncShmUploadState::Pending;
        self.fifo_set_barrier |= next.fifo_set_barrier;
        self.fifo_wait_barrier |= next.fifo_wait_barrier;
        self.commit_target = self.commit_target.max(next.commit_target);
        self.content_type = next.content_type;
        #[cfg(test)]
        {
            self.test_hold |= next.test_hold;
        }
        self.role = next.role;
        self.tree = next.tree;
        let mut discarded =
            std::mem::replace(&mut self.presentation_feedbacks, next.presentation_feedbacks);
        for child in next.children {
            match self
                .children
                .iter_mut()
                .find(|carried| carried.surface == child.surface)
            {
                Some(carried) => discarded.extend(carried.update.merge(*child.update, retired)),
                None => self.children.push(child),
            }
        }
        discarded
    }
}

/// Cancel any in-flight async SHM uploads on `update` and its carried children.
pub(super) fn cancel_async_shm_uploads(
    state: &mut State,
    dispatcher: &mut crate::runner::Dispatcher,
    update: &mut ContentUpdate,
) {
    if let AsyncShmUploadState::InFlight { drm_id, transfer_id, .. } =
        std::mem::replace(&mut update.shm_upload, AsyncShmUploadState::Done)
    {
        crate::async_shm::cancel_upload_on_state(state, dispatcher, drm_id, transfer_id);
    }
    for child in &mut update.children {
        cancel_async_shm_uploads(state, dispatcher, &mut child.update);
    }
}

/// Drops an update that will never be applied: marks its surface (`owner`)
/// applied up to `last_seq`, releases its buffer, completes its release
/// callbacks, discards its presentation feedback, completes its frame callbacks.
/// `owner_seq` is the owner's `applied_update_seq`, updated in place (the owner
/// is usually grabbed by the caller).
pub(super) fn discard_update(
    client: &mut Client,
    state: &mut State,
    dispatcher: &mut ClientDispatcher,
    owner_seq: &mut u64,
    mut update: ContentUpdate,
) {
    cancel_async_shm_uploads(state, &mut *dispatcher, &mut update);
    *owner_seq = (*owner_seq).max(update.last_seq);
    if let Some(Some(buffer)) = update.payload.buffer {
        crate::sync::resolve_unused_candidate_immediately(
            state,
            dispatcher,
            RetiredBufferCandidate {
                buffer: buffer.object,
                sync: update.payload.sync,
                release_callbacks: update.payload.release_callbacks,
            },
        );
    }
    WlSurface::discard_feedbacks(client, state, dispatcher, update.presentation_feedbacks);
    WlSurface::complete_frame_callbacks(client, state, dispatcher, update.frame_callbacks);
    for child in update.children {
        let mut seq = child
            .surface
            .try_ref(state)
            .map_or(0, |s| s.applied_update_seq);
        discard_update(client, state, dispatcher, &mut seq, *child.update);
        if let Some(owner) = child.surface.try_ref_mut(state) {
            owner.applied_update_seq = owner.applied_update_seq.max(seq);
        }
    }
}

/// The unsignaled write fences of the dma-buf `payload` attaches, when the
/// commit has no explicit sync. Empty for SHM buffers, for commits without a
/// buffer, for a rejected import, and when the kernel cannot export fences.
pub(super) fn implicit_fences(payload: &SurfaceCommitPayload) -> Vec<Rc<OwnedFd>> {
    if !payload.sync.acquire.is_none() {
        return Vec::new();
    }
    let Some(Some(buffer)) = payload.buffer.as_ref() else {
        return Vec::new();
    };
    if buffer.content.import_rejected() {
        return Vec::new();
    }
    let Some(dmabuf) = buffer.content.dmabuf() else {
        return Vec::new();
    };
    let mut fences = Vec::new();
    for plane in dmabuf.planes.iter() {
        match crate::dmabuf::export_sync_file(&plane.fd, crate::dmabuf::DMA_BUF_SYNC_READ) {
            Ok(fence) => {
                let fence = Rc::new(fence);
                if !crate::sync::AcquireSync::SyncFile(Rc::clone(&fence)).is_ready_now() {
                    fences.push(fence);
                }
            }
            Err(error) if crate::dmabuf::sync_file_export_unsupported(&error) => {
                static WARNED: std::sync::atomic::AtomicBool =
                    std::sync::atomic::AtomicBool::new(false);
                if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    log::warn!(
                        "dma-buf fence export unsupported ({error}); commits without explicit sync apply without waiting"
                    );
                }
                return Vec::new();
            }
            Err(error) => {
                // Warn once; later failures would repeat at frame rate.
                static WARNED_FAILURE: std::sync::atomic::AtomicBool =
                    std::sync::atomic::AtomicBool::new(false);
                if !WARNED_FAILURE.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    log::warn!("dma-buf fence export failed: {error}; applying without waiting");
                } else {
                    log::debug!("dma-buf fence export failed: {error}; applying without waiting");
                }
                return Vec::new();
            }
        }
    }
    fences
}
