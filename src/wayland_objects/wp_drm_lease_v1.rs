//! `wp_drm_lease_v1` object tracking an active or rejected KMS lease.

use crate::{
    clients::{Client, ClientAction, ClientDispatcher, EventWriter, RawRequest, Resolved},
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{wp_drm_lease_v1, WaylandId, WpDrmLeaseV1Id},
    runner::Dispatcher,
    state::{DrmId, State},
    wayland_objects::{
        wl_display::WlDisplay, wp_drm_lease_device_v1::broadcast_lease_connector_diff,
    },
};

#[derive(Debug)]
pub struct WpDrmLeaseV1 {
    id: WpDrmLeaseV1Id,
    drm_id: DrmId,
    lease_id: Option<u64>,
    finished: bool,
}

impl WpDrmLeaseV1 {
    pub(crate) fn new(id: WpDrmLeaseV1Id, drm_id: DrmId) -> Self {
        Self { id, drm_id, lease_id: None, finished: false }
    }

    pub(crate) fn drm_id(&self) -> DrmId {
        self.drm_id
    }

    pub(crate) fn lease_id(&self) -> Option<u64> {
        self.lease_id
    }

    pub(crate) fn set_lease_id(&mut self, lease_id: u64) {
        self.lease_id = Some(lease_id);
    }

    /// Marks the lease finished, removes it from `state.drm_leases`, and emits
    /// `Event::Finished` at most once.
    pub(crate) fn send_finished(
        this: Resolved<WpDrmLeaseV1Id>,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        state.drm_leases.retain(|&lease| lease != this);
        let Some(lease) = this.try_ref_mut(state) else {
            return;
        };
        lease.lease_id = None;
        if !lease.finished {
            lease.finished = true;
            lease.send_event(wp_drm_lease_v1::Event::Finished, dispatcher);
        }
    }

    fn revoke_and_untrack(
        this: Resolved<WpDrmLeaseV1Id>,
        state: &mut State,
        dispatcher: &mut Dispatcher,
    ) {
        state.drm_leases.retain(|&lease| lease != this);
        let Some((drm_id, lease_id)) = this.try_ref_mut(state).map(|lease| {
            lease.finished = true;
            (lease.drm_id, lease.lease_id.take())
        }) else {
            return;
        };
        if let Some(lease_id) = lease_id {
            if let Some(drm) = state.drm.try_get_mut(drm_id) {
                let re_available = drm.revoke_drm_lease(lease_id);
                broadcast_lease_connector_diff(state, drm_id, re_available, Vec::new(), dispatcher);
            }
        }
    }
}

/// Dispatches `ClientAction::DrmLeaseFinished` for every tracked `WpDrmLeaseV1`
/// on `drm_id` whose `lease_id` is in `lease_ids`.
pub(crate) fn finish_leases_by_ids(
    state: &State,
    drm_id: DrmId,
    lease_ids: &[u64],
    dispatcher: &mut Dispatcher,
) {
    if lease_ids.is_empty() {
        return;
    }
    for &lease in &state.drm_leases {
        let Some(lease_obj) = lease.try_ref(state) else {
            continue;
        };
        if lease_obj.drm_id() != drm_id {
            continue;
        }
        let Some(lease_id) = lease_obj.lease_id() else {
            continue;
        };
        if lease_ids.contains(&lease_id) {
            dispatcher.dispatch_to(lease.client_id(), ClientAction::DrmLeaseFinished { lease });
        }
    }
}

/// Dispatches `ClientAction::DrmLeaseFinished` for all tracked `WpDrmLeaseV1`
/// objects on `drm_id` (used when the backend is already absent from `state.drm`).
pub(crate) fn finish_all_leases_for_drm(state: &State, drm_id: DrmId, dispatcher: &mut Dispatcher) {
    for &lease in &state.drm_leases {
        let Some(lease_obj) = lease.try_ref(state) else {
            continue;
        };
        if lease_obj.drm_id() != drm_id {
            continue;
        }
        dispatcher.dispatch_to(lease.client_id(), ClientAction::DrmLeaseFinished { lease });
    }
}

impl WaylandObject for WpDrmLeaseV1 {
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
        use wp_drm_lease_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                Self::revoke_and_untrack(this, state, dispatcher);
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
        dispatcher: &mut ClientDispatcher,
    ) {
        Self::revoke_and_untrack(this, state, dispatcher);
    }
}

crate::object::impl_object_for_wayland!(WpDrmLeaseV1);

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            clients::Arguments,
            drm::lease::LeaseableConnector,
            globals::Global,
            kms::ConnectorId,
            object::IdToObject,
            protocol_generated::{NewId, WpDrmLeaseConnectorV1Id, WpDrmLeaseDeviceV1Id},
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

    #[test]
    fn bind_after_drm_device_removal_sends_only_done() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(1);
        let global = WpDrmLeaseDeviceV1Global::new(DrmId::from(99usize));
        assert!(global.sandbox_hidden());

        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            global.bind(&mut client, &mut state, NewId::from(10), 1, &mut client_dispatcher);
        }

        assert!(client.contains_object(WpDrmLeaseDeviceV1Id::from(10), &state));
        assert!(
            state.drm_lease_devices.is_empty(),
            "device without DrmFd must not be registered for future connector announcements"
        );
        let device_events: Vec<(u16, Vec<u32>)> = events(&dispatcher)
            .into_iter()
            .filter(|(obj, _, _)| *obj == 10)
            .map(|(_, op, words)| (op, words))
            .collect();
        // Only Event::Done (opcode 2), never Event::DrmFd (0) or Event::Connector (1).
        assert_eq!(device_events, vec![(2, vec![])]);
    }

    #[test]
    fn withdrawn_connector_stays_in_client_table_until_destroy() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(1);
        let drm_id = DrmId::from(1usize);
        let global = WpDrmLeaseDeviceV1Global::new(drm_id);
        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            global.bind(&mut client, &mut state, NewId::from(10), 1, &mut client_dispatcher);
        }
        let device = client
            .resolve(WpDrmLeaseDeviceV1Id::from(10), &state)
            .unwrap();
        let connector_id = ConnectorId::new(55).unwrap();
        let leaseable = LeaseableConnector {
            connector_id,
            name: "DP-55".to_string(),
            description: "VR HMD".to_string(),
            possible_crtcs: BTreeSet::new(),
        };

        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            assert!(WpDrmLeaseDeviceV1::announce_connectors(
                device,
                &mut client,
                &mut state,
                std::slice::from_ref(&leaseable),
                &mut client_dispatcher,
            ));
        }
        let first_conn_wire = events(&dispatcher)
            .into_iter()
            .find(|(obj, op, _)| *obj == 10 && *op == 1)
            .map(|(_, _, words)| words[0])
            .unwrap();
        let first_conn_id = WpDrmLeaseConnectorV1Id::from(first_conn_wire);
        assert!(client.contains_object(first_conn_id, &state));

        // Withdraw connector -> Withdrawn event sent, object stays in client table.
        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            assert!(WpDrmLeaseDeviceV1::withdraw_connectors(
                device,
                &mut state,
                &[connector_id],
                &mut client_dispatcher,
            ));
        }
        assert!(client.contains_object(first_conn_id, &state));
        assert!(client
            .resolve(first_conn_id, &state)
            .unwrap()
            .rref(&state)
            .is_withdrawn());
        assert!(events(&dispatcher)
            .iter()
            .any(|(obj, op, _)| *obj == first_conn_wire && *op == 4));

        // Re-advertise same connector before client destroys the old withdrawn object.
        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            assert!(WpDrmLeaseDeviceV1::announce_connectors(
                device,
                &mut client,
                &mut state,
                std::slice::from_ref(&leaseable),
                &mut client_dispatcher,
            ));
        }
        let second_conn_wire = events(&dispatcher)
            .into_iter()
            .rev()
            .find(|(obj, op, _)| *obj == 10 && *op == 1)
            .map(|(_, _, words)| words[0])
            .unwrap();
        assert_ne!(first_conn_wire, second_conn_wire);
        let second_conn_id = WpDrmLeaseConnectorV1Id::from(second_conn_wire);

        // Destroying old withdrawn connector removes it without clobbering the re-advertised one.
        dispatch(&mut client, &mut state, &mut dispatcher, first_conn_id, 0, &[]).unwrap();
        assert!(!client.contains_object(first_conn_id, &state));
        assert!(client.contains_object(second_conn_id, &state));

        // Withdrawing again still targets the re-advertised connector.
        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            assert!(WpDrmLeaseDeviceV1::withdraw_connectors(
                device,
                &mut state,
                &[connector_id],
                &mut client_dispatcher,
            ));
        }
        assert!(client
            .resolve(second_conn_id, &state)
            .unwrap()
            .rref(&state)
            .is_withdrawn());
    }

    #[test]
    fn send_finished_emits_once_and_clears_state_tracking() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(1);
        let lease_id = WpDrmLeaseV1Id::from(30);
        let (lease, _) =
            client.insert_object(&mut state, WpDrmLeaseV1::new(lease_id, DrmId::from(1usize)));
        state.drm_leases.push(lease);

        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            WpDrmLeaseV1::send_finished(lease, &mut state, &mut client_dispatcher);
            WpDrmLeaseV1::send_finished(lease, &mut state, &mut client_dispatcher);
        }

        assert!(state.drm_leases.is_empty());
        assert_eq!(
            events(&dispatcher)
                .iter()
                .filter(|(obj, op, _)| *obj == 30 && *op == 1)
                .count(),
            1
        );
    }

    #[test]
    fn client_action_drm_lease_device_sync_coalesces_done_and_skips_noop() {
        use crate::{clients::ClientAction, runner::Model};

        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(1);
        let drm_id = DrmId::from(1usize);
        let device = WpDrmLeaseDeviceV1::insert_for_tests(&mut client, &mut state, drm_id, 10);

        let conn_old = ConnectorId::new(41).unwrap();
        let conn_new = ConnectorId::new(42).unwrap();
        let make_conn = |connector_id: ConnectorId| LeaseableConnector {
            connector_id,
            name: format!("DP-{}", connector_id.raw()),
            description: "VR HMD".to_string(),
            possible_crtcs: BTreeSet::new(),
        };

        // Seed conn_old on the bound device.
        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            assert!(WpDrmLeaseDeviceV1::announce_connectors(
                device,
                &mut client,
                &mut state,
                &[make_conn(conn_old)],
                &mut client_dispatcher,
            ));
        }

        // Sync removing conn_old and adding conn_new -> Done emitted exactly once.
        client
            .process(
                &mut state,
                ClientAction::DrmLeaseDeviceSync {
                    device,
                    added: vec![make_conn(conn_new)],
                    removed: vec![conn_old],
                },
                &mut dispatcher,
            )
            .unwrap();

        let device_done_count = events(&dispatcher)
            .iter()
            .filter(|(obj, op, _)| *obj == 10 && *op == 2)
            .count();
        assert_eq!(device_done_count, 1);

        // No-op sync removing an already-withdrawn connector emits no extra Done.
        client
            .process(
                &mut state,
                ClientAction::DrmLeaseDeviceSync {
                    device,
                    added: Vec::new(),
                    removed: vec![conn_old],
                },
                &mut dispatcher,
            )
            .unwrap();

        let device_done_count_after = events(&dispatcher)
            .iter()
            .filter(|(obj, op, _)| *obj == 10 && *op == 2)
            .count();
        assert_eq!(device_done_count_after, 1);
    }

    #[test]
    fn client_action_drm_lease_finished_emits_finished_and_untracks() {
        use crate::{clients::ClientAction, runner::Model};

        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(1);
        let lease_id = WpDrmLeaseV1Id::from(31);
        let (lease, _) =
            client.insert_object(&mut state, WpDrmLeaseV1::new(lease_id, DrmId::from(1usize)));
        lease.ref_mut(&mut state).set_lease_id(9);
        state.drm_leases.push(lease);

        client
            .process(&mut state, ClientAction::DrmLeaseFinished { lease }, &mut dispatcher)
            .unwrap();

        assert!(state.drm_leases.is_empty());
        assert_eq!(
            events(&dispatcher)
                .iter()
                .filter(|(obj, op, _)| *obj == 31 && *op == 1)
                .count(),
            1
        );
    }

    #[test]
    fn broadcast_lease_connector_diff_targets_only_live_unreleased_devices_for_drm() {
        use crate::clients::{ClientAction, ClientId};

        let mut state = state_for_tests();
        let (mut client1, mut dispatcher) = test_client_and_dispatcher(1);
        let (mut client2, _) = test_client_and_dispatcher(2);
        let drm1 = DrmId::from(1usize);
        let drm2 = DrmId::from(2usize);

        let dev1_live = WpDrmLeaseDeviceV1::insert_for_tests(&mut client1, &mut state, drm1, 10);
        let dev1_released =
            WpDrmLeaseDeviceV1::insert_for_tests(&mut client1, &mut state, drm1, 11);
        dev1_released
            .ref_mut(&mut state)
            .set_released_for_tests(true);
        let _dev2 = WpDrmLeaseDeviceV1::insert_for_tests(&mut client2, &mut state, drm2, 12);

        broadcast_lease_connector_diff(
            &state,
            drm1,
            Vec::new(),
            vec![ConnectorId::new(41).unwrap()],
            &mut dispatcher,
        );

        let c1_actions =
            dispatcher.test_take_actions_for::<ClientAction, ClientId>(ClientId::from_raw(1));
        assert_eq!(c1_actions.len(), 1);
        assert!(matches!(
            &c1_actions[0],
            ClientAction::DrmLeaseDeviceSync { device, removed, .. }
                if *device == dev1_live && removed == &[ConnectorId::new(41).unwrap()]
        ));
        let c2_actions =
            dispatcher.test_take_actions_for::<ClientAction, ClientId>(ClientId::from_raw(2));
        assert!(c2_actions.is_empty());
    }
}
