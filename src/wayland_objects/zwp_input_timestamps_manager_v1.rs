use crate::{
    clients::{Client, ClientDispatcher, RawRequest},
    globals::Global,
    object::{Object, Parser, RequestResult},
    protocol_generated::{
        zwp_input_timestamps_manager_v1, Constants, NewId, WaylandId, WlKeyboardId, WlPointerId,
        WlTouchId, ZwpInputTimestampsManagerV1Id, ZwpInputTimestampsV1Id,
    },
    state::{GrabbedObject, State},
    wayland_objects::{
        wl_display::WlDisplay,
        zwp_input_timestamps_v1::{TimestampsTarget, ZwpInputTimestampsV1},
    },
};

#[derive(Debug)]
pub struct ZwpInputTimestampsManagerV1Global;

impl ZwpInputTimestampsManagerV1Global {
    pub fn new() -> Box<dyn Global> {
        Box::new(Self)
    }
}

impl Global for ZwpInputTimestampsManagerV1Global {
    fn interface(&self) -> (&'static str, u32) {
        (
            ZwpInputTimestampsManagerV1::INTERFACE_NAME,
            ZwpInputTimestampsManagerV1::INTERFACE_VERSION,
        )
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
            ZwpInputTimestampsManagerV1 { id: ZwpInputTimestampsManagerV1Id::from(id) },
        );
    }
}

#[derive(Debug)]
pub struct ZwpInputTimestampsManagerV1 {
    id: ZwpInputTimestampsManagerV1Id,
}

impl Object for ZwpInputTimestampsManagerV1 {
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
        use zwp_input_timestamps_manager_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
            }
            GetKeyboardTimestamps { id, keyboard } => {
                let keyboard = client.resolve_or_disconnect(
                    WlKeyboardId::from(keyboard),
                    state,
                    dispatcher,
                )?;
                let (stamps, _) = client.insert_object(
                    state,
                    ZwpInputTimestampsV1::new(
                        ZwpInputTimestampsV1Id::from(id),
                        TimestampsTarget::Keyboard(keyboard),
                    ),
                );
                if let Some(seat) = crate::seats::seat_of_wl_keyboard(state, keyboard) {
                    state.seats[seat]
                        .input_timestamps
                        .add_keyboard(keyboard, stamps);
                }
            }
            GetPointerTimestamps { id, pointer } => {
                let pointer =
                    client.resolve_or_disconnect(WlPointerId::from(pointer), state, dispatcher)?;
                let (stamps, _) = client.insert_object(
                    state,
                    ZwpInputTimestampsV1::new(
                        ZwpInputTimestampsV1Id::from(id),
                        TimestampsTarget::Pointer(pointer),
                    ),
                );
                if let Some(seat) = crate::seats::seat_of_wl_pointer(state, pointer) {
                    state.seats[seat]
                        .input_timestamps
                        .add_pointer(pointer, stamps);
                }
            }
            GetTouchTimestamps { id, touch } => {
                // tema's wl_touch is inert: the object is valid and never sends.
                let _touch =
                    client.resolve_or_disconnect(WlTouchId::from(touch), state, dispatcher)?;
                client.insert_object(
                    state,
                    ZwpInputTimestampsV1::new(
                        ZwpInputTimestampsV1Id::from(id),
                        TimestampsTarget::Touch,
                    ),
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use crate::{
        clients::{Arguments, Client, ClientId, ClientManagerAction, RawRequest, Resolved},
        globals::{Global, Globals},
        object::{Object, RequestResult},
        protocol_generated::{
            Constants, NewId, WlKeyboardId, WlPointerId, WlTouchId, ZwpInputTimestampsManagerV1Id,
            ZwpInputTimestampsV1Id,
        },
        runner::Dispatcher,
        state::{ObjectId, State},
        test_support::{state_for_tests, test_client_and_dispatcher},
        wayland_objects::{
            wl_keyboard::WlKeyboard,
            wl_pointer::WlPointer,
            wl_touch::WlTouch,
            zwp_input_timestamps_v1::{TimestampsTarget, ZwpInputTimestampsV1},
        },
    };

    use super::{ZwpInputTimestampsManagerV1, ZwpInputTimestampsManagerV1Global};

    struct Fixture {
        state: State,
        client: Client,
        dispatcher: Dispatcher,
        keyboard: Resolved<WlKeyboardId>,
        pointer: Resolved<WlPointerId>,
        manager: Resolved<ZwpInputTimestampsManagerV1Id>,
    }

    /// Client 1: wl_keyboard 5, wl_pointer 6 (v9), wl_touch 7 (v9), manager 8.
    fn new_fixture() -> Fixture {
        let mut state = state_for_tests();
        let (mut client, dispatcher) = test_client_and_dispatcher(1);
        let (keyboard, _) =
            client.insert_object(&mut state, WlKeyboard::new(WlKeyboardId::from(5)));
        let (pointer, _) =
            client.insert_object(&mut state, WlPointer::new(WlPointerId::from(6), 9));
        client.insert_object(&mut state, WlTouch::new(WlTouchId::from(7), 9));
        state.seats.seat0.register_keyboard(keyboard);
        state.seats.seat0.register_pointer(pointer);
        let (manager, _) = client.insert_object(
            &mut state,
            ZwpInputTimestampsManagerV1 { id: ZwpInputTimestampsManagerV1Id::from(8) },
        );
        Fixture { state, client, dispatcher, keyboard, pointer, manager }
    }

    fn dispatch(
        fixture: &mut Fixture,
        object: ObjectId,
        wire_id: u32,
        request_id: u16,
        words: &[u32],
    ) -> RequestResult {
        let request = RawRequest {
            object_id: wire_id,
            request_id,
            arguments: Arguments::from_words(VecDeque::from(words.to_vec())),
            fds: None,
        };
        let mut client_dispatcher = fixture.client.test_dispatcher(&mut fixture.dispatcher);
        client_dispatcher.set_requester_object_id_for_tests(wire_id.into());
        fixture.state.objects.grab(object).on(
            &mut fixture.client,
            &mut fixture.state,
            request,
            &mut client_dispatcher,
        )
    }

    /// opcode 1 keyboard, 2 pointer, 3 touch; `target` is the wire id.
    fn subscribe(fixture: &mut Fixture, opcode: u16, id: u32, target: u32) -> RequestResult {
        let manager = fixture.manager.object_id();
        dispatch(fixture, manager, 8, opcode, &[id, target])
    }

    fn stamps(fixture: &Fixture, id: u32) -> Resolved<ZwpInputTimestampsV1Id> {
        fixture
            .client
            .resolve(ZwpInputTimestampsV1Id::from(id), &fixture.state)
            .expect("timestamps object")
    }

    fn closed(fixture: &Fixture) -> bool {
        fixture.dispatcher.test_has_queued_action(|action: &ClientManagerAction| {
            matches!(action, ClientManagerAction::Close { id } if *id == ClientId::from_raw(1))
        })
    }

    #[test]
    fn the_timestamps_global_is_advertised_at_version_one() {
        let mut globals = Globals::new();
        globals.initialize();
        assert!(globals.contains_interface(ZwpInputTimestampsManagerV1::INTERFACE_NAME));
        assert_eq!(ZwpInputTimestampsManagerV1::INTERFACE_VERSION, 1);
    }

    #[test]
    fn binding_creates_the_manager() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(1);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let mut global = ZwpInputTimestampsManagerV1Global;
        global.bind(&mut client, &mut state, NewId::from(6), 1, &mut client_dispatcher);
        assert!(client.contains_object(ZwpInputTimestampsManagerV1Id::from(6), &state));
        assert_eq!(
            ZwpInputTimestampsManagerV1Global.interface(),
            ("zwp_input_timestamps_manager_v1", 1)
        );
    }

    #[test]
    fn keyboard_and_pointer_subscriptions_are_registered_on_their_object() {
        let mut f = new_fixture();
        subscribe(&mut f, 1, 20, 5).unwrap();
        subscribe(&mut f, 2, 21, 6).unwrap();
        subscribe(&mut f, 2, 22, 6).unwrap();
        let (s20, s21, s22) = (stamps(&f, 20), stamps(&f, 21), stamps(&f, 22));
        assert_eq!(
            f.state
                .seats
                .seat0
                .input_timestamps
                .for_keyboard(f.keyboard),
            &[s20]
        );
        assert_eq!(f.state.seats.seat0.input_timestamps.for_pointer(f.pointer), &[s21, s22]);
        assert_eq!(s20.rref(&f.state).target(), TimestampsTarget::Keyboard(f.keyboard));
        assert_eq!(s21.rref(&f.state).target(), TimestampsTarget::Pointer(f.pointer));
        assert!(!closed(&f));
    }

    #[test]
    fn a_touch_subscription_is_valid_and_never_registered() {
        let mut f = new_fixture();
        subscribe(&mut f, 3, 22, 7).unwrap();
        assert_eq!(stamps(&f, 22).rref(&f.state).target(), TimestampsTarget::Touch);
        assert!(f.state.seats.seat0.input_timestamps.is_empty());
        let object = stamps(&f, 22).object_id();
        dispatch(&mut f, object, 22, 0, &[]).unwrap();
        assert!(!f
            .client
            .contains_object(ZwpInputTimestampsV1Id::from(22), &f.state));
        assert!(!closed(&f));
    }

    #[test]
    fn an_unknown_input_object_disconnects_without_an_object() {
        for opcode in [1, 2, 3] {
            let mut f = new_fixture();
            assert!(subscribe(&mut f, opcode, 20, 99).is_err());
            assert!(!f
                .client
                .contains_object(ZwpInputTimestampsV1Id::from(20), &f.state));
            assert!(f.state.seats.seat0.input_timestamps.is_empty());
            assert!(closed(&f));
        }
    }

    #[test]
    fn destroy_unregisters_the_subscription() {
        let mut f = new_fixture();
        subscribe(&mut f, 2, 21, 6).unwrap();
        let object = stamps(&f, 21).object_id();
        dispatch(&mut f, object, 21, 0, &[]).unwrap();
        assert!(!f
            .client
            .contains_object(ZwpInputTimestampsV1Id::from(21), &f.state));
        assert!(f.state.seats.seat0.input_timestamps.is_empty());
        assert!(!closed(&f));
    }

    #[test]
    fn releasing_the_pointer_or_keyboard_leaves_an_inert_object() {
        let mut f = new_fixture();
        subscribe(&mut f, 1, 20, 5).unwrap();
        subscribe(&mut f, 2, 21, 6).unwrap();
        let pointer = f.pointer.object_id();
        dispatch(&mut f, pointer, 6, 1, &[]).unwrap(); // wl_pointer.release
        let keyboard = f.keyboard.object_id();
        dispatch(&mut f, keyboard, 5, 0, &[]).unwrap(); // wl_keyboard.release
        assert!(f.state.seats.seat0.input_timestamps.is_empty());
        assert!(f
            .client
            .contains_object(ZwpInputTimestampsV1Id::from(20), &f.state));
        assert!(f
            .client
            .contains_object(ZwpInputTimestampsV1Id::from(21), &f.state));
        for id in [20, 21] {
            let object = stamps(&f, id).object_id();
            dispatch(&mut f, object, id, 0, &[]).unwrap();
            assert!(!f
                .client
                .contains_object(ZwpInputTimestampsV1Id::from(id), &f.state));
        }
        assert!(!closed(&f));
    }

    #[test]
    fn destroying_the_manager_keeps_the_subscriptions() {
        let mut f = new_fixture();
        subscribe(&mut f, 2, 21, 6).unwrap();
        let manager = f.manager.object_id();
        dispatch(&mut f, manager, 8, 0, &[]).unwrap();
        assert!(!f
            .client
            .contains_object(ZwpInputTimestampsManagerV1Id::from(8), &f.state));
        assert_eq!(
            f.state
                .seats
                .seat0
                .input_timestamps
                .for_pointer(f.pointer)
                .len(),
            1
        );
        assert!(!closed(&f));
    }

    #[test]
    fn client_disconnect_forgets_every_subscription() {
        let mut f = new_fixture();
        subscribe(&mut f, 1, 20, 5).unwrap();
        subscribe(&mut f, 2, 21, 6).unwrap();
        {
            let object = stamps(&f, 21).object_id();
            let mut stamps = f
                .state
                .objects
                .try_grab_object::<ZwpInputTimestampsV1>(object)
                .unwrap();
            let mut client_dispatcher = f.client.test_dispatcher(&mut f.dispatcher);
            stamps.on_client_disconnect(&mut f.client, &mut f.state, &mut client_dispatcher);
        }
        assert!(f
            .state
            .seats
            .seat0
            .input_timestamps
            .for_pointer(f.pointer)
            .is_empty());
        assert_eq!(
            f.state
                .seats
                .seat0
                .input_timestamps
                .for_keyboard(f.keyboard)
                .len(),
            1
        );
        let _ = f.state.seats.seat0.remove_client(ClientId::from_raw(1));
        assert!(f.state.seats.seat0.input_timestamps.is_empty());
    }
}
