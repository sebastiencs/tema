//! `wp_drm_lease_request_v1` object collecting requested connectors and submitting a lease.

use std::rc::Rc;

use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    kms::ConnectorId,
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{
        wp_drm_lease_request_v1, wp_drm_lease_v1, WaylandId, WpDrmLeaseDeviceV1Id,
        WpDrmLeaseRequestV1Id,
    },
    state::{DrmId, State},
    wayland_objects::{
        wl_display::WlDisplay, wp_drm_lease_device_v1::broadcast_lease_connector_diff,
        wp_drm_lease_v1::WpDrmLeaseV1,
    },
};

#[derive(Debug)]
pub struct WpDrmLeaseRequestV1 {
    id: WpDrmLeaseRequestV1Id,
    device_id: Resolved<WpDrmLeaseDeviceV1Id>,
    drm_id: DrmId,
    connectors: Vec<ConnectorId>,
    withdrawn_seen: bool,
}

impl WpDrmLeaseRequestV1 {
    pub(crate) fn new(
        id: WpDrmLeaseRequestV1Id,
        device_id: Resolved<WpDrmLeaseDeviceV1Id>,
        drm_id: DrmId,
    ) -> Self {
        Self {
            id,
            device_id,
            drm_id,
            connectors: Vec::new(),
            withdrawn_seen: false,
        }
    }
}

impl WaylandObject for WpDrmLeaseRequestV1 {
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
        use wp_drm_lease_request_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            RequestConnector { connector } => {
                let connector = client.resolve_or_disconnect(connector, state, dispatcher)?;
                let (connector_device_id, connector_id, connector_withdrawn) = {
                    let connector_ref = connector.rref(state);
                    (
                        connector_ref.device_id(),
                        connector_ref.connector_id(),
                        connector_ref.is_withdrawn(),
                    )
                };
                let request_device_id = this.rref(state).device_id;
                if connector_device_id != request_device_id {
                    client.send_protocol_error(
                        dispatcher,
                        this.wayland_id().into(),
                        wp_drm_lease_request_v1::Error::WrongDevice as u32,
                        "connector belongs to a different wp_drm_lease_device_v1",
                    );
                    return Ok(());
                }
                if this.rref(state).connectors.contains(&connector_id) {
                    client.send_protocol_error(
                        dispatcher,
                        this.wayland_id().into(),
                        wp_drm_lease_request_v1::Error::DuplicateConnector as u32,
                        "connector requested twice in the same lease request",
                    );
                    return Ok(());
                }
                let request = this.ref_mut(state);
                request.connectors.push(connector_id);
                request.withdrawn_seen |= connector_withdrawn;
            }
            Submit { id } => {
                let (drm_id, connectors, withdrawn_seen) = {
                    let request = this.rref(state);
                    (request.drm_id, request.connectors.clone(), request.withdrawn_seen)
                };
                if connectors.is_empty() {
                    client.send_protocol_error(
                        dispatcher,
                        this.wayland_id().into(),
                        wp_drm_lease_request_v1::Error::EmptyLease as u32,
                        "cannot submit empty DRM lease request",
                    );
                    return Ok(());
                }

                let (lease, _) = client.insert_object(state, WpDrmLeaseV1::new(id, drm_id));
                state.drm_leases.push(lease);
                client.delete_id(
                    &WlDisplay::default(),
                    state,
                    dispatcher,
                    this.wayland_id().into(),
                );

                if withdrawn_seen {
                    WpDrmLeaseV1::send_finished(lease, state, dispatcher);
                    return Ok(());
                }

                let Some(drm) = state.drm.try_get_mut(drm_id) else {
                    WpDrmLeaseV1::send_finished(lease, state, dispatcher);
                    return Ok(());
                };
                match drm.create_drm_lease(&connectors) {
                    Ok((lease_id, fd, leased_connectors)) => {
                        let lease_obj = lease.ref_mut(state);
                        lease_obj.set_lease_id(lease_id);
                        lease_obj.send_event(
                            wp_drm_lease_v1::Event::LeaseFd { leased_fd: Rc::new(fd) },
                            dispatcher,
                        );
                        broadcast_lease_connector_diff(
                            state,
                            drm_id,
                            Vec::new(),
                            leased_connectors,
                            dispatcher,
                        );
                    }
                    Err(err) => {
                        log::debug!("DRM lease request denied for {:?}: {err}", drm_id);
                        WpDrmLeaseV1::send_finished(lease, state, dispatcher);
                    }
                }
            }
        }
        Ok(())
    }
}

crate::object::impl_object_for_wayland!(WpDrmLeaseRequestV1);

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            clients::{Arguments, RawEvent},
            drm::lease::LeaseableConnector,
            globals::Global,
            object::IdToObject,
            protocol_generated::{
                NewId, WpDrmLeaseConnectorV1Id, WpDrmLeaseDeviceV1Id, WpDrmLeaseV1Id,
            },
            runner::Dispatcher,
            test_support::{state_for_tests, test_client_and_dispatcher},
            wayland_objects::wp_drm_lease_device_v1::{
                WpDrmLeaseDeviceV1, WpDrmLeaseDeviceV1Global,
            },
        },
        std::collections::{BTreeSet, VecDeque},
    };

    fn raw_request(wire_id: u32, opcode: u16, words: &[u32]) -> RawRequest<'static> {
        RawRequest {
            object_id: wire_id,
            request_id: opcode,
            arguments: Arguments::from_words(VecDeque::from(words.to_vec())),
            fds: None,
        }
    }

    fn dispatch<K>(
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut Dispatcher,
        id: K,
        opcode: u16,
        words: &[u32],
    ) -> RequestResult
    where
        K: IdToObject + Copy + Into<WaylandId>,
    {
        let wire: WaylandId = id.into();
        let mut client_dispatcher = client.test_dispatcher(dispatcher);
        client_dispatcher.set_requester_object_id_for_tests(wire);
        client.dispatch_request_for_tests(
            id,
            state,
            raw_request(wire.into(), opcode, words),
            &mut client_dispatcher,
        )
    }

    fn events(dispatcher: &Dispatcher) -> Vec<(u32, u16, Vec<u32>)> {
        let mut out = Vec::new();
        dispatcher.test_for_each_sent_event(|event| {
            let buffer = &event.buffer;
            let words: Vec<u32> = buffer
                .chunks_exact(4)
                .map(|chunk| u32::from_ne_bytes(chunk.try_into().unwrap()))
                .collect();
            let mut at = 0;
            while at + 2 <= words.len() {
                let object = words[at];
                let opcode = (words[at + 1] & 0xffff) as u16;
                let len_words = ((words[at + 1] >> 16) as usize) / 4;
                if len_words < 2 || at + len_words > words.len() {
                    break;
                }
                out.push((object, opcode, words[at + 2..at + len_words].to_vec()));
                at += len_words;
            }
        });
        out
    }

    fn display_errors(dispatcher: &Dispatcher) -> Vec<(u32, u32)> {
        events(dispatcher)
            .into_iter()
            .filter(|(object, opcode, words)| *object == 1 && *opcode == 0 && words.len() >= 2)
            .map(|(_, _, words)| (words[0], words[1]))
            .collect()
    }

    fn bind_device(
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut Dispatcher,
        drm_id: DrmId,
        device_wire_id: u32,
    ) -> Resolved<WpDrmLeaseDeviceV1Id> {
        let mut client_dispatcher = client.test_dispatcher(dispatcher);
        let global = WpDrmLeaseDeviceV1Global::new(drm_id);
        global.bind(client, state, NewId::from(device_wire_id), 1, &mut client_dispatcher);
        client
            .resolve(WpDrmLeaseDeviceV1Id::from(device_wire_id), state)
            .unwrap()
    }

    fn announce_one(
        device: Resolved<WpDrmLeaseDeviceV1Id>,
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut Dispatcher,
        raw_connector_id: u32,
    ) -> WpDrmLeaseConnectorV1Id {
        let connector = LeaseableConnector {
            connector_id: ConnectorId::new(raw_connector_id).unwrap(),
            name: format!("DP-{raw_connector_id}"),
            description: "Test HMD".to_string(),
            possible_crtcs: BTreeSet::new(),
        };
        let mut client_dispatcher = client.test_dispatcher(dispatcher);
        assert!(WpDrmLeaseDeviceV1::announce_connectors(
            device,
            client,
            state,
            &[connector],
            &mut client_dispatcher,
        ));
        let wire_id = events(dispatcher)
            .into_iter()
            .rev()
            .find(|(obj, op, words)| {
                *obj == u32::from(device.wayland_id()) && *op == 1 && !words.is_empty()
            })
            .map(|(_, _, words)| words[0])
            .unwrap();
        WpDrmLeaseConnectorV1Id::from(wire_id)
    }

    #[test]
    fn empty_lease_submit_raises_empty_lease_error() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(1);
        let device = bind_device(&mut client, &mut state, &mut dispatcher, DrmId::from(1usize), 10);

        dispatch(&mut client, &mut state, &mut dispatcher, device.wayland_id(), 0, &[11]).unwrap();
        let req_id = WpDrmLeaseRequestV1Id::from(11);
        assert!(client.contains_object(req_id, &state));

        dispatch(&mut client, &mut state, &mut dispatcher, req_id, 1, &[12]).unwrap();
        assert_eq!(
            display_errors(&dispatcher),
            vec![(11, wp_drm_lease_request_v1::Error::EmptyLease as u32)]
        );
        assert!(!client.contains_object(WpDrmLeaseV1Id::from(12), &state));
    }

    #[test]
    fn duplicate_connector_raises_error_including_withdrawn_connector() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(1);
        let device = bind_device(&mut client, &mut state, &mut dispatcher, DrmId::from(1usize), 10);
        let conn_a = announce_one(device, &mut client, &mut state, &mut dispatcher, 41);
        let conn_b = announce_one(device, &mut client, &mut state, &mut dispatcher, 42);

        // Request live connector twice -> DuplicateConnector.
        dispatch(&mut client, &mut state, &mut dispatcher, device.wayland_id(), 0, &[11]).unwrap();
        let req1 = WpDrmLeaseRequestV1Id::from(11);
        dispatch(&mut client, &mut state, &mut dispatcher, req1, 0, &[u32::from(conn_a)]).unwrap();
        dispatch(&mut client, &mut state, &mut dispatcher, req1, 0, &[u32::from(conn_a)]).unwrap();
        assert_eq!(
            display_errors(&dispatcher),
            vec![(11, wp_drm_lease_request_v1::Error::DuplicateConnector as u32)]
        );

        // Withdraw conn_b and request it twice -> still DuplicateConnector.
        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            assert!(WpDrmLeaseDeviceV1::withdraw_connectors(
                device,
                &mut state,
                &[ConnectorId::new(42).unwrap()],
                &mut client_dispatcher,
            ));
        }
        let prev_errors = display_errors(&dispatcher).len();
        dispatch(&mut client, &mut state, &mut dispatcher, device.wayland_id(), 0, &[12]).unwrap();
        let req2 = WpDrmLeaseRequestV1Id::from(12);
        dispatch(&mut client, &mut state, &mut dispatcher, req2, 0, &[u32::from(conn_b)]).unwrap();
        dispatch(&mut client, &mut state, &mut dispatcher, req2, 0, &[u32::from(conn_b)]).unwrap();
        let errors = display_errors(&dispatcher);
        assert_eq!(errors.len(), prev_errors + 1);
        assert_eq!(
            errors[prev_errors],
            (12, wp_drm_lease_request_v1::Error::DuplicateConnector as u32)
        );
    }

    #[test]
    fn connector_from_different_binding_raises_wrong_device_error() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(1);
        let drm_id = DrmId::from(1usize);
        let device_a = bind_device(&mut client, &mut state, &mut dispatcher, drm_id, 10);
        let device_b = bind_device(&mut client, &mut state, &mut dispatcher, drm_id, 20);
        let conn_a = announce_one(device_a, &mut client, &mut state, &mut dispatcher, 41);

        dispatch(&mut client, &mut state, &mut dispatcher, device_b.wayland_id(), 0, &[21])
            .unwrap();
        let req_b = WpDrmLeaseRequestV1Id::from(21);
        dispatch(&mut client, &mut state, &mut dispatcher, req_b, 0, &[u32::from(conn_a)]).unwrap();

        assert_eq!(
            display_errors(&dispatcher),
            vec![(21, wp_drm_lease_request_v1::Error::WrongDevice as u32)]
        );
    }

    #[test]
    fn submit_with_withdrawn_connector_emits_finished_and_untracks_lease() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(1);
        let device = bind_device(&mut client, &mut state, &mut dispatcher, DrmId::from(1usize), 10);
        let conn = announce_one(device, &mut client, &mut state, &mut dispatcher, 41);

        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            assert!(WpDrmLeaseDeviceV1::withdraw_connectors(
                device,
                &mut state,
                &[ConnectorId::new(41).unwrap()],
                &mut client_dispatcher,
            ));
        }

        dispatch(&mut client, &mut state, &mut dispatcher, device.wayland_id(), 0, &[11]).unwrap();
        let req = WpDrmLeaseRequestV1Id::from(11);
        dispatch(&mut client, &mut state, &mut dispatcher, req, 0, &[u32::from(conn)]).unwrap();
        dispatch(&mut client, &mut state, &mut dispatcher, req, 1, &[12]).unwrap();

        assert!(display_errors(&dispatcher).is_empty());
        assert!(!client.contains_object(req, &state));
        assert!(client.contains_object(WpDrmLeaseV1Id::from(12), &state));
        assert!(state.drm_leases.is_empty());

        let sent_events = events(&dispatcher);
        assert!(sent_events
            .iter()
            .any(|(obj, op, _)| *obj == 12 && *op == 1));
        assert!(!sent_events
            .iter()
            .any(|(obj, op, _)| *obj == 12 && *op == 0));

        // Client can still destroy the finished lease cleanly.
        dispatch(&mut client, &mut state, &mut dispatcher, WpDrmLeaseV1Id::from(12), 0, &[])
            .unwrap();
        assert!(!client.contains_object(WpDrmLeaseV1Id::from(12), &state));
        let _ = RawEvent::new(WaylandId::from(1), 0, 0);
    }
}
