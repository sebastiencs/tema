//! `zwlr_output_configuration_v1`: a full output configuration, applied or tested once.

use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    object::{Parser, RequestResult, WaylandObject},
    output_management::{apply_configuration, ApplyKind, HeadRequest, HeadSettings},
    protocol_generated::{
        zwlr_output_configuration_v1, WaylandId, ZwlrOutputConfigurationHeadV1Id,
        ZwlrOutputConfigurationV1Id, ZwlrOutputHeadV1Id, ZwlrOutputManagerV1Id,
    },
    state::{OutputId, State},
    wayland_objects::{
        wl_display::WlDisplay, zwlr_output_configuration_head_v1::ZwlrOutputConfigurationHeadV1,
        zwlr_output_manager_v1::ZwlrOutputManagerV1,
    },
};

use zwlr_output_configuration_v1::{Error, Event};

#[derive(Debug)]
struct ConfiguredHead {
    head: Resolved<ZwlrOutputHeadV1Id>,
    output_id: Option<OutputId>,
    /// `None`: `disable_head`.
    settings: Option<Resolved<ZwlrOutputConfigurationHeadV1Id>>,
}

#[derive(Debug)]
pub struct ZwlrOutputConfigurationV1 {
    id: ZwlrOutputConfigurationV1Id,
    manager: Resolved<ZwlrOutputManagerV1Id>,
    serial: u32,
    used: bool,
    heads: Vec<ConfiguredHead>,
}

impl ZwlrOutputConfigurationV1 {
    pub(crate) fn new(
        id: ZwlrOutputConfigurationV1Id,
        manager: Resolved<ZwlrOutputManagerV1Id>,
        serial: u32,
    ) -> Self {
        Self { id, manager, serial, used: false, heads: Vec::new() }
    }

    fn violation(
        &self,
        client: &mut Client,
        dispatcher: &mut ClientDispatcher,
        code: Error,
        message: &str,
    ) {
        client.protocol_violation_disconnect(dispatcher, self.id.into(), code as u32, message);
    }

    /// `false` (and the client disconnected) when the request is not allowed.
    fn check_unused(&self, client: &mut Client, dispatcher: &mut ClientDispatcher) -> bool {
        if self.used {
            self.violation(
                client,
                dispatcher,
                Error::AlreadyUsed,
                "configuration already applied or tested",
            );
            return false;
        }
        true
    }

    fn add_head(
        id: Resolved<ZwlrOutputConfigurationV1Id>,
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        head: ZwlrOutputHeadV1Id,
        settings_id: Option<ZwlrOutputConfigurationHeadV1Id>,
    ) -> RequestResult {
        if !id.rref(state).check_unused(client, dispatcher) {
            return Ok(());
        }
        let head = client.resolve_or_disconnect(head, state, dispatcher)?;
        let (already_configured, manager) = {
            let config = id.rref(state);
            (
                config
                    .heads
                    .iter()
                    .any(|configured| configured.head == head),
                config.manager,
            )
        };
        if already_configured {
            id.rref(state).violation(
                client,
                dispatcher,
                Error::AlreadyConfiguredHead,
                "head configured twice",
            );
            return Ok(());
        }
        // A head of another manager names no output here (DEFAULT, no spec error fits).
        let output_id = {
            let head = head.rref(state);
            (head.manager() == manager)
                .then(|| head.output_id())
                .flatten()
        };
        let settings = settings_id.map(|settings_id| {
            client
                .insert_object(
                    state,
                    ZwlrOutputConfigurationHeadV1::new(settings_id, head, output_id),
                )
                .0
        });
        id.ref_mut(state)
            .heads
            .push(ConfiguredHead { head, output_id, settings });
        Ok(())
    }

    fn evaluate(
        id: Resolved<ZwlrOutputConfigurationV1Id>,
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        kind: ApplyKind,
    ) {
        if !id.rref(state).check_unused(client, dispatcher) {
            return;
        }
        let (manager, config_serial) = {
            let config = id.ref_mut(state);
            config.used = true;
            (config.manager, config.serial)
        };
        if manager.try_ref(state).is_none() {
            id.rref(state).send_event(Event::Cancelled, dispatcher);
            return;
        }
        ZwlrOutputManagerV1::sync(manager, client, state, dispatcher, false);
        let (serial, live) = {
            let m = manager.rref(state);
            (m.serial(), m.live_head_outputs(state))
        };
        if serial != config_serial {
            id.rref(state).send_event(Event::Cancelled, dispatcher);
            return;
        }
        if let Some(missing) = live.iter().find(|output_id| {
            !id.rref(state)
                .heads
                .iter()
                .any(|head| head.output_id == Some(**output_id))
        }) {
            let name = state
                .outputs
                .try_get(*missing)
                .map(|output| output.name.clone())
                .unwrap_or_default();
            id.rref(state).violation(
                client,
                dispatcher,
                Error::UnconfiguredHead,
                &format!("head {name} is not configured"),
            );
            return;
        }
        let requests: Vec<HeadRequest> = id
            .rref(state)
            .heads
            .iter()
            .filter_map(|head| {
                let output_id = head.output_id?;
                state.outputs.try_get(output_id)?;
                let settings = match head.settings {
                    Some(settings) => settings.try_ref(state)?.settings().clone(),
                    None => HeadSettings::default(),
                };
                Some(HeadRequest { output_id, enabled: head.settings.is_some(), settings })
            })
            .collect();
        match apply_configuration(state, dispatcher, &requests, kind) {
            Ok(()) => id.rref(state).send_event(Event::Succeeded, dispatcher),
            Err(failure) => {
                log::info!("output configuration {kind:?} failed: {failure:?}");
                id.rref(state).send_event(Event::Failed, dispatcher);
            }
        }
    }
}

impl WaylandObject for ZwlrOutputConfigurationV1 {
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
        use zwlr_output_configuration_v1::Request::*;
        match client.parse::<Self>(req, dispatcher)? {
            EnableHead { id, head } => {
                Self::add_head(this, client, state, dispatcher, head, Some(id))?
            }
            DisableHead { head } => Self::add_head(this, client, state, dispatcher, head, None)?,
            Apply => Self::evaluate(this, client, state, dispatcher, ApplyKind::Apply),
            Test => Self::evaluate(this, client, state, dispatcher, ApplyKind::Test),
            Destroy => {
                let heads = std::mem::take(&mut this.ref_mut(state).heads);
                for head in heads {
                    if let Some(settings) = head.settings {
                        if client.contains_object(settings.wayland_id(), state) {
                            client.delete_id(
                                &WlDisplay::default(),
                                state,
                                dispatcher,
                                settings.wayland_id().into(),
                            );
                        }
                    }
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
}

crate::object::impl_object_for_wayland!(ZwlrOutputConfigurationV1);

#[cfg(test)]
mod tests {
    use {
        crate::{
            clients::{Arguments, Client, ClientId, ClientManagerAction, RawRequest},
            globals::Global,
            object::{IdToObject, RequestResult},
            protocol_generated::{
                NewId, WaylandId, ZwlrOutputConfigurationHeadV1Id, ZwlrOutputConfigurationV1Id,
                ZwlrOutputManagerV1Id,
            },
            runner::Dispatcher,
            state::{BackendOutputRef, DrmId, ObjectId, OutputId, OutputMode, State},
            test_support::{state_for_tests, test_client_and_dispatcher, test_output},
            wayland_objects::zwlr_output_manager_v1::ZwlrOutputManagerV1Global,
        },
        std::collections::VecDeque,
    };

    fn events(dispatcher: &Dispatcher) -> Vec<(u32, u32, Vec<u32>)> {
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
                let opcode = words[at + 1] & 0xffff;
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

    /// Head object ids a manager announced, in order.
    fn heads_of(dispatcher: &Dispatcher, manager: u32) -> Vec<u32> {
        events(dispatcher)
            .iter()
            .filter(|(o, op, _)| *o == manager && *op == 0)
            .map(|(_, _, words)| words[0])
            .collect()
    }

    /// Mode object ids a head announced, in order.
    fn modes_of(dispatcher: &Dispatcher, head: u32) -> Vec<u32> {
        events(dispatcher)
            .iter()
            .filter(|(o, op, _)| *o == head && *op == 3)
            .map(|(_, _, words)| words[0])
            .collect()
    }

    /// The `wl_display.error` code, when one was sent.
    fn error_code(dispatcher: &Dispatcher) -> Option<u32> {
        args(dispatcher, 1, 0).get(1).copied()
    }

    struct Fixture {
        state: State,
        client: Client,
        dispatcher: Dispatcher,
        first: OutputId,
        second: OutputId,
        /// Head ids manager 5 announced, and each head's mode ids.
        heads: Vec<u32>,
        modes: Vec<Vec<u32>>,
    }

    fn two_outputs() -> Fixture {
        let mut state = state_for_tests();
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
        let low = OutputMode { width: 1280, height: 720, refresh_millihz: 60_000 };
        state.outputs[first].management.modes =
            vec![OutputMode { width: 1920, height: 1080, refresh_millihz: 60_000 }, low.clone()];
        state.outputs[second].management.modes =
            vec![OutputMode { width: 2560, height: 1440, refresh_millihz: 60_000 }, low];
        let (client, dispatcher) = test_client_and_dispatcher(1);
        Fixture {
            state,
            client,
            dispatcher,
            first,
            second,
            heads: Vec::new(),
            modes: Vec::new(),
        }
    }

    fn bind_manager(fixture: &mut Fixture, wire: u32) {
        let mut client_dispatcher = fixture.client.test_dispatcher(&mut fixture.dispatcher);
        let global = ZwlrOutputManagerV1Global;
        global.bind(
            &mut fixture.client,
            &mut fixture.state,
            NewId::from(wire),
            4,
            &mut client_dispatcher,
        );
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
        _object: ObjectId,
        wire_id: u32,
        request_id: u16,
        words: &[u32],
    ) -> RequestResult {
        let request = request(wire_id, request_id, words);
        let mut client_dispatcher = fixture.client.test_dispatcher(&mut fixture.dispatcher);
        client_dispatcher.set_requester_object_id_for_tests(wire_id.into());
        fixture.client.dispatch_request_for_tests(
            WaylandId::from(wire_id),
            &mut fixture.state,
            request,
            &mut client_dispatcher,
        )
    }

    fn object_of<K: IdToObject + Copy>(fixture: &Fixture, id: K) -> ObjectId {
        fixture
            .client
            .resolve(id, &fixture.state)
            .unwrap()
            .object_id()
    }

    fn closed(fixture: &Fixture) -> bool {
        fixture.dispatcher.test_has_queued_action(|action: &ClientManagerAction| {
            matches!(action, ClientManagerAction::Close { id } if *id == ClientId::from_raw(1))
        })
    }

    /// Manager 5 bound, configuration 10 created with `serial`.
    fn with_configuration(serial: u32) -> Fixture {
        let mut fixture = two_outputs();
        bind_manager(&mut fixture, 5);
        fixture.heads = heads_of(&fixture.dispatcher, 5);
        fixture.modes = fixture
            .heads
            .iter()
            .map(|head| modes_of(&fixture.dispatcher, *head))
            .collect();
        let manager = object_of(&fixture, ZwlrOutputManagerV1Id::from(5));
        dispatch(&mut fixture, manager, 5, 0, &[10, serial]).unwrap();
        fixture.dispatcher = Dispatcher::default();
        fixture
    }

    fn heads(fixture: &Fixture) -> (u32, u32) {
        (fixture.heads[0], fixture.heads[1])
    }

    fn enable(fixture: &mut Fixture, config_head: u32, head: u32) {
        let configuration = object_of(fixture, ZwlrOutputConfigurationV1Id::from(10));
        dispatch(fixture, configuration, 10, 0, &[config_head, head]).unwrap();
    }

    fn disable(fixture: &mut Fixture, head: u32) {
        let configuration = object_of(fixture, ZwlrOutputConfigurationV1Id::from(10));
        dispatch(fixture, configuration, 10, 1, &[head]).unwrap();
    }

    fn apply(fixture: &mut Fixture) {
        let configuration = object_of(fixture, ZwlrOutputConfigurationV1Id::from(10));
        dispatch(fixture, configuration, 10, 2, &[]).unwrap();
    }

    fn test_config(fixture: &mut Fixture) {
        let configuration = object_of(fixture, ZwlrOutputConfigurationV1Id::from(10));
        dispatch(fixture, configuration, 10, 3, &[]).unwrap();
    }

    fn enable_both(fixture: &mut Fixture) {
        let (first, second) = heads(fixture);
        enable(fixture, 11, first);
        enable(fixture, 12, second);
    }

    fn config_head(
        fixture: &mut Fixture,
        wire: u32,
        request_id: u16,
        words: &[u32],
    ) -> RequestResult {
        let object = object_of(fixture, ZwlrOutputConfigurationHeadV1Id::from(wire));
        dispatch(fixture, object, wire, request_id, words)
    }

    #[test]
    fn an_identical_configuration_succeeds() {
        let mut fixture = with_configuration(1);
        enable_both(&mut fixture);
        apply(&mut fixture);
        assert!(sent(&fixture.dispatcher, 10, 0));
        assert!(!closed(&fixture));
    }

    #[test]
    fn a_stale_serial_is_cancelled() {
        let mut fixture = with_configuration(0);
        apply(&mut fixture);
        assert!(sent(&fixture.dispatcher, 10, 2));
    }

    #[test]
    fn a_hotplug_not_yet_seen_cancels() {
        let mut fixture = with_configuration(1);
        let first = fixture.first;
        fixture.state.outputs[first].x = 5;
        enable_both(&mut fixture);
        apply(&mut fixture);
        assert_eq!(args(&fixture.dispatcher, 5, 1), vec![2]);
        assert!(sent(&fixture.dispatcher, 10, 2));
    }

    #[test]
    fn omitting_a_head_is_a_protocol_error() {
        let mut fixture = with_configuration(1);
        let (first, _) = heads(&fixture);
        enable(&mut fixture, 11, first);
        apply(&mut fixture);
        assert!(closed(&fixture));
        assert_eq!(error_code(&fixture.dispatcher), Some(2));
    }

    #[test]
    fn the_same_head_twice_is_a_protocol_error() {
        let mut fixture = with_configuration(1);
        let (first, _) = heads(&fixture);
        enable(&mut fixture, 11, first);
        disable(&mut fixture, first);
        assert!(closed(&fixture));
        assert_eq!(error_code(&fixture.dispatcher), Some(1));
    }

    #[test]
    fn a_request_after_apply_is_a_protocol_error() {
        let mut fixture = with_configuration(1);
        enable_both(&mut fixture);
        apply(&mut fixture);
        test_config(&mut fixture);
        assert!(closed(&fixture));
        assert_eq!(error_code(&fixture.dispatcher), Some(3));
    }

    #[test]
    fn config_head_errors() {
        // Each case: head 11 on DP-1, second set_* request fails with the given code.
        let check = |request_id: u16, words: &[u32], first_words: &[u32], code: u32| {
            let mut fixture = with_configuration(1);
            let (first, _) = heads(&fixture);
            enable(&mut fixture, 11, first);
            config_head(&mut fixture, 11, request_id, first_words).unwrap();
            fixture.dispatcher = Dispatcher::default();
            let _ = config_head(&mut fixture, 11, request_id, words);
            assert!(closed(&fixture), "code {code}");
            assert_eq!(error_code(&fixture.dispatcher), Some(code));
        };
        // Second set_position.
        check(2, &[1, 1], &[0, 0], 1);
        // set_mode with a mode object of the other head.
        let mut fixture = with_configuration(1);
        let (first, _) = heads(&fixture);
        enable(&mut fixture, 11, first);
        let foreign_mode = fixture.modes[1][0];
        fixture.dispatcher = Dispatcher::default();
        let _ = config_head(&mut fixture, 11, 0, &[foreign_mode]);
        assert!(closed(&fixture));
        assert_eq!(error_code(&fixture.dispatcher), Some(2));
        // set_custom_mode(0, 1080, 0), set_transform(8), set_scale(0), set_adaptive_sync(2).
        for (request_id, words, code) in
            [(1u16, vec![0u32, 1080, 0], 3u32), (3, vec![8], 4), (4, vec![0], 5), (5, vec![2], 6)]
        {
            let mut fixture = with_configuration(1);
            let (first, _) = heads(&fixture);
            enable(&mut fixture, 11, first);
            fixture.dispatcher = Dispatcher::default();
            let _ = config_head(&mut fixture, 11, request_id, &words);
            assert!(closed(&fixture), "code {code}");
            assert_eq!(error_code(&fixture.dispatcher), Some(code));
        }
    }

    #[test]
    fn a_position_change_succeeds() {
        let mut fixture = with_configuration(1);
        enable_both(&mut fixture);
        config_head(&mut fixture, 11, 2, &[100, 0]).unwrap();
        fixture.dispatcher = Dispatcher::default();
        apply(&mut fixture);
        assert!(sent(&fixture.dispatcher, 10, 0));
        assert!(!closed(&fixture));
        let first = fixture.first;
        assert_eq!(fixture.state.outputs[first].x, 100);
    }

    #[test]
    fn destroy_deletes_the_configuration_heads() {
        let mut fixture = with_configuration(1);
        enable_both(&mut fixture);
        let configuration = object_of(&fixture, ZwlrOutputConfigurationV1Id::from(10));
        dispatch(&mut fixture, configuration, 10, 4, &[]).unwrap();
        assert!(!fixture
            .client
            .contains_object(ZwlrOutputConfigurationV1Id::from(10), &fixture.state));
        assert!(!fixture
            .client
            .contains_object(ZwlrOutputConfigurationHeadV1Id::from(11), &fixture.state));
        assert!(!fixture
            .client
            .contains_object(ZwlrOutputConfigurationHeadV1Id::from(12), &fixture.state));
    }

    #[test]
    fn test_never_changes_state() {
        let mut fixture = with_configuration(1);
        enable_both(&mut fixture);
        let before = fixture.state.outputs[fixture.first].management.clone();
        let position =
            (fixture.state.outputs[fixture.first].x, fixture.state.outputs[fixture.first].y);
        test_config(&mut fixture);
        assert!(sent(&fixture.dispatcher, 10, 0));
        assert_eq!(fixture.state.outputs[fixture.first].management, before);
        assert_eq!(
            (fixture.state.outputs[fixture.first].x, fixture.state.outputs[fixture.first].y),
            position
        );
    }

    #[test]
    fn a_mode_of_another_head_on_the_same_output_is_invalid() {
        let mut fixture = with_configuration(1);
        bind_manager(&mut fixture, 6);
        let other = heads_of(&fixture.dispatcher, 6);
        enable(&mut fixture, 11, other[0]);
        // Manager 5's DP-1 mode: same output as the config head, but another head.
        let own_mode = fixture.modes[0][0];
        fixture.dispatcher = Dispatcher::default();
        let _ = config_head(&mut fixture, 11, 0, &[own_mode]);
        assert!(closed(&fixture));
        assert_eq!(error_code(&fixture.dispatcher), Some(2));
    }

    #[test]
    fn a_head_of_another_manager_is_ignored() {
        let mut fixture = with_configuration(1);
        bind_manager(&mut fixture, 6);
        let other = heads_of(&fixture.dispatcher, 6);
        let (own_first, own_second) = heads(&fixture);
        assert!(!other.is_empty());
        let _ = own_first;
        enable(&mut fixture, 11, other[0]);
        enable(&mut fixture, 12, own_second);
        apply(&mut fixture);
        assert!(closed(&fixture));
        assert_eq!(error_code(&fixture.dispatcher), Some(2));
    }

    #[test]
    fn the_output_manager_global_is_advertised_at_version_four() {
        let mut globals = crate::globals::Globals::new();
        globals.initialize();
        assert!(globals.contains_interface("zwlr_output_manager_v1"));
        assert_eq!(ZwlrOutputManagerV1Global.interface(), ("zwlr_output_manager_v1", 4));
    }

    #[test]
    fn sandboxed_clients_do_not_see_the_output_manager() {
        let class = crate::globals::ClientClass { xwayland: false, sandboxed: true };
        assert!(!class.may_see(&*ZwlrOutputManagerV1Global::new()));
    }
}
