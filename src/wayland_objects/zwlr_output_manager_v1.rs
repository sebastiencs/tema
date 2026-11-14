//! `zwlr_output_manager_v1`, advertised at version 4 (Phase 2b registers it).
//!
//! One head per `Output` in `state.outputs`, sorted by `OutputId`. Each `done` bumps this
//! manager's serial. `stop` sends `finished` and deletes the manager; heads and modes
//! stay as inert client objects.

use std::collections::BTreeMap;

use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    globals::Global,
    object::{Object, Parser, RequestResult},
    protocol_generated::{
        zwlr_output_manager_v1, Constants, NewId, WaylandId, ZwlrOutputHeadV1Id,
        ZwlrOutputManagerV1Id,
    },
    state::{GrabbedObject, OutputId, State},
    wayland_objects::{
        wl_display::WlDisplay, zwlr_output_configuration_v1::ZwlrOutputConfigurationV1,
        zwlr_output_head_v1::ZwlrOutputHeadV1,
    },
};

#[derive(Debug)]
pub struct ZwlrOutputManagerV1Global;

impl ZwlrOutputManagerV1Global {
    pub fn new() -> Box<dyn Global> {
        Box::new(Self)
    }
}

impl Global for ZwlrOutputManagerV1Global {
    fn interface(&self) -> (&'static str, u32) {
        (ZwlrOutputManagerV1::INTERFACE_NAME, ZwlrOutputManagerV1::INTERFACE_VERSION)
    }

    fn bind(
        &mut self,
        client: &mut Client,
        state: &mut State,
        id: NewId,
        version: u32,
        dispatcher: &mut ClientDispatcher,
    ) {
        let id = ZwlrOutputManagerV1Id::from(id);
        let (manager, _) = client.insert_object(state, ZwlrOutputManagerV1::new(id, version));
        let mut manager = manager.grab(state);
        manager.sync(client, state, dispatcher, true);
    }
}

#[derive(Debug)]
pub struct ZwlrOutputManagerV1 {
    id: ZwlrOutputManagerV1Id,
    version: u32,
    serial: u32,
    /// `None`: the client released that head; never re-announced for this output.
    heads: BTreeMap<OutputId, Option<Resolved<ZwlrOutputHeadV1Id>>>,
}

impl ZwlrOutputManagerV1 {
    pub fn new(id: ZwlrOutputManagerV1Id, version: u32) -> Self {
        Self { id, version, serial: 0, heads: BTreeMap::new() }
    }

    pub(crate) fn serial(&self) -> u32 {
        self.serial
    }

    pub(crate) fn version(&self) -> u32 {
        self.version
    }

    /// Outputs whose head the client still holds; a configuration must name them all.
    pub(crate) fn live_head_outputs(&self, state: &State) -> Vec<OutputId> {
        self.heads
            .iter()
            .filter(|(output_id, head)| {
                head.is_some() && state.outputs.try_get(**output_id).is_some()
            })
            .map(|(output_id, _)| *output_id)
            .collect()
    }

    pub(crate) fn forget_head(&mut self, output_id: OutputId) {
        if let Some(slot) = self.heads.get_mut(&output_id) {
            *slot = None;
        }
    }

    fn announce_head(
        &mut self,
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        output_id: OutputId,
    ) {
        let head_id = client.allocate_server_object_id::<ZwlrOutputHeadV1Id>();
        let manager = Resolved::new(client.client_id(), self.id, client.object_id(self.id));
        let (head, _) = client
            .insert_object(state, ZwlrOutputHeadV1::new(head_id, self.version, manager, output_id));
        self.heads.insert(output_id, Some(head));
        self.send_event(zwlr_output_manager_v1::Event::Head { head: head_id }, dispatcher);
        let mut head = head.grab(state);
        head.send_static(state, dispatcher);
        head.sync(client, state, dispatcher);
    }

    /// Bring this client's heads up to date. Sends `done` with a new serial when
    /// anything was sent, or always when `force_done`.
    pub(crate) fn sync(
        &mut self,
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        force_done: bool,
    ) {
        let mut changed = false;
        let gone: Vec<OutputId> = self
            .heads
            .keys()
            .copied()
            .filter(|output_id| state.outputs.try_get(*output_id).is_none())
            .collect();
        for output_id in gone {
            if let Some(Some(head)) = self.heads.remove(&output_id) {
                if let Some(mut head) = head.try_grab(state) {
                    head.finish(state, dispatcher);
                }
            }
            changed = true;
        }
        let mut output_ids: Vec<OutputId> = state.outputs.iter().map(|(id, _)| id).collect();
        output_ids.sort_unstable();
        for output_id in output_ids {
            match self.heads.get(&output_id).copied() {
                None => {
                    self.announce_head(client, state, dispatcher, output_id);
                    changed = true;
                }
                Some(Some(head)) => {
                    if let Some(mut head) = head.try_grab(state) {
                        changed |= head.sync(client, state, dispatcher);
                    }
                }
                Some(None) => {}
            }
        }
        if changed || force_done {
            self.serial = self.serial.wrapping_add(1);
            self.send_event(
                zwlr_output_manager_v1::Event::Done { serial: self.serial },
                dispatcher,
            );
        }
    }
}

impl Object for ZwlrOutputManagerV1 {
    fn id(&self) -> WaylandId {
        self.id.into()
    }

    fn on(
        mut self: GrabbedObject<Self>,
        client: &mut Client,
        state: &mut State,
        req: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        use zwlr_output_manager_v1::Request::*;
        match client.parse::<Self>(req, dispatcher)? {
            CreateConfiguration { id, serial } => {
                let manager = Resolved::new(client.client_id(), self.id, client.object_id(self.id));
                client.insert_object(state, ZwlrOutputConfigurationV1::new(id, manager, serial));
            }
            Stop => {
                self.send_event(zwlr_output_manager_v1::Event::Finished, dispatcher);
                self.heads.clear();
                client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use {
        crate::{
            clients::{Arguments, Client, RawRequest},
            globals::Global,
            io_uring::model::IoUringAction,
            object::RequestResult,
            protocol_generated::{
                NewId, ZwlrOutputHeadV1Id, ZwlrOutputManagerV1Id, ZwlrOutputModeV1Id,
            },
            runner::Dispatcher,
            state::{BackendOutputRef, DrmId, ObjectId, OutputId, OutputMode, State},
            test_support::{state_for_tests, test_client_and_dispatcher, test_output},
        },
        std::collections::VecDeque,
    };

    use super::ZwlrOutputManagerV1Global;

    /// Every queued event as (object, opcode, argument words).
    fn events(dispatcher: &Dispatcher) -> Vec<(u32, u32, Vec<u32>)> {
        let mut out = Vec::new();
        dispatcher.test_for_each_queued_action::<IoUringAction>(|action| {
            if let IoUringAction::Sendmsg { buffer, .. } = action {
                let words: Vec<u32> = buffer
                    .chunks_exact(4)
                    .map(|chunk| u32::from_ne_bytes(chunk.try_into().unwrap()))
                    .collect();
                let mut at = 0;
                while at + 2 <= words.len() {
                    let object = words[at];
                    let opcode = words[at + 1] & 0xffff;
                    let len_words = ((words[at + 1] >> 16) as usize) / 4;
                    if len_words < 2 || at + len_words > words.len() {
                        break;
                    }
                    out.push((object, opcode, words[at + 2..at + len_words].to_vec()));
                    at += len_words;
                }
            }
        });
        out
    }

    fn sent(dispatcher: &Dispatcher, object: u32, opcode: u32) -> bool {
        events(dispatcher)
            .iter()
            .any(|(o, op, _)| *o == object && *op == opcode)
    }

    fn args(dispatcher: &Dispatcher, object: u32, opcode: u32) -> Vec<u32> {
        events(dispatcher)
            .into_iter()
            .find(|(o, op, _)| *o == object && *op == opcode)
            .map(|(_, _, words)| words)
            .unwrap_or_default()
    }

    /// Head object ids in the order the manager announced them.
    fn head_ids(dispatcher: &Dispatcher) -> Vec<u32> {
        events(dispatcher)
            .iter()
            .filter(|(o, op, _)| *o == 5 && *op == 0)
            .map(|(_, _, words)| words[0])
            .collect()
    }

    struct Fixture {
        state: State,
        client: Client,
        dispatcher: Dispatcher,
        first: OutputId,
        second: OutputId,
    }

    fn two_outputs() -> Fixture {
        let mut state = state_for_tests();
        let current = OutputMode { width: 1920, height: 1080, refresh_millihz: 60_000 };
        let other = OutputMode { width: 1280, height: 720, refresh_millihz: 60_000 };
        let first = state.outputs.insert(test_output(
            BackendOutputRef::new(DrmId::from(1usize)),
            1,
            0,
            0,
            1920,
            1080,
            "DP-1",
        ));
        let second = state.outputs.insert(test_output(
            BackendOutputRef::new(DrmId::from(2usize)),
            2,
            1920,
            0,
            2560,
            1440,
            "HDMI-A-1",
        ));
        let second_current = OutputMode { width: 2560, height: 1440, refresh_millihz: 60_000 };
        for (id, current) in [(first, current), (second, second_current)] {
            let output = &mut state.outputs[id];
            output.management.modes = vec![current.clone(), other.clone()];
            output.preferred_mode = Some(current);
        }
        let (client, dispatcher) = test_client_and_dispatcher(1);
        Fixture { state, client, dispatcher, first, second }
    }

    fn bind(fixture: &mut Fixture, version: u32) {
        let mut client_dispatcher = fixture.client.test_dispatcher(&mut fixture.dispatcher);
        let mut global = ZwlrOutputManagerV1Global;
        global.bind(
            &mut fixture.client,
            &mut fixture.state,
            NewId::from(5),
            version,
            &mut client_dispatcher,
        );
    }

    fn refresh(fixture: &mut Fixture) {
        let mut client_dispatcher = fixture.client.test_dispatcher(&mut fixture.dispatcher);
        fixture
            .client
            .refresh_output_managers(&mut fixture.state, &mut client_dispatcher);
    }

    fn request(object_id: u32, request_id: u16, words: &[u32]) -> RawRequest<'static> {
        RawRequest {
            object_id,
            request_id,
            arguments: Arguments::from_words(VecDeque::from(words.to_vec())),
            fds: None,
        }
    }

    fn dispatch(
        fixture: &mut Fixture,
        object: ObjectId,
        wire_id: u32,
        request_id: u16,
        words: &[u32],
    ) -> RequestResult {
        let request = request(wire_id, request_id, words);
        let mut client_dispatcher = fixture.client.test_dispatcher(&mut fixture.dispatcher);
        client_dispatcher.set_requester_object_id_for_tests(wire_id.into());
        fixture.state.objects.grab(object).on(
            &mut fixture.client,
            &mut fixture.state,
            request,
            &mut client_dispatcher,
        )
    }

    fn head_object(fixture: &Fixture, wire_id: u32) -> ObjectId {
        fixture
            .client
            .resolve(ZwlrOutputHeadV1Id::from(wire_id), &fixture.state)
            .unwrap()
            .object_id()
    }

    #[test]
    fn binding_announces_every_output_then_done() {
        let mut fixture = two_outputs();
        bind(&mut fixture, 4);
        assert_eq!(
            events(&fixture.dispatcher)
                .iter()
                .filter(|(o, op, _)| *o == 5 && *op == 0)
                .count(),
            2
        );
        assert_eq!(args(&fixture.dispatcher, 5, 1), vec![1]);
        let heads = head_ids(&fixture.dispatcher);
        let first = heads[0];
        assert!(sent(&fixture.dispatcher, first, 0));
        assert!(sent(&fixture.dispatcher, first, 4));
        assert_eq!(args(&fixture.dispatcher, first, 4), vec![1]);
        assert_eq!(args(&fixture.dispatcher, first, 6), vec![0, 0]);
        assert_eq!(args(&fixture.dispatcher, first, 8), vec![256]);
    }

    #[test]
    fn each_distinct_mode_gets_one_object_and_the_current_one_is_preferred() {
        let mut fixture = two_outputs();
        bind(&mut fixture, 4);
        for head in head_ids(&fixture.dispatcher) {
            let modes: Vec<u32> = events(&fixture.dispatcher)
                .iter()
                .filter(|(o, op, _)| *o == head && *op == 3)
                .map(|(_, _, words)| words[0])
                .collect();
            assert_eq!(modes.len(), 2);
            let preferred = modes
                .iter()
                .filter(|mode| sent(&fixture.dispatcher, **mode, 2));
            assert_eq!(preferred.count(), 1);
            let current = args(&fixture.dispatcher, head, 5);
            assert_eq!(current.len(), 1);
            assert!(modes.contains(&current[0]));
            assert!(sent(&fixture.dispatcher, current[0], 2));
        }
    }

    #[test]
    fn a_moved_output_sends_only_its_position_and_a_new_serial() {
        let mut fixture = two_outputs();
        bind(&mut fixture, 4);
        let heads = head_ids(&fixture.dispatcher);
        fixture.dispatcher = Dispatcher::default();
        let first = fixture.first;
        fixture.state.outputs[first].x = 100;
        refresh(&mut fixture);
        let moved = head_ids(&fixture.dispatcher);
        assert!(moved.is_empty());
        assert_eq!(args(&fixture.dispatcher, heads[0], 6), vec![100, 0]);
        assert!(!sent(&fixture.dispatcher, heads[0], 0));
        assert!(events(&fixture.dispatcher)
            .iter()
            .all(|(o, _, _)| *o != heads[1]));
        assert_eq!(args(&fixture.dispatcher, 5, 1), vec![2]);
    }

    #[test]
    fn nothing_changed_sends_no_done() {
        let mut fixture = two_outputs();
        bind(&mut fixture, 4);
        fixture.dispatcher = Dispatcher::default();
        refresh(&mut fixture);
        assert!(events(&fixture.dispatcher).is_empty());
    }

    #[test]
    fn a_removed_output_finishes_its_modes_then_its_head() {
        let mut fixture = two_outputs();
        bind(&mut fixture, 4);
        let heads = head_ids(&fixture.dispatcher);
        let modes: Vec<u32> = events(&fixture.dispatcher)
            .iter()
            .filter(|(o, op, _)| *o == heads[0] && *op == 3)
            .map(|(_, _, words)| words[0])
            .collect();
        fixture.dispatcher = Dispatcher::default();
        let first = fixture.first;
        fixture.state.outputs.remove(first);
        refresh(&mut fixture);
        for mode in &modes {
            assert!(sent(&fixture.dispatcher, *mode, 3));
        }
        assert!(sent(&fixture.dispatcher, heads[0], 9));
        assert_eq!(args(&fixture.dispatcher, 5, 1), vec![2]);
        let manager = fixture
            .client
            .resolve(ZwlrOutputManagerV1Id::from(5), &fixture.state)
            .unwrap()
            .rref(&fixture.state);
        assert!(!manager.heads.contains_key(&first));
        assert!(fixture.state.outputs.try_get(fixture.second).is_some());
    }

    #[test]
    fn a_disabled_output_reports_enabled_zero_without_position() {
        let mut fixture = two_outputs();
        let second = fixture.second;
        fixture.state.outputs[second].enabled = false;
        bind(&mut fixture, 4);
        let heads = head_ids(&fixture.dispatcher);
        assert_eq!(args(&fixture.dispatcher, heads[1], 4), vec![0]);
        assert!(!sent(&fixture.dispatcher, heads[1], 5));
        assert!(!sent(&fixture.dispatcher, heads[1], 6));
        assert!(!sent(&fixture.dispatcher, heads[1], 7));
        assert!(!sent(&fixture.dispatcher, heads[1], 8));
    }

    #[test]
    fn released_head_is_not_announced_again() {
        let mut fixture = two_outputs();
        bind(&mut fixture, 4);
        let heads = head_ids(&fixture.dispatcher);
        let head = head_object(&fixture, heads[0]);
        dispatch(&mut fixture, head, heads[0], 0, &[]).unwrap();
        fixture.dispatcher = Dispatcher::default();
        refresh(&mut fixture);
        assert!(!sent(&fixture.dispatcher, 5, 0));
        let manager = fixture
            .client
            .resolve(ZwlrOutputManagerV1Id::from(5), &fixture.state)
            .unwrap()
            .rref(&fixture.state);
        assert!(manager
            .heads
            .get(&fixture.first)
            .is_some_and(|slot| slot.is_none()));
    }

    #[test]
    fn stop_sends_finished_and_deletes_the_manager() {
        let mut fixture = two_outputs();
        bind(&mut fixture, 4);
        fixture.dispatcher = Dispatcher::default();
        let manager = fixture
            .client
            .resolve(ZwlrOutputManagerV1Id::from(5), &fixture.state)
            .unwrap()
            .object_id();
        dispatch(&mut fixture, manager, 5, 1, &[]).unwrap();
        assert!(sent(&fixture.dispatcher, 5, 2));
        assert!(!fixture
            .client
            .contains_object(ZwlrOutputManagerV1Id::from(5), &fixture.state));
    }

    #[test]
    fn version_one_omits_make_model_serial_and_adaptive_sync() {
        let mut fixture = two_outputs();
        let first = fixture.first;
        fixture.state.outputs[first].make = "DEL".to_string();
        fixture.state.outputs[first].management.serial_number = "X".to_string();
        bind(&mut fixture, 1);
        let heads = head_ids(&fixture.dispatcher);
        for head in heads {
            assert!(!sent(&fixture.dispatcher, head, 10));
            assert!(!sent(&fixture.dispatcher, head, 12));
            assert!(!sent(&fixture.dispatcher, head, 13));
        }
    }

    /// Mode object ids the head `head_wire` announced, in announce order.
    fn mode_ids_of(dispatcher: &Dispatcher, head_wire: u32) -> Vec<u32> {
        events(dispatcher)
            .iter()
            .filter(|(o, op, _)| *o == head_wire && *op == 3)
            .map(|(_, _, words)| words[0])
            .collect()
    }

    /// The announced mode object of `head_wire` whose size is `width` x `height`.
    fn mode_with_size(dispatcher: &Dispatcher, head_wire: u32, width: u32, height: u32) -> u32 {
        mode_ids_of(dispatcher, head_wire)
            .into_iter()
            .find(|mode| {
                events(dispatcher)
                    .iter()
                    .any(|(o, op, words)| *o == *mode && *op == 0 && words == &vec![width, height])
            })
            .expect("mode with that size")
    }

    #[test]
    fn the_head_reports_adaptive_sync_changes() {
        let mut fixture = two_outputs();
        let first = fixture.first;
        {
            let output = &mut fixture.state.outputs[first];
            output.vrr_capable = true;
            output.vrr_range = Some(crate::scheduler::frame_clock::VrrRange {
                min_refresh_millihz: 48_000,
                max_refresh_millihz: 60_000,
            });
        }
        bind(&mut fixture, 4);
        let heads = head_ids(&fixture.dispatcher);
        assert_eq!(args(&fixture.dispatcher, heads[0], 13), vec![1]);
        fixture.dispatcher = Dispatcher::default();
        fixture.state.outputs[first].management.adaptive_sync = Some(false);
        refresh(&mut fixture);
        assert_eq!(args(&fixture.dispatcher, heads[0], 13), vec![0]);
        assert_eq!(args(&fixture.dispatcher, 5, 1), vec![2]);
    }

    #[test]
    fn the_head_reports_a_disabled_output() {
        let mut fixture = two_outputs();
        bind(&mut fixture, 4);
        let heads = head_ids(&fixture.dispatcher);
        fixture.dispatcher = Dispatcher::default();
        let first = fixture.first;
        crate::output_management::disable_in_layout(
            &mut fixture.state,
            &mut fixture.dispatcher,
            first,
        );
        refresh(&mut fixture);
        assert_eq!(args(&fixture.dispatcher, heads[0], 4), vec![0]);
        assert_eq!(args(&fixture.dispatcher, 5, 1), vec![2]);
    }

    #[test]
    fn version_two_sends_make_and_serial_number() {
        let mut fixture = two_outputs();
        let first = fixture.first;
        fixture.state.outputs[first].make = "DEL".to_string();
        fixture.state.outputs[first].management.serial_number = "X".to_string();
        bind(&mut fixture, 2);
        let head = head_ids(&fixture.dispatcher)[0];
        assert!(sent(&fixture.dispatcher, head, 10));
        assert!(sent(&fixture.dispatcher, head, 12));
        assert!(!sent(&fixture.dispatcher, head, 13));
    }

    #[test]
    fn version_four_reports_adaptive_sync_when_vrr_is_possible() {
        let mut fixture = two_outputs();
        let first = fixture.first;
        {
            let output = &mut fixture.state.outputs[first];
            output.vrr_capable = true;
            output.vrr_range = Some(crate::scheduler::frame_clock::VrrRange {
                min_refresh_millihz: 48_000,
                max_refresh_millihz: 144_000,
            });
        }
        bind(&mut fixture, 4);
        let head = head_ids(&fixture.dispatcher)[0];
        assert_eq!(args(&fixture.dispatcher, head, 13), vec![1]);
    }

    #[test]
    fn re_enabling_resends_the_enabled_only_properties_and_bumps_the_serial() {
        let mut fixture = two_outputs();
        let second = fixture.second;
        fixture.state.outputs[second].enabled = false;
        bind(&mut fixture, 4);
        let heads = head_ids(&fixture.dispatcher);
        fixture.dispatcher = Dispatcher::default();
        fixture.state.outputs[second].enabled = true;
        refresh(&mut fixture);
        let head = heads[1];
        for opcode in [4, 5, 6, 7, 8] {
            assert!(sent(&fixture.dispatcher, head, opcode), "opcode {opcode}");
        }
        assert_eq!(args(&fixture.dispatcher, head, 4), vec![1]);
        assert_eq!(args(&fixture.dispatcher, 5, 1), vec![2]);
    }

    #[test]
    fn removing_a_non_current_mode_finishes_only_that_mode() {
        let mut fixture = two_outputs();
        bind(&mut fixture, 4);
        let heads = head_ids(&fixture.dispatcher);
        let low = mode_with_size(&fixture.dispatcher, heads[0], 1280, 720);
        fixture.dispatcher = Dispatcher::default();
        let first = fixture.first;
        fixture.state.outputs[first]
            .management
            .modes
            .retain(|mode| mode.width != 1280);
        refresh(&mut fixture);
        assert!(sent(&fixture.dispatcher, low, 3));
        assert!(!sent(&fixture.dispatcher, heads[0], 9));
        assert_eq!(args(&fixture.dispatcher, 5, 1), vec![2]);
    }

    #[test]
    fn a_released_mode_is_dropped_from_its_head() {
        let mut fixture = two_outputs();
        bind(&mut fixture, 4);
        let heads = head_ids(&fixture.dispatcher);
        let low = mode_with_size(&fixture.dispatcher, heads[0], 1280, 720);
        let low_object = fixture
            .client
            .resolve(ZwlrOutputModeV1Id::from(low), &fixture.state)
            .unwrap()
            .object_id();
        dispatch(&mut fixture, low_object, low, 0, &[]).unwrap();
        fixture.dispatcher = Dispatcher::default();
        refresh(&mut fixture);
        assert!(events(&fixture.dispatcher).is_empty());
        // The mode is gone from the output: the released object gets nothing.
        let first = fixture.first;
        fixture.state.outputs[first]
            .management
            .modes
            .retain(|mode| mode.width != 1280);
        refresh(&mut fixture);
        assert!(!sent(&fixture.dispatcher, low, 3));
        assert_eq!(args(&fixture.dispatcher, 5, 1), vec![2]);
    }
}
