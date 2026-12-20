use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{
        zwp_confined_pointer_v1, WaylandId, WlPointerId, WlRegionId, WlSurfaceId,
        ZwpConfinedPointerV1Id,
    },
    region::RegionValue,
    state::State,
    wayland_objects::{
        pointer_constraint::{
            ConstraintLifetime, ConstraintStatus, PointerConstraintCore, SurfacePointerConstraint,
        },
        wl_display::WlDisplay,
    },
};

#[derive(Debug)]
pub struct ZwpConfinedPointerV1 {
    id: ZwpConfinedPointerV1Id,
    core: PointerConstraintCore,
}

impl ZwpConfinedPointerV1 {
    pub(crate) fn new(
        id: ZwpConfinedPointerV1Id,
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

    pub(crate) fn lifetime(&self) -> ConstraintLifetime {
        self.core.lifetime
    }

    pub(crate) fn status(&self) -> ConstraintStatus {
        self.core.status
    }

    pub(crate) fn set_status(&mut self, status: ConstraintStatus) {
        self.core.set_status(status);
    }

    pub(crate) fn send_confined(&self, dispatcher: &mut ClientDispatcher) {
        self.send_event(zwp_confined_pointer_v1::Event::Confined, dispatcher);
    }

    pub(crate) fn send_unconfined(&self, dispatcher: &mut ClientDispatcher) {
        self.send_event(zwp_confined_pointer_v1::Event::Unconfined, dispatcher);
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
        let region = client.resolve_or_disconnect(region, state, dispatcher)?;
        let snapshot = region.rref(state).snapshot();
        Ok(Some(dispatcher.wire_scale().region_to_logical_outward(snapshot)))
    }
}

impl WaylandObject for ZwpConfinedPointerV1 {
    fn wayland_id(&self) -> WaylandId {
        self.id.into()
    }

    fn on(
        this: Resolved<Self::Id>,
        client: &mut Client,
        state: &mut State,
        req: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        use zwp_confined_pointer_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                crate::input::pointer_confine::release_pointer_confine(
                    this, state, dispatcher, false,
                );
                let surface = this.rref(state).core.surface;
                if let Some(mut surface) = surface.try_ref_mut(state) {
                    surface.clear_pointer_constraint(SurfacePointerConstraint::Confine(this));
                }
                client.delete_id(
                    &WlDisplay::default(),
                    state,
                    dispatcher,
                    this.wayland_id().into(),
                );
            }
            SetRegion { region } => {
                let (status, seat, surface) = {
                    let confine = this.rref(state);
                    (confine.core.status, confine.core.seat, confine.core.surface)
                };
                if status == ConstraintStatus::Terminal {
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
        crate::input::pointer_confine::release_pointer_confine(this, state, dispatcher, false);
        let surface = this.rref(state).core.surface;
        if let Some(mut surface) = surface.try_ref_mut(state) {
            surface.clear_pointer_constraint(SurfacePointerConstraint::Confine(this));
        }
        this.ref_mut(state).core.mark_terminal();
    }
}

crate::object::impl_object_for_wayland!(ZwpConfinedPointerV1);
