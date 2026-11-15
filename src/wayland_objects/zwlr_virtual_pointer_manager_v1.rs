//! `zwlr_virtual_pointer_manager_v1`.
//!
//! Hidden from sandboxed clients. Advertised to every other client;
//! [`State::client_allows_virtual_pointer`] is the gate, and today it returns
//! true. The protocol has no refusal error, so a refused client gets inert
//! virtual pointers.

use crate::{
    clients::{Client, ClientDispatcher, RawRequest},
    globals::Global,
    object::{Object, Parser, RequestResult},
    protocol_generated::{
        wl_display, zwlr_virtual_pointer_manager_v1, Constants, NewId, WaylandId, WlOutputId,
        WlSeatId, ZwlrVirtualPointerManagerV1Id, ZwlrVirtualPointerV1Id,
    },
    seats::SeatId,
    state::{GrabbedObject, State},
    wayland_objects::{wl_display::WlDisplay, zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1},
};

#[derive(Debug)]
pub struct ZwlrVirtualPointerManagerV1Global;

impl ZwlrVirtualPointerManagerV1Global {
    pub fn new() -> Box<dyn Global> {
        Box::new(Self)
    }
}

impl Global for ZwlrVirtualPointerManagerV1Global {
    fn interface(&self) -> (&'static str, u32) {
        (
            ZwlrVirtualPointerManagerV1::INTERFACE_NAME,
            ZwlrVirtualPointerManagerV1::INTERFACE_VERSION,
        )
    }

    fn bind(
        &mut self,
        client: &mut Client,
        state: &mut State,
        id: NewId,
        version: u32,
        _dispatcher: &mut ClientDispatcher,
    ) {
        let allowed = state.client_allows_virtual_pointer(client);
        if !allowed {
            log::warn!(
                "client {:?} may not inject pointer input; its virtual pointers are inert",
                client.client_id()
            );
        }
        let _ = client.insert_object(
            state,
            ZwlrVirtualPointerManagerV1::new(
                ZwlrVirtualPointerManagerV1Id::from(id),
                version,
                allowed,
            ),
        );
    }
}

#[derive(Debug)]
pub struct ZwlrVirtualPointerManagerV1 {
    id: ZwlrVirtualPointerManagerV1Id,
    version: u32,
    allowed: bool,
}

impl ZwlrVirtualPointerManagerV1 {
    pub fn new(id: ZwlrVirtualPointerManagerV1Id, version: u32, allowed: bool) -> Self {
        Self { id, version, allowed }
    }

    fn create(
        &self,
        client: &mut Client,
        state: &mut State,
        seat: WlSeatId,
        output: Option<WlOutputId>,
        id: ZwlrVirtualPointerV1Id,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        let seat_id = match seat.to_opt() {
            Some(seat) => {
                let seat = client.resolve_or_disconnect(seat, state, dispatcher)?;
                seat.try_ref(state)
                    .map(|seat| seat.seat())
                    .unwrap_or(SeatId::TOMBSTONE)
            }
            None => SeatId::SEAT0,
        };
        let output_id = match output {
            Some(output) => client
                .resolve_or_disconnect(output, state, dispatcher)?
                .rref(state)
                .output_id(),
            None => None,
        };
        let _ = client.insert_object(
            state,
            ZwlrVirtualPointerV1::new(id, output_id, !self.allowed).on_seat(seat_id),
        );
        if self.allowed {
            crate::seats::note_virtual_pointer(state, dispatcher, seat_id, true);
        }
        Ok(())
    }
}

impl Object for ZwlrVirtualPointerManagerV1 {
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
        use zwlr_virtual_pointer_manager_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            CreateVirtualPointer { seat, id } => {
                self.create(client, state, seat, None, id, dispatcher)?;
            }
            CreateVirtualPointerWithOutput { seat, output, id } => {
                if self.version
                    < zwlr_virtual_pointer_manager_v1::CREATE_VIRTUAL_POINTER_WITH_OUTPUT_SINCE
                {
                    client.protocol_violation_disconnect(
                        dispatcher,
                        self.id.into(),
                        wl_display::Error::InvalidMethod as u32,
                        "zwlr_virtual_pointer_manager_v1.create_virtual_pointer_with_output requires version >= 2",
                    );
                    return Ok(());
                }
                self.create(client, state, seat, output.to_opt(), id, dispatcher)?;
            }
            Destroy => {
                client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use crate::{
        clients::{Arguments, Client, ClientId, ClientManagerAction, RawRequest},
        globals::Global,
        io_uring::model::IoUringAction,
        object::{Object, RequestResult},
        protocol_generated::{
            wl_display, Constants, NewId, WlSeatId, ZwlrVirtualPointerManagerV1Id,
            ZwlrVirtualPointerV1Id,
        },
        runner::Dispatcher,
        state::State,
        test_support::{state_for_tests, test_client_and_dispatcher},
        wayland_objects::wl_seat::WlSeat,
    };

    use super::{ZwlrVirtualPointerManagerV1, ZwlrVirtualPointerManagerV1Global};

    /// Client 2 with a `wl_seat` at 4 and a manager of `version` at 6.
    fn manager(version: u32) -> (State, Dispatcher, Client) {
        let mut state = state_for_tests();
        let mut client = Client::new_for_tests(ClientId::from_raw(2));
        let _ = client.insert_object(&mut state, WlSeat::new(WlSeatId::from(4)));
        let _ = client.insert_object(
            &mut state,
            ZwlrVirtualPointerManagerV1::new(ZwlrVirtualPointerManagerV1Id::from(6), version, true),
        );
        (state, Dispatcher::default(), client)
    }

    fn call(
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut Dispatcher,
        wire_id: u32,
        request_id: u16,
        words: &[u32],
    ) -> RequestResult {
        let object = client
            .object_id_for_wayland(wire_id)
            .unwrap_or_else(|| panic!("missing object {wire_id}"));
        let request = RawRequest {
            object_id: wire_id,
            request_id,
            arguments: Arguments::from_words(VecDeque::from(words.to_vec())),
            fds: None,
        };
        let mut client_dispatcher = client.test_dispatcher(dispatcher);
        client_dispatcher.set_requester_object_id_for_tests(wire_id.into());
        state
            .objects
            .grab(object)
            .on(client, state, request, &mut client_dispatcher)
    }

    fn closed(dispatcher: &Dispatcher, client: ClientId) -> bool {
        dispatcher.test_has_queued_action(|action: &ClientManagerAction| {
            matches!(action, ClientManagerAction::Close { id } if *id == client)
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

    fn error_code(dispatcher: &Dispatcher) -> Option<u32> {
        events(dispatcher, 1)
            .into_iter()
            .find_map(|(opcode, args)| (opcode == 0 && args.len() >= 2).then_some(args[1]))
    }

    #[test]
    fn the_global_is_advertised() {
        let mut globals = crate::globals::Globals::new();
        globals.initialize();
        assert!(globals.contains_interface(ZwlrVirtualPointerManagerV1::INTERFACE_NAME));
    }

    #[test]
    fn the_manager_binds_at_version_two_and_is_hidden_from_sandboxes() {
        assert_eq!(
            ZwlrVirtualPointerManagerV1Global.interface(),
            ("zwlr_virtual_pointer_manager_v1", 2)
        );
        assert!(!crate::security_context::sandbox_may_see(
            ZwlrVirtualPointerManagerV1::INTERFACE_NAME
        ));

        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(1);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        ZwlrVirtualPointerManagerV1Global.bind(
            &mut client,
            &mut state,
            NewId::from(6),
            2,
            &mut client_dispatcher,
        );
        assert!(client.contains_object(ZwlrVirtualPointerManagerV1Id::from(6), &state));
    }

    #[test]
    fn null_seat_and_output_are_accepted() {
        let (mut state, mut dispatcher, mut client) = manager(2);
        call(&mut client, &mut state, &mut dispatcher, 6, 2, &[0, 0, 42]).unwrap();
        assert!(client.contains_object(ZwlrVirtualPointerV1Id::from(42), &state));
        assert!(!closed(&dispatcher, ClientId::from_raw(2)));
    }

    #[test]
    fn create_with_output_needs_version_two() {
        let (mut state, mut dispatcher, mut client) = manager(1);
        let _ = call(&mut client, &mut state, &mut dispatcher, 6, 2, &[0, 0, 42]);
        assert!(closed(&dispatcher, ClientId::from_raw(2)));
        assert_eq!(error_code(&dispatcher), Some(wl_display::Error::InvalidMethod as u32));
    }

    #[test]
    fn an_unknown_output_disconnects() {
        let (mut state, mut dispatcher, mut client) = manager(2);
        let _ = call(&mut client, &mut state, &mut dispatcher, 6, 2, &[0, 99, 42]);
        assert!(closed(&dispatcher, ClientId::from_raw(2)));
    }

    #[test]
    fn destroying_the_manager_keeps_its_pointers() {
        let (mut state, mut dispatcher, mut client) = manager(2);
        call(&mut client, &mut state, &mut dispatcher, 6, 0, &[0, 40]).unwrap();
        call(&mut client, &mut state, &mut dispatcher, 6, 1, &[]).unwrap();
        assert!(!client.contains_object(ZwlrVirtualPointerManagerV1Id::from(6), &state));
        assert!(client.contains_object(ZwlrVirtualPointerV1Id::from(40), &state));
    }
}
