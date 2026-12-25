//! The per-surface queue of captured commits. A captured update is applied at
//! once when it is ready and no earlier update of its surface waits; otherwise
//! it waits in the surface's queue, behind the updates before it.

use std::collections::{BTreeMap, BTreeSet};

use super::*;

/// Updates a client may have waiting across all of its surfaces (jay's limit).
/// The next one gets `wl_display.error(no_memory)` on its surface and the
/// client is disconnected.
pub(crate) const MAX_QUEUED_UPDATES_PER_CLIENT: usize = 256;

/// Which surfaces of each client have queued updates, and how many updates
/// each client has queued in total.
#[derive(Debug, Default)]
pub(crate) struct CommitQueues {
    surfaces: BTreeMap<ClientId, BTreeSet<Resolved<WlSurfaceId>>>,
    depth: BTreeMap<ClientId, usize>,
}

impl CommitQueues {
    pub(crate) fn depth(&self, client: ClientId) -> usize {
        self.depth.get(&client).copied().unwrap_or(0)
    }

    pub(crate) fn has_queued(&self, client: ClientId) -> bool {
        self.depth(client) > 0
    }

    pub(crate) fn queued_surfaces(&self, client: ClientId) -> Vec<Resolved<WlSurfaceId>> {
        self.surfaces
            .get(&client)
            .map(|surfaces| surfaces.iter().copied().collect())
            .unwrap_or_default()
    }

    pub(crate) fn note_enqueued(&mut self, surface: Resolved<WlSurfaceId>) {
        let client = surface.client_id();
        *self.depth.entry(client).or_insert(0) += 1;
        self.surfaces.entry(client).or_default().insert(surface);
    }

    /// One update of `surface` left its queue. `now_empty` when it was the last.
    pub(crate) fn note_dequeued(&mut self, surface: Resolved<WlSurfaceId>, now_empty: bool) {
        self.reduce_depth(surface.client_id(), 1);
        if now_empty {
            self.remove_surface(surface);
        }
    }

    /// `surface` has no queued updates left; `count` of them were dropped.
    pub(crate) fn forget_surface(&mut self, surface: Resolved<WlSurfaceId>, count: usize) {
        self.reduce_depth(surface.client_id(), count);
        self.remove_surface(surface);
    }

    pub(crate) fn remove_client(&mut self, client: ClientId) {
        self.surfaces.remove(&client);
        self.depth.remove(&client);
    }

    fn reduce_depth(&mut self, client: ClientId, count: usize) {
        let remaining = self.depth.get_mut(&client).map(|depth| {
            *depth = depth.saturating_sub(count);
            *depth
        });
        if remaining == Some(0) {
            self.depth.remove(&client);
        }
    }

    fn remove_surface(&mut self, surface: Resolved<WlSurfaceId>) {
        let client = surface.client_id();
        if let Some(surfaces) = self.surfaces.get_mut(&client) {
            surfaces.remove(&surface);
        }
        if self.surfaces.get(&client).is_some_and(BTreeSet::is_empty) {
            self.surfaces.remove(&client);
        }
    }
}

/// Inputs only the top-level update needs (fifo / commit timing).
#[derive(Clone, Copy, Debug)]
pub(super) struct TopLevel {
    pub(super) active_output: Option<OutputId>,
    pub(super) now: std::time::Instant,
    pub(super) output_count: usize,
}

#[derive(Debug)]
pub(super) enum Readiness {
    Ready,
    WaitSequence,
    WaitAcquire {
        acquire: crate::sync::AcquireSync,
    },
    /// Waiting for an async SHM upload to complete.
    WaitShmUpload,
    /// Client's unsealed SHM file was truncated; disconnect with `wl_shm.invalid_fd`.
    ShmTruncated {
        surface: Resolved<WlSurfaceId>,
    },
    /// The surface holds a fifo barrier that the update waits for.
    WaitFifo,
    /// The update's target time is later than the time it could apply at.
    WaitTime {
        at: std::time::Instant,
    },
    #[cfg(test)]
    WaitTestHold,
}

/// Whether `update` of `surface` may be applied now. `applied_seq` is the
/// surface's `applied_update_seq`; `forced` skips the waits that can be skipped.
/// Reads the children carried by `update` via short ID-first borrows.
pub(super) fn readiness(
    state: &State,
    surface: Resolved<WlSurfaceId>,
    applied_seq: u64,
    update: &ContentUpdate,
    forced: bool,
    top: Option<TopLevel>,
) -> Readiness {
    if applied_seq.saturating_add(1) < update.first_seq {
        return Readiness::WaitSequence;
    }
    let forced = forced || update.acquire_forced;
    if !forced
        && !update.payload.sync.acquire.is_none()
        && !update.payload.sync.acquire.is_ready_now()
    {
        return Readiness::WaitAcquire { acquire: update.payload.sync.acquire.clone() };
    }
    if !forced {
        for fence in &update.implicit_fences {
            let acquire = crate::sync::AcquireSync::SyncFile(std::rc::Rc::clone(fence));
            if !acquire.is_ready_now() {
                return Readiness::WaitAcquire { acquire };
            }
        }
    }
    match &update.shm_upload {
        content_update::AsyncShmUploadState::Truncated => {
            return Readiness::ShmTruncated { surface };
        }
        content_update::AsyncShmUploadState::InFlight { .. } => {
            return Readiness::WaitShmUpload;
        }
        content_update::AsyncShmUploadState::Pending
        | content_update::AsyncShmUploadState::Done
        | content_update::AsyncShmUploadState::ReadyToCommit { .. } => {}
    }
    #[cfg(test)]
    {
        if update.test_hold {
            return Readiness::WaitTestHold;
        }
    }
    if top.is_some() && update.fifo_wait_barrier && state.commit_gate.has_barrier(surface) {
        return Readiness::WaitFifo;
    }
    for child in &update.children {
        if !child.surface.exists(state) {
            continue; // destroyed: discarded at apply
        }
        let Some(c) = child.surface.try_ref(state) else {
            continue;
        };
        if child.update.last_seq <= c.dropped_through_seq {
            continue; // the child was dropped after capture: discarded at apply
        }
        match readiness(state, child.surface, c.applied_update_seq, &child.update, forced, None) {
            Readiness::Ready => {}
            other => return other,
        }
    }
    if let Some(t) = top {
        if let Some(target) = max_target(update) {
            let at = crate::commit_gate::ready_at_with_now(
                state,
                t.active_output,
                t.output_count,
                target,
                t.now,
            );
            if at > t.now {
                return Readiness::WaitTime { at };
            }
        }
    }
    Readiness::Ready
}

/// The latest target time of `update` and of every carried child.
fn max_target(update: &ContentUpdate) -> Option<std::time::Instant> {
    update
        .children
        .iter()
        .fold(update.commit_target, |latest, child| latest.max(max_target(&child.update)))
}

fn top_level(surface: &WlSurface, now: std::time::Instant) -> TopLevel {
    TopLevel {
        active_output: surface.active_output_id(),
        now,
        output_count: surface.output_membership_ids().len(),
    }
}

fn prepare_async_shm(
    surface: Resolved<WlSurfaceId>,
    state: &mut State,
    dispatcher: &mut crate::runner::Dispatcher,
    update: &mut ContentUpdate,
) {
    let Some((applied_seq, active_output)) = surface
        .try_ref(state)
        .map(|s| (s.applied_update_seq, s.active_output_id()))
    else {
        update.shm_upload = content_update::AsyncShmUploadState::Done;
        return;
    };
    if applied_seq.saturating_add(1) < update.first_seq {
        return;
    }
    match &mut update.shm_upload {
        content_update::AsyncShmUploadState::Pending => {
            if let Some(drm_id) = crate::async_shm::target_drm_for_surface(state, active_output) {
                let prospective = surface.rref(state).prospective_shm_upload(
                    &update.payload,
                    crate::async_shm::drm_cpu_tag(drm_id),
                    &state.udmabuf,
                );
                if let Some(prospective) = prospective {
                    let uploaded_damage = prospective.request.damage.clone();
                    match crate::async_shm::begin_upload_on_state(
                        state,
                        dispatcher,
                        drm_id,
                        surface.client_id(),
                        prospective.request,
                    ) {
                        Ok(None) => {
                            update.shm_upload =
                                content_update::AsyncShmUploadState::ReadyToCommit {
                                    drm_id,
                                    uploaded_damage,
                                };
                        }
                        Ok(Some(transfer_id)) => {
                            update.shm_upload = content_update::AsyncShmUploadState::InFlight {
                                drm_id,
                                transfer_id,
                                _retained_buffer: prospective.retained_buffer,
                                uploaded_damage,
                            };
                        }
                        Err(crate::render::AsyncShmError::Truncated) => {
                            update.shm_upload = content_update::AsyncShmUploadState::Truncated;
                        }
                        Err(
                            crate::render::AsyncShmError::DeviceLost
                            | crate::render::AsyncShmError::UploadFailed,
                        ) => {
                            update.shm_upload = content_update::AsyncShmUploadState::Done;
                        }
                    }
                } else {
                    update.shm_upload = content_update::AsyncShmUploadState::Done;
                }
            } else {
                update.shm_upload = content_update::AsyncShmUploadState::Done;
            }
        }
        content_update::AsyncShmUploadState::InFlight {
            drm_id,
            transfer_id,
            uploaded_damage,
            ..
        } => {
            if let Some(finished) = state.async_shm.take_finished(*transfer_id) {
                let drm_id = *drm_id;
                let uploaded_damage = uploaded_damage.clone();
                update.shm_upload = match finished.outcome {
                    crate::async_shm::AsyncShmOutcome::Ready => {
                        content_update::AsyncShmUploadState::ReadyToCommit {
                            drm_id,
                            uploaded_damage,
                        }
                    }
                    crate::async_shm::AsyncShmOutcome::Failed(
                        crate::render::AsyncShmError::Truncated,
                    ) => content_update::AsyncShmUploadState::Truncated,
                    crate::async_shm::AsyncShmOutcome::Cancelled
                    | crate::async_shm::AsyncShmOutcome::Failed(_) => {
                        content_update::AsyncShmUploadState::Done
                    }
                };
            }
        }
        content_update::AsyncShmUploadState::Done
        | content_update::AsyncShmUploadState::ReadyToCommit { .. }
        | content_update::AsyncShmUploadState::Truncated => {}
    }
    for child in &mut update.children {
        if child
            .surface
            .try_ref(state)
            .is_some_and(|c| child.update.last_seq > c.dropped_through_seq)
        {
            prepare_async_shm(child.surface, state, dispatcher, &mut child.update);
        }
    }
}

fn disconnect_truncated_shm(
    surface: Resolved<WlSurfaceId>,
    err_surface: Resolved<WlSurfaceId>,
    client: &mut Client,
    state: &mut State,
    dispatcher: &mut ClientDispatcher,
    update: ContentUpdate,
) {
    let mut seq = surface.rref(state).applied_update_seq;
    content_update::discard_update(client, state, dispatcher, &mut seq, update);
    if let Some(s) = surface.try_ref_mut(state) {
        s.applied_update_seq = s.applied_update_seq.max(seq);
    }
    client.protocol_violation_disconnect(
        dispatcher,
        err_surface.wayland_id().into(),
        crate::protocol_generated::wl_shm::Error::InvalidFd as u32,
        "error accessing SHM pool",
    );
}

/// Applies `update` of `surface` now when it is ready and nothing of the
/// surface waits; otherwise queues it behind the surface's earlier updates.
pub(super) fn submit(
    surface: Resolved<WlSurfaceId>,
    client: &mut Client,
    state: &mut State,
    dispatcher: &mut ClientDispatcher,
    mut update: ContentUpdate,
    tail: &mut CommitTail,
) {
    let Some(queue_empty) = surface.try_ref(state).map(|s| s.queue.is_empty()) else {
        return;
    };
    if queue_empty {
        prepare_async_shm(surface, state, &mut *dispatcher, &mut update);
        let Some(next) = surface.try_ref(state).map(|this| {
            let top = top_level(this, state.commit_gate.now());
            readiness(state, surface, this.applied_update_seq, &update, false, Some(top))
        }) else {
            return;
        };
        match next {
            Readiness::ShmTruncated { surface: err_surface } => {
                disconnect_truncated_shm(surface, err_surface, client, state, dispatcher, update);
                return;
            }
            Readiness::Ready => {
                surface.apply_update(client, state, dispatcher, update, tail);
                if state.commit_queues.has_queued(client.client_id()) {
                    flush_client_into(client, state, dispatcher, tail);
                }
                return;
            }
            _ => {}
        }
    }
    if state.commit_queues.depth(client.client_id()) >= MAX_QUEUED_UPDATES_PER_CLIENT {
        let mut seq = surface.rref(state).applied_update_seq;
        content_update::discard_update(client, state, dispatcher, &mut seq, update);
        if let Some(s) = surface.try_ref_mut(state) {
            s.applied_update_seq = s.applied_update_seq.max(seq);
        }
        client.protocol_violation_disconnect(
            dispatcher,
            surface.wayland_id().into(),
            wl_display::Error::NoMemory as u32,
            "too many wl_surface commits waiting",
        );
        return;
    }
    surface.ref_mut(state).queue.push_back(update);
    state.commit_queues.note_enqueued(surface);
    flush_client_into(client, state, dispatcher, tail);
}

/// Applies every queued update of `client` that is now ready, in order per
/// surface, until no more can be applied.
///
/// Callers release any mutable `WlSurface` borrow before calling this: it reads
/// every queued surface and the children their updates carry, and applies
/// ready updates ID-first. `submit` calls `flush_client_into` only after
/// releasing its borrow on `surface`, and client actions call `flush_client`
/// at the top of the event loop.
pub(crate) fn flush_client(
    client: &mut Client,
    state: &mut State,
    dispatcher: &mut ClientDispatcher,
) {
    let mut tail = CommitTail::default();
    flush_client_into(client, state, dispatcher, &mut tail);
    tail.drain(state, dispatcher);
}

fn flush_client_into(
    client: &mut Client,
    state: &mut State,
    dispatcher: &mut ClientDispatcher,
    tail: &mut CommitTail,
) {
    loop {
        let mut progressed = false;
        for surface in state.commit_queues.queued_surfaces(client.client_id()) {
            while try_apply_head(client, state, dispatcher, surface, tail) {
                progressed = true;
            }
        }
        if !progressed {
            break;
        }
    }
}

/// Applies the head of `surface`'s queue when it is ready. Returns whether it
/// applied one.
fn try_apply_head(
    client: &mut Client,
    state: &mut State,
    dispatcher: &mut ClientDispatcher,
    surface: Resolved<WlSurfaceId>,
    tail: &mut CommitTail,
) -> bool {
    if !surface.exists(state) {
        state.commit_queues.forget_surface(surface, 0);
        return false;
    }
    let Some(mut head) = surface
        .try_ref_mut(state)
        .and_then(|wl| wl.queue.pop_front())
    else {
        state.commit_queues.forget_surface(surface, 0);
        return false;
    };
    prepare_async_shm(surface, state, &mut *dispatcher, &mut head);
    surface.ref_mut(state).queue.push_front(head);
    let next = {
        let wl = surface.rref(state);
        let head = wl.queue.front().unwrap();
        let top = top_level(wl, state.commit_gate.now());
        readiness(state, surface, wl.applied_update_seq, head, false, Some(top))
    };
    match next {
        Readiness::Ready => {
            let (update, now_empty, waiter) = {
                let this = surface.ref_mut(state);
                let update = this.queue.pop_front().unwrap();
                let now_empty = this.queue.is_empty();
                let waiter = this.acquire_waiter.take();
                (update, now_empty, waiter)
            };
            if let Some(waiter) = waiter {
                dispatcher.stop_model(waiter);
            }
            state.commit_queues.note_dequeued(surface, now_empty);
            surface.apply_update(client, state, dispatcher, update, tail);
            true
        }
        Readiness::WaitTime { at } => {
            crate::commit_gate::wait_until(state, dispatcher, surface, at);
            false
        }
        Readiness::WaitAcquire { acquire } => {
            let this = surface.ref_mut(state);
            if this.acquire_waiter.is_none() {
                #[cfg(test)]
                let forced_error = this.test_force_waiter_error;
                #[cfg(not(test))]
                let forced_error = false;
                let prepared = if forced_error {
                    Err(std::io::Error::other("test"))
                } else {
                    acquire.prepare_waiter_fd()
                };
                match prepared {
                    Ok(Some(fd)) => {
                        let waiter_id = crate::sync::fresh_waiter_id();
                        this.acquire_waiter = Some(waiter_id);
                        dispatcher.start_model(
                            waiter_id,
                            crate::sync::AcquireReadyWaiter::new(waiter_id, surface, fd),
                        );
                    }
                    // `AcquireSync::None` never makes an update wait.
                    Ok(None) => {}
                    Err(error) => {
                        log::warn!(
                            "surface {surface:?}: cannot wait for its acquire point ({error}); applying without it"
                        );
                        this.queue.front_mut().unwrap().acquire_forced = true;
                        return true;
                    }
                }
            }
            false
        }
        Readiness::ShmTruncated { surface: err_surface } => {
            let (update, now_empty, waiter) = {
                let this = surface.ref_mut(state);
                let update = this.queue.pop_front().unwrap();
                let now_empty = this.queue.is_empty();
                let waiter = this.acquire_waiter.take();
                (update, now_empty, waiter)
            };
            if let Some(waiter) = waiter {
                dispatcher.stop_model(waiter);
            }
            state.commit_queues.note_dequeued(surface, now_empty);
            disconnect_truncated_shm(surface, err_surface, client, state, dispatcher, update);
            false
        }
        Readiness::WaitShmUpload => false,
        _ => false,
    }
}
