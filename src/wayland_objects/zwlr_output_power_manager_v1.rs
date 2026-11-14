use crate::{
    clients::{Client, ClientDispatcher, RawRequest},
    globals::Global,
    object::{Object, Parser, RequestResult},
    protocol_generated::{
        zwlr_output_power_manager_v1, Constants, NewId, WaylandId, WlOutputId,
        ZwlrOutputPowerManagerV1Id, ZwlrOutputPowerV1Id,
    },
    state::{GrabbedObject, State},
    wayland_objects::{wl_display::WlDisplay, zwlr_output_power_v1::ZwlrOutputPowerV1},
};

/// Version 1, hidden from sandboxed clients (not in `SANDBOX_ALLOWED_INTERFACES`).
#[derive(Debug)]
pub struct ZwlrOutputPowerManagerV1Global;

impl ZwlrOutputPowerManagerV1Global {
    pub fn new() -> Box<dyn Global> {
        Box::new(Self)
    }
}

impl Global for ZwlrOutputPowerManagerV1Global {
    fn interface(&self) -> (&'static str, u32) {
        (ZwlrOutputPowerManagerV1::INTERFACE_NAME, ZwlrOutputPowerManagerV1::INTERFACE_VERSION)
    }

    fn bind(
        &mut self,
        client: &mut Client,
        state: &mut State,
        id: NewId,
        _version: u32,
        _dispatcher: &mut ClientDispatcher,
    ) {
        client.insert_object(
            state,
            ZwlrOutputPowerManagerV1 { id: ZwlrOutputPowerManagerV1Id::from(id) },
        );
    }
}

#[derive(Debug)]
pub struct ZwlrOutputPowerManagerV1 {
    pub(crate) id: ZwlrOutputPowerManagerV1Id,
}

impl ZwlrOutputPowerManagerV1 {
    /// `failed` at once for a removed or disabled output, else the current `mode`.
    fn get_output_power(
        &self,
        client: &mut Client,
        state: &mut State,
        id: ZwlrOutputPowerV1Id,
        output: WlOutputId,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        let output = client.resolve_or_disconnect(output, state, dispatcher)?;
        let output_id = output.rref(state).output_id().filter(|output_id| {
            state
                .outputs
                .try_get(*output_id)
                .is_some_and(|output| output.enabled)
        });
        let powered = output_id.is_some_and(|output_id| state.output_powered(output_id));
        let (control, _) = client.insert_object(state, ZwlrOutputPowerV1::new(id, output_id));
        let control = control.rref(state);
        if output_id.is_some() {
            control.send_mode(powered, dispatcher);
        } else {
            control.send_failed(dispatcher);
        }
        Ok(())
    }
}

impl Object for ZwlrOutputPowerManagerV1 {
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
        use zwlr_output_power_manager_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Destroy => client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into()),
            GetOutputPower { id, output } => {
                self.get_output_power(client, state, id, output, dispatcher)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use crate::{
        clients::{Arguments, Client, ClientAction, ClientId, ClientManagerAction, RawRequest},
        globals::{Global, Globals},
        io_uring::model::IoUringAction,
        object::{Object, RequestResult},
        protocol_generated::{
            wl_display, Constants, NewId, WlOutputId, ZwlrOutputPowerManagerV1Id,
            ZwlrOutputPowerV1Id,
        },
        runner::{Dispatcher, Model},
        state::{OutputId, State},
        test_support::{state_for_tests, test_client_and_dispatcher, test_output_drm1},
        wayland_objects::{
            wl_output::WlOutput,
            zwlr_output_power_manager_v1::{
                ZwlrOutputPowerManagerV1, ZwlrOutputPowerManagerV1Global,
            },
        },
    };

    struct Fixture {
        state: State,
        dispatcher: Dispatcher,
        client: Client,
        output_id: OutputId,
    }

    fn new_fixture() -> Fixture {
        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output_drm1(0, 0, 800, 600));
        let (mut client, mut dispatcher) = test_client_and_dispatcher(1);
        let _ = client.insert_object(&mut state, WlOutput::new(WlOutputId::from(5), output_id, 4));
        let _ = client.insert_object(
            &mut state,
            ZwlrOutputPowerManagerV1 { id: ZwlrOutputPowerManagerV1Id::from(6) },
        );
        let _ = &mut dispatcher;
        Fixture { state, dispatcher, client, output_id }
    }

    fn call(f: &mut Fixture, wire_id: u32, request_id: u16, words: &[u32]) -> RequestResult {
        let object = f
            .client
            .object_id_for_wayland(wire_id)
            .unwrap_or_else(|| panic!("missing object {wire_id}"));
        let request = RawRequest {
            object_id: wire_id,
            request_id,
            arguments: Arguments::from_words(VecDeque::from(words.to_vec())),
            fds: None,
        };
        let mut client_dispatcher = f.client.test_dispatcher(&mut f.dispatcher);
        client_dispatcher.set_requester_object_id_for_tests(wire_id.into());
        f.state.objects.grab(object).on(
            &mut f.client,
            &mut f.state,
            request,
            &mut client_dispatcher,
        )
    }

    /// `get_output_power` with control id `id` for the output (wl_output 5).
    fn get(f: &mut Fixture, id: u32) -> RequestResult {
        call(f, 6, 0, &[id, 5])
    }

    fn set_mode(f: &mut Fixture, id: u32, mode: u32) -> RequestResult {
        call(f, id, 0, &[mode])
    }

    fn closed(dispatcher: &Dispatcher) -> bool {
        dispatcher.test_has_queued_action(|action: &ClientManagerAction| {
            matches!(action, ClientManagerAction::Close { id } if *id == ClientId::from_raw(1))
        })
    }

    fn events(dispatcher: &Dispatcher, object: u32) -> Vec<(u32, Vec<u32>)> {
        let mut events = Vec::new();
        dispatcher.test_for_each_queued_action::<IoUringAction>(|action| {
            if let IoUringAction::Sendmsg { buffer, .. } = action {
                if buffer.len() >= 8
                    && u32::from_ne_bytes(buffer[0..4].try_into().unwrap()) == object
                {
                    let opcode = u32::from_ne_bytes(buffer[4..8].try_into().unwrap()) & 0xffff;
                    let mut args = Vec::new();
                    let mut offset = 8;
                    while offset + 4 <= buffer.len() {
                        args.push(u32::from_ne_bytes(
                            buffer[offset..offset + 4].try_into().unwrap(),
                        ));
                        offset += 4;
                    }
                    events.push((opcode, args));
                }
            }
        });
        events
    }

    /// Mode values sent to control `id` (opcode 0 events).
    fn modes(f: &Fixture, id: u32) -> Vec<u32> {
        events(&f.dispatcher, id)
            .into_iter()
            .filter(|(opcode, _)| *opcode == 0)
            .map(|(_, args)| args[0])
            .collect()
    }

    fn fail_events(f: &Fixture, id: u32) -> usize {
        events(&f.dispatcher, id)
            .into_iter()
            .filter(|(opcode, _)| *opcode == 1)
            .count()
    }

    fn error_code(dispatcher: &Dispatcher) -> Option<u32> {
        events(dispatcher, 1)
            .into_iter()
            .find_map(|(opcode, args)| (opcode == 0 && args.len() >= 2).then_some(args[1]))
    }

    #[test]
    fn the_power_global_is_advertised_at_version_one_and_hidden_from_sandboxes() {
        let mut globals = Globals::new();
        globals.initialize();
        assert!(globals.contains_interface("zwlr_output_power_manager_v1"));
        assert_eq!(ZwlrOutputPowerManagerV1Global.interface(), ("zwlr_output_power_manager_v1", 1));
        assert!(!crate::security_context::sandbox_may_see("zwlr_output_power_manager_v1"));
    }

    #[test]
    fn get_output_power_sends_the_current_mode() {
        let mut f = new_fixture();
        get(&mut f, 7).unwrap();
        assert_eq!(modes(&f, 7), vec![1]);
        f.state.outputs.get_mut(f.output_id).powered = false;
        get(&mut f, 8).unwrap();
        assert_eq!(modes(&f, 8), vec![0]);
    }

    #[test]
    fn set_mode_off_turns_the_output_off_and_broadcasts() {
        let mut f = new_fixture();
        get(&mut f, 7).unwrap();
        set_mode(&mut f, 7, 0).unwrap();
        assert!(!f.state.output_powered(f.output_id));
        assert!(f
            .dispatcher
            .test_has_queued_action(|action: &ClientManagerAction| {
                matches!(
                    action,
                    ClientManagerAction::OutputPowerChanged { output_id, powered: false }
                        if *output_id == f.output_id
                )
            }));
        assert!(f
            .dispatcher
            .test_has_queued_action_for::<crate::drm::DrmAction, OutputId>(
                f.output_id,
                |action| matches!(action, crate::drm::DrmAction::SyncPower)
            ));
        assert!(!closed(&f.dispatcher));
    }

    #[test]
    fn set_mode_to_the_current_mode_answers_this_control() {
        let mut f = new_fixture();
        get(&mut f, 7).unwrap();
        set_mode(&mut f, 7, 1).unwrap();
        assert_eq!(modes(&f, 7), vec![1, 1]);
        assert!(!f
            .dispatcher
            .test_has_queued_action(|action: &ClientManagerAction| {
                matches!(action, ClientManagerAction::OutputPowerChanged { .. })
            }));
    }

    #[test]
    fn an_invalid_mode_is_a_protocol_error() {
        let mut f = new_fixture();
        get(&mut f, 7).unwrap();
        let _ = set_mode(&mut f, 7, 2);
        assert_eq!(error_code(&f.dispatcher), Some(zwlr_output_power_v1_invalid_mode()));
        assert!(closed(&f.dispatcher));
    }

    fn zwlr_output_power_v1_invalid_mode() -> u32 {
        crate::protocol_generated::zwlr_output_power_v1::Error::InvalidMode as u32
    }

    #[test]
    fn a_removed_wl_output_gives_an_inert_control() {
        let mut f = new_fixture();
        let wl_output = f
            .client
            .resolve(WlOutputId::from(5), &f.state)
            .expect("wl_output 5 exists");
        wl_output.ref_mut(&mut f.state).mark_removed();
        get(&mut f, 7).unwrap();
        assert_eq!(fail_events(&f, 7), 1);
        set_mode(&mut f, 7, 0).unwrap();
        assert!(f.state.output_powered(f.output_id));
        assert!(!closed(&f.dispatcher));
    }

    #[test]
    fn every_control_of_the_output_gets_the_carried_mode() {
        let mut f = new_fixture();
        get(&mut f, 7).unwrap();
        get(&mut f, 8).unwrap();
        let output_id = f.output_id;
        for powered in [false, true] {
            let mut dispatcher = std::mem::take(&mut f.dispatcher);
            f.client
                .process(
                    &mut f.state,
                    ClientAction::OutputPowerChanged { output_id, powered },
                    &mut dispatcher,
                )
                .unwrap();
            f.dispatcher = dispatcher;
        }
        assert_eq!(modes(&f, 7), vec![1, 0, 1]);
        assert_eq!(modes(&f, 8), vec![1, 0, 1]);
        assert!(f.state.output_powered(output_id));
    }

    #[test]
    fn failing_the_controls_of_an_output_sends_failed_once() {
        let mut f = new_fixture();
        get(&mut f, 7).unwrap();
        let output_id = f.output_id;
        {
            let mut client_dispatcher = f.client.test_dispatcher(&mut f.dispatcher);
            f.client
                .fail_output_power_for_output(&mut f.state, &mut client_dispatcher, output_id);
        }
        assert_eq!(fail_events(&f, 7), 1);
        {
            let mut client_dispatcher = f.client.test_dispatcher(&mut f.dispatcher);
            f.client
                .fail_output_power_for_output(&mut f.state, &mut client_dispatcher, output_id);
        }
        assert_eq!(fail_events(&f, 7), 1);
        set_mode(&mut f, 7, 0).unwrap();
        assert!(f.state.output_powered(output_id));
    }

    #[test]
    fn output_removed_fails_the_controls() {
        let mut f = new_fixture();
        get(&mut f, 7).unwrap();
        let output_id = f.output_id;
        let mut dispatcher = std::mem::take(&mut f.dispatcher);
        f.client
            .process(&mut f.state, ClientAction::OutputRemoved { output_id }, &mut dispatcher)
            .unwrap();
        f.dispatcher = dispatcher;
        assert_eq!(fail_events(&f, 7), 1);
    }

    #[test]
    fn destroy_deletes_the_control_and_the_manager_leaves_controls() {
        let mut f = new_fixture();
        get(&mut f, 7).unwrap();
        call(&mut f, 6, 1, &[]).unwrap();
        assert!(!f
            .client
            .contains_object(ZwlrOutputPowerManagerV1Id::from(6), &f.state));
        set_mode(&mut f, 7, 0).unwrap();
        assert!(!f.state.output_powered(f.output_id));
        call(&mut f, 7, 1, &[]).unwrap();
        assert!(!f
            .client
            .contains_object(ZwlrOutputPowerV1Id::from(7), &f.state));
    }
}
