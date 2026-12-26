//! `wp_drm_lease_connector_v1` object representing a leaseable DRM connector.

use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    kms::ConnectorId,
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{
        wp_drm_lease_connector_v1, WaylandId, WpDrmLeaseConnectorV1Id, WpDrmLeaseDeviceV1Id,
    },
    state::{DrmId, State},
    wayland_objects::wl_display::WlDisplay,
};

#[derive(Debug)]
pub struct WpDrmLeaseConnectorV1 {
    id: WpDrmLeaseConnectorV1Id,
    device_id: Resolved<WpDrmLeaseDeviceV1Id>,
    drm_id: DrmId,
    connector_id: ConnectorId,
    withdrawn: bool,
}

impl WpDrmLeaseConnectorV1 {
    pub(crate) fn new(
        id: WpDrmLeaseConnectorV1Id,
        device_id: Resolved<WpDrmLeaseDeviceV1Id>,
        drm_id: DrmId,
        connector_id: ConnectorId,
    ) -> Self {
        Self { id, device_id, drm_id, connector_id, withdrawn: false }
    }

    pub(crate) fn device_id(&self) -> Resolved<WpDrmLeaseDeviceV1Id> {
        self.device_id
    }

    pub(crate) fn drm_id(&self) -> DrmId {
        self.drm_id
    }

    pub(crate) fn connector_id(&self) -> ConnectorId {
        self.connector_id
    }

    pub(crate) fn is_withdrawn(&self) -> bool {
        self.withdrawn
    }

    /// Marks this connector withdrawn and emits `Event::Withdrawn` once.
    /// The object remains in the client object table until the client sends `destroy`.
    pub(crate) fn mark_withdrawn(
        this: Resolved<WpDrmLeaseConnectorV1Id>,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        let Some(connector) = this.try_ref_mut(state) else {
            return;
        };
        if !connector.withdrawn {
            connector.withdrawn = true;
            connector.send_event(wp_drm_lease_connector_v1::Event::Withdrawn, dispatcher);
        }
    }
}

impl WaylandObject for WpDrmLeaseConnectorV1 {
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
        use wp_drm_lease_connector_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                let (device_id, connector_id) = {
                    let connector = this.rref(state);
                    (connector.device_id, connector.connector_id)
                };
                if let Some(device) = device_id.try_ref_mut(state) {
                    device.forget_connector(connector_id, this);
                }
                client.delete_id(
                    &WlDisplay::default(),
                    state,
                    dispatcher,
                    this.wayland_id().into(),
                );
            }
        }
        Ok(())
    }

    fn on_client_disconnect(
        this: Resolved<Self::Id>,
        _client: &mut Client,
        state: &mut State,
        _dispatcher: &mut ClientDispatcher,
    ) {
        let Some((device_id, connector_id)) = this
            .try_ref(state)
            .map(|connector| (connector.device_id, connector.connector_id))
        else {
            return;
        };
        if let Some(device) = device_id.try_ref_mut(state) {
            device.forget_connector(connector_id, this);
        }
    }
}

crate::object::impl_object_for_wayland!(WpDrmLeaseConnectorV1);
