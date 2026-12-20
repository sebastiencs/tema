use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{
        zwp_locked_pointer_v1, WlPointerId, WlRegionId, WlSurfaceId, ZwpLockedPointerV1Id,
    },
    region::RegionValue,
    state::State,
    wayland_objects::{
        pointer_constraint::{ConstraintLifetime, PointerConstraintCore, SurfacePointerConstraint},
        wl_display::WlDisplay,
    },
};

#[derive(Debug)]
pub struct ZwpLockedPointerV1 {
    id: ZwpLockedPointerV1Id,
    core: PointerConstraintCore,
}

impl ZwpLockedPointerV1 {
    pub(crate) fn new(
        id: ZwpLockedPointerV1Id,
        surface: Resolved<WlSurfaceId>,
        pointer: Resolved<WlPointerId>,
        lifetime: ConstraintLifetime,
        region: Option<RegionValue>,
    ) -> Self {
        Self {
            id,
            core: PointerConstraintCore::new(surface, pointer, lifetime, region),
        }
    }

    /// Key this constraint under `seat` (the seat of its pointer at creation).
    pub(crate) fn with_seat(mut self, seat: crate::seats::SeatId) -> Self {
        self.core = self.core.with_seat(seat);
        self
    }

    pub(crate) fn core_mut(&mut self) -> &mut PointerConstraintCore {
        &mut self.core
    }

    pub(crate) fn surface(&self) -> Resolved<WlSurfaceId> {
        self.core.surface
    }

    pub(crate) fn pointer(&self) -> Resolved<WlPointerId> {
        self.core.pointer
    }

    pub(crate) fn region(&self) -> Option<&RegionValue> {
        self.core.region.as_ref()
    }

    pub(crate) fn committed_hint(&self) -> Option<(f32, f32)> {
        self.core.committed_hint
    }

    pub(crate) fn lifetime(&self) -> ConstraintLifetime {
        self.core.lifetime
    }

    pub(crate) fn status(&self) -> crate::wayland_objects::pointer_constraint::ConstraintStatus {
        self.core.status
    }

    pub(crate) fn set_status(
        &mut self,
        status: crate::wayland_objects::pointer_constraint::ConstraintStatus,
    ) {
        self.core.set_status(status);
    }

    pub(crate) fn send_locked(&self, dispatcher: &mut ClientDispatcher) {
        self.send_event(zwp_locked_pointer_v1::Event::Locked, dispatcher);
    }

    pub(crate) fn send_unlocked(&self, dispatcher: &mut ClientDispatcher) {
        self.send_event(zwp_locked_pointer_v1::Event::Unlocked, dispatcher);
    }

    fn snapshot_region(
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        region: WlRegionId,
    ) -> Result<Option<RegionValue>, crate::object::AbortRequest> {
        let Some(region) = region.to_opt() else {
            return Ok(None);
        };
        let region = client.resolve_or_disconnect::<WlRegionId>(region, state, dispatcher)?;
        let snapshot = region.rref(state).snapshot();
        Ok(Some(dispatcher.wire_scale().region_to_logical_outward(snapshot)))
    }
}

/// A wire-scaled client's hint is in X pixels. Divide it into logical units.
/// Scale 1 keeps the bits the client sent.
fn logical_fixed(scale: crate::wire_scale::WireScale, value: f32) -> f32 {
    if scale.is_one() {
        value
    } else {
        scale.to_logical_f64(f64::from(value)) as f32
    }
}

impl WaylandObject for ZwpLockedPointerV1 {
    fn wayland_id(&self) -> crate::protocol_generated::WaylandId {
        self.id.into()
    }

    fn on(
        this: Resolved<Self::Id>,
        client: &mut Client,
        state: &mut State,
        req: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        use zwp_locked_pointer_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                // The client destroyed the lock. Release the freeze and warp to a valid
                // hint, but do not send `unlocked`: the object is going away.
                crate::input::pointer_lock::release_pointer_lock(
                    this,
                    state,
                    dispatcher,
                    crate::input::pointer_lock::PointerLockRelease {
                        send_unlocked: false,
                        apply_lifetime: false,
                        warp: true,
                    },
                );
                let surface = this.rref(state).core.surface;
                if let Some(mut surface) = surface.try_ref_mut(state) {
                    surface.clear_pointer_constraint(SurfacePointerConstraint::Lock(this));
                }
                client.delete_id(
                    &WlDisplay::default(),
                    state,
                    dispatcher,
                    this.wayland_id().into(),
                );
            }
            SetCursorPositionHint { surface_x, surface_y } => {
                let (status, seat, surface) = {
                    let lock = this.rref(state);
                    (lock.core.status, lock.core.seat, lock.core.surface)
                };
                if status == crate::wayland_objects::pointer_constraint::ConstraintStatus::Terminal
                {
                    return Ok(());
                }
                let scale = dispatcher.wire_scale();
                let hint = (logical_fixed(scale, surface_x), logical_fixed(scale, surface_y));
                if let Some(mut surface) = surface.try_ref_mut(state) {
                    surface.set_pending_pointer_constraint_hint(seat, hint);
                }
            }
            SetRegion { region } => {
                let (status, seat, surface) = {
                    let lock = this.rref(state);
                    (lock.core.status, lock.core.seat, lock.core.surface)
                };
                if status == crate::wayland_objects::pointer_constraint::ConstraintStatus::Terminal
                {
                    return Ok(());
                }
                let region = Self::snapshot_region(client, state, dispatcher, region)?;
                if let Some(mut surface) = surface.try_ref_mut(state) {
                    surface.set_pending_pointer_constraint_region(seat, region);
                }
            }
        }
        Ok(())
    }

    fn on_client_disconnect(
        this: Resolved<Self::Id>,
        _client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        crate::input::pointer_lock::release_pointer_lock(
            this,
            state,
            dispatcher,
            crate::input::pointer_lock::PointerLockRelease {
                send_unlocked: false,
                apply_lifetime: false,
                warp: false,
            },
        );
        let surface = this.rref(state).core.surface;
        if let Some(mut surface) = surface.try_ref_mut(state) {
            surface.clear_pointer_constraint(SurfacePointerConstraint::Lock(this));
        }
        this.ref_mut(state).core.mark_terminal();
    }
}

crate::object::impl_object_for_wayland!(ZwpLockedPointerV1);
