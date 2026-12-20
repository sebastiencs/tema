use crate::{
    clients::{Client, ClientDispatcher, RawRequest, Resolved},
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{wl_display, wl_region, WaylandId, WlRegionId},
    region::{RectI, RegionSpec, RegionValue},
    state::State,
};

#[derive(Debug)]
pub struct WlRegion {
    id: WlRegionId,
    spec: RegionSpec,
}

impl WlRegion {
    pub fn new(id: WlRegionId) -> Self {
        Self { id, spec: RegionSpec::default() }
    }

    pub fn snapshot(&self) -> RegionValue {
        RegionValue::from_spec(self.spec.clone())
    }

    fn delete_self(
        id: Resolved<WlRegionId>,
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        use crate::wayland_objects::wl_display::WlDisplay;
        client.delete_id(&WlDisplay::default(), state, dispatcher, id.wayland_id().into());
    }

    fn reject_negative_extents(id: Resolved<WlRegionId>, dispatcher: &mut ClientDispatcher) {
        dispatcher.send_wl_display_error(
            id.wayland_id().into(),
            wl_display::Error::InvalidMethod as u32,
            "wl_region rectangles must have non-negative width and height",
        );
    }
}

impl WaylandObject for WlRegion {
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
        use wl_region::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Destroy => Self::delete_self(this, client, state, dispatcher),
            Add { x, y, width, height } => {
                let Some(rect) = RectI::new(x, y, width, height) else {
                    Self::reject_negative_extents(this, dispatcher);
                    return Ok(());
                };
                this.ref_mut(state).spec.add_rect(rect);
            }
            Subtract { x, y, width, height } => {
                let Some(rect) = RectI::new(x, y, width, height) else {
                    Self::reject_negative_extents(this, dispatcher);
                    return Ok(());
                };
                this.ref_mut(state).spec.subtract_rect(rect);
            }
        }
        Ok(())
    }
}

crate::object::impl_object_for_wayland!(WlRegion);

#[cfg(test)]
mod tests {
    use {
        super::WlRegion,
        crate::{
            protocol_generated::WlRegionId,
            region::{RectI, RegionValue},
        },
    };

    #[test]
    fn snapshot_has_copy_semantics() {
        let mut region = WlRegion::new(WlRegionId::from(1));
        region.spec.add_rect(RectI::new(0, 0, 20, 20).unwrap());
        let snapshot = region.snapshot();

        region.spec.subtract_rect(RectI::new(0, 0, 20, 20).unwrap());

        assert!(snapshot.contains(5, 5));
        assert!(!region.snapshot().contains(5, 5));
    }

    #[test]
    fn empty_region_snapshot_stays_empty() {
        let region = WlRegion::new(WlRegionId::from(2));
        assert_eq!(region.snapshot(), RegionValue::empty());
    }
}
