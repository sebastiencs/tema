//! `wp_drm_lease_device_v1` global and bound device object.

use std::{collections::BTreeMap, rc::Rc};

use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    drm::lease::LeaseableConnector,
    globals::Global,
    kms::ConnectorId,
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{
        wp_drm_lease_connector_v1, wp_drm_lease_device_v1, Constants, NewId, WaylandId,
        WpDrmLeaseConnectorV1Id, WpDrmLeaseDeviceV1Id,
    },
    state::{DrmId, State},
    wayland_objects::{
        wl_display::WlDisplay, wp_drm_lease_connector_v1::WpDrmLeaseConnectorV1,
        wp_drm_lease_request_v1::WpDrmLeaseRequestV1,
    },
};

#[derive(Debug)]
pub struct WpDrmLeaseDeviceV1Global {
    drm_id: DrmId,
}

impl WpDrmLeaseDeviceV1Global {
    pub fn new(drm_id: DrmId) -> Box<dyn Global> {
        Box::new(Self { drm_id })
    }
}

impl Global for WpDrmLeaseDeviceV1Global {
    fn interface(&self) -> (&'static str, u32) {
        (WpDrmLeaseDeviceV1::INTERFACE_NAME, WpDrmLeaseDeviceV1::INTERFACE_VERSION)
    }

    fn sandbox_hidden(&self) -> bool {
        true
    }

    fn bind(
        &self,
        client: &mut Client,
        state: &mut State,
        id: NewId,
        _version: u32,
        dispatcher: &mut ClientDispatcher,
    ) {
        let id = WpDrmLeaseDeviceV1Id::from(id);
        let (device_id, _) = client.insert_object(
            state,
            WpDrmLeaseDeviceV1 {
                id,
                drm_id: self.drm_id,
                released: false,
                connectors: BTreeMap::new(),
            },
        );
        let Some(drm) = state.drm.try_get(self.drm_id) else {
            device_id
                .rref(state)
                .send_event(wp_drm_lease_device_v1::Event::Done, dispatcher);
            return;
        };
        let fd = match drm.fd().open_primary_node() {
            Ok(fd) => fd,
            Err(err) => {
                log::warn!(
                    "failed to open non-master primary node for DRM lease device {:?}: {err}",
                    self.drm_id
                );
                device_id
                    .rref(state)
                    .send_event(wp_drm_lease_device_v1::Event::Done, dispatcher);
                return;
            }
        };
        let available = drm.available_lease_connectors();
        device_id
            .rref(state)
            .send_event(wp_drm_lease_device_v1::Event::DrmFd { fd: Rc::new(fd) }, dispatcher);
        state.drm_lease_devices.push(device_id);
        WpDrmLeaseDeviceV1::announce_connectors(device_id, client, state, &available, dispatcher);
        device_id
            .rref(state)
            .send_event(wp_drm_lease_device_v1::Event::Done, dispatcher);
    }
}

#[derive(Debug)]
pub struct WpDrmLeaseDeviceV1 {
    id: WpDrmLeaseDeviceV1Id,
    drm_id: DrmId,
    released: bool,
    connectors: BTreeMap<ConnectorId, Resolved<WpDrmLeaseConnectorV1Id>>,
}

impl WpDrmLeaseDeviceV1 {
    pub(crate) fn drm_id(&self) -> DrmId {
        self.drm_id
    }

    pub(crate) fn forget_connector(
        &mut self,
        connector_id: ConnectorId,
        connector: Resolved<WpDrmLeaseConnectorV1Id>,
    ) {
        if self.connectors.get(&connector_id) == Some(&connector) {
            self.connectors.remove(&connector_id);
        }
    }

    /// Announces newly available connectors on `this`. Does not emit `Event::Done`.
    pub(crate) fn announce_connectors(
        this: Resolved<WpDrmLeaseDeviceV1Id>,
        client: &mut Client,
        state: &mut State,
        connectors: &[LeaseableConnector],
        dispatcher: &mut ClientDispatcher,
    ) -> bool {
        let Some((drm_id, released)) = this
            .try_ref(state)
            .map(|device| (device.drm_id, device.released))
        else {
            return false;
        };
        if released {
            return false;
        }
        let mut announced = false;
        for connector in connectors {
            if this
                .rref(state)
                .connectors
                .contains_key(&connector.connector_id)
            {
                continue;
            }
            let connector_obj_id = client.allocate_server_object_id::<WpDrmLeaseConnectorV1Id>();
            let (resolved_connector, _) = client.insert_object(
                state,
                WpDrmLeaseConnectorV1::new(connector_obj_id, this, drm_id, connector.connector_id),
            );
            {
                let device = this.ref_mut(state);
                device
                    .connectors
                    .insert(connector.connector_id, resolved_connector);
                device.send_event(
                    wp_drm_lease_device_v1::Event::Connector { id: connector_obj_id },
                    dispatcher,
                );
            }
            let connector_obj = resolved_connector.rref(state);
            connector_obj.send_event(
                wp_drm_lease_connector_v1::Event::Name { name: connector.name.clone() },
                dispatcher,
            );
            connector_obj.send_event(
                wp_drm_lease_connector_v1::Event::Description {
                    description: connector.description.clone(),
                },
                dispatcher,
            );
            connector_obj.send_event(
                wp_drm_lease_connector_v1::Event::ConnectorId {
                    connector_id: connector.connector_id.raw(),
                },
                dispatcher,
            );
            connector_obj.send_event(wp_drm_lease_connector_v1::Event::Done, dispatcher);
            announced = true;
        }
        announced
    }

    /// Withdraws `connector_ids` from `this`, marking each connector object withdrawn
    /// while keeping it in the client object table until the client sends `destroy`.
    /// Does not emit `Event::Done`.
    pub(crate) fn withdraw_connectors(
        this: Resolved<WpDrmLeaseDeviceV1Id>,
        state: &mut State,
        connector_ids: &[ConnectorId],
        dispatcher: &mut ClientDispatcher,
    ) -> bool {
        let Some(released) = this.try_ref(state).map(|device| device.released) else {
            return false;
        };
        if released {
            return false;
        }
        let mut withdrew = false;
        for &connector_id in connector_ids {
            let removed = this
                .try_ref_mut(state)
                .and_then(|device| device.connectors.remove(&connector_id));
            if let Some(connector) = removed {
                WpDrmLeaseConnectorV1::mark_withdrawn(connector, state, dispatcher);
                withdrew = true;
            }
        }
        withdrew
    }
}

impl WaylandObject for WpDrmLeaseDeviceV1 {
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
        use wp_drm_lease_device_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            CreateLeaseRequest { id } => {
                let drm_id = this.rref(state).drm_id;
                client.insert_object(state, WpDrmLeaseRequestV1::new(id, this, drm_id));
            }
            Release => {
                state.drm_lease_devices.retain(|&device| device != this);
                let device = this.ref_mut(state);
                device.released = true;
                device.send_event(wp_drm_lease_device_v1::Event::Released, dispatcher);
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
        state.drm_lease_devices.retain(|&device| device != this);
    }
}

crate::object::impl_object_for_wayland!(WpDrmLeaseDeviceV1);
