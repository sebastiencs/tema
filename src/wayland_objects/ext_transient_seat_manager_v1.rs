//! `ext_transient_seat_manager_v1`: remote-desktop servers (wayvnc) create a
//! seat per remote user and drive it with virtual pointers and keyboards bound
//! to its `wl_seat`. Hidden from sandboxed clients, like the seat's `wl_seat`.
//! [`State::client_allows_transient_seat`] is the gate. Limits and naming:
//! `seats::create_transient_seat`.

use crate::{
    clients::{Client, ClientDispatcher, RawRequest},
    globals::Global,
    object::{Object, Parser, RequestResult},
    protocol_generated::{
        ext_transient_seat_manager_v1, Constants, ExtTransientSeatManagerV1Id, NewId, WaylandId,
    },
    seats::TransientSeatDenied,
    state::{GrabbedObject, State},
    wayland_objects::{ext_transient_seat_v1::ExtTransientSeatV1, wl_display::WlDisplay},
};

#[derive(Debug)]
pub struct ExtTransientSeatManagerV1Global;

impl ExtTransientSeatManagerV1Global {
    pub fn new() -> Box<dyn Global> {
        Box::new(Self)
    }
}

impl Global for ExtTransientSeatManagerV1Global {
    fn interface(&self) -> (&'static str, u32) {
        (ExtTransientSeatManagerV1::INTERFACE_NAME, ExtTransientSeatManagerV1::INTERFACE_VERSION)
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
            ExtTransientSeatManagerV1::new(ExtTransientSeatManagerV1Id::from(id)),
        );
    }
}

#[derive(Debug)]
pub struct ExtTransientSeatManagerV1 {
    id: ExtTransientSeatManagerV1Id,
}

impl ExtTransientSeatManagerV1 {
    pub(crate) fn new(id: ExtTransientSeatManagerV1Id) -> Self {
        Self { id }
    }
}

impl Object for ExtTransientSeatManagerV1 {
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
        use ext_transient_seat_manager_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Create { seat: id } => {
                let result = if state.client_allows_transient_seat(client) {
                    crate::seats::create_transient_seat(state, dispatcher, client.client_id())
                } else {
                    Err(TransientSeatDenied::NotAllowed)
                };
                match result {
                    Ok(seat) => {
                        let global = state.seats[seat]
                            .global()
                            .expect("create_seat advertises a wl_seat global");
                        // The client's registries hear of the wl_seat before
                        // `ready`, so a roundtrip after `create` finds it.
                        client.announce_global_now(state, dispatcher, global);
                        let (_, object) =
                            client.insert_object(state, ExtTransientSeatV1::new(id, Some(seat)));
                        object.send_ready(global.as_u32(), dispatcher);
                    }
                    Err(reason) => {
                        log::info!("ext_transient_seat_manager_v1.create denied: {reason:?}");
                        let (_, object) =
                            client.insert_object(state, ExtTransientSeatV1::new(id, None));
                        object.send_denied(dispatcher);
                    }
                }
            }
            Destroy => {
                // Transient seats made by this manager stay (spec).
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
        clients::{Arguments, Client, ClientAction, ClientId, ClientManagerAction, RawRequest},
        globals::{Global, Globals},
        io_uring::model::IoUringAction,
        object::{Object, RequestResult},
        protocol_generated::{
            ExtTransientSeatManagerV1Id, ExtTransientSeatV1Id, WlRegistryId, WlSeatId,
            ZwlrVirtualPointerManagerV1Id,
        },
        runner::{Dispatcher, Model},
        seats::{SeatId, SeatOrigin, MAX_TRANSIENT_SEATS_PER_CLIENT},
        state::State,
        test_support::{state_for_tests, test_output_drm1_crtc},
        wayland_objects::{
            wl_registry::WlRegistry, wl_seat::WlSeat,
            zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
        },
    };

    use super::{ExtTransientSeatManagerV1, ExtTransientSeatManagerV1Global};

    struct Fixture {
        state: State,
        dispatcher: Dispatcher,
        client: Client,
    }

    /// One 1000x500 output at the origin. Client 1 has `wl_registry` 2 and
    /// the manager 6.
    fn new_fixture() -> Fixture {
        let mut state = state_for_tests();
        let _ = state.insert_output(test_output_drm1_crtc(1, 0, 0, 1000, 500));
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let _ = client.insert_object(&mut state, WlRegistry::new(WlRegistryId::from(2)));
        let _ = client.insert_object(
            &mut state,
            ExtTransientSeatManagerV1::new(ExtTransientSeatManagerV1Id::from(6)),
        );
        Fixture { state, dispatcher: Dispatcher::default(), client }
    }

    fn send(f: &mut Fixture, wire_id: u32, request_id: u16, words: &[u32]) -> RequestResult {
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

    fn fixed(value: f64) -> u32 {
        (value * 256.0).round() as i32 as u32
    }

    /// Every message written to the client, in order: (object, opcode, argument words).
    fn messages(dispatcher: &Dispatcher) -> Vec<(u32, u16, Vec<u32>)> {
        let mut out = Vec::new();
        dispatcher.test_for_each_queued_action::<IoUringAction>(|action| {
            if let IoUringAction::Sendmsg { buffer, .. } = action {
                let word = |at: usize| u32::from_ne_bytes(buffer[at..at + 4].try_into().unwrap());
                let mut offset = 0;
                while offset + 8 <= buffer.len() {
                    let object = word(offset);
                    let header = word(offset + 4);
                    let size = (header >> 16) as usize;
                    let opcode = (header & 0xffff) as u16;
                    if size < 8 || offset + size > buffer.len() {
                        break;
                    }
                    let args = (offset + 8..offset + size)
                        .step_by(4)
                        .map(|at| word(at))
                        .collect();
                    out.push((object, opcode, args));
                    offset += size;
                }
            }
        });
        out
    }

    fn ready_name(dispatcher: &Dispatcher, object: u32) -> Option<u32> {
        messages(dispatcher)
            .into_iter()
            .find(|(target, opcode, _)| *target == object && *opcode == 0)
            .map(|(_, _, args)| args[0])
    }

    fn denied(dispatcher: &Dispatcher, object: u32) -> bool {
        messages(dispatcher)
            .iter()
            .any(|(target, opcode, args)| *target == object && *opcode == 1 && args.is_empty())
    }

    /// `create` with new id `id`; the seat whose `wl_seat` global `ready` named.
    fn create(f: &mut Fixture, id: u32) -> SeatId {
        send(f, 6, 0, &[id]).unwrap();
        let global = ready_name(&f.dispatcher, id).expect("ready");
        f.state
            .seats
            .ids()
            .into_iter()
            .find(|seat| f.state.seats[*seat].global().map(|name| name.as_u32()) == Some(global))
            .expect("a seat with that wl_seat global")
    }

    /// `wl_seat` 20 on `seat`, virtual pointer manager 21, virtual pointer 22.
    fn add_virtual_pointer(f: &mut Fixture, seat: SeatId) {
        let _ = f
            .client
            .insert_object(&mut f.state, WlSeat::new_on(WlSeatId::from(20), seat));
        let _ = f.client.insert_object(
            &mut f.state,
            ZwlrVirtualPointerManagerV1::new(ZwlrVirtualPointerManagerV1Id::from(21), 2, true),
        );
        // create_virtual_pointer(seat 20, id 22)
        send(f, 21, 0, &[20, 22]).unwrap();
    }

    #[test]
    fn the_manager_global_is_advertised_at_version_one() {
        let mut globals = Globals::new();
        globals.initialize();
        assert!(globals.contains_interface("ext_transient_seat_manager_v1"));
        assert_eq!(
            ExtTransientSeatManagerV1Global.interface(),
            ("ext_transient_seat_manager_v1", 1)
        );
    }

    #[test]
    fn create_sends_ready_with_a_live_wl_seat_global_name() {
        let mut f = new_fixture();
        let seat = create(&mut f, 7);
        let global = ready_name(&f.dispatcher, 7).unwrap();
        assert!(f.state.seats.contains(seat));
        assert_eq!(f.state.seats[seat].name(), "transient-1");
        assert_eq!(f.state.seats[seat].origin(), SeatOrigin::Transient);
        assert!(f
            .state
            .globals
            .iter()
            .any(|(name, g)| name.as_u32() == global && g.interface().0 == "wl_seat"));
        // No device, no focus, no cursor yet; the pointer waits at the
        // center of seat0's output.
        assert!(f.state.seats[seat].keyboard_focus().is_none());
        assert!(!f.state.seats[seat].has_pointer());
        assert_eq!(f.state.seats[seat].pointer_position(), (500.0, 250.0));
        // The client's registry hears of the wl_seat before `ready`.
        let messages = messages(&f.dispatcher);
        let announced = messages
            .iter()
            .position(|(object, opcode, args)| {
                *object == 2 && *opcode == 0 && args.first() == Some(&global)
            })
            .expect("wl_registry.global for the new wl_seat");
        let ready = messages
            .iter()
            .position(|(object, opcode, _)| *object == 7 && *opcode == 0)
            .unwrap();
        assert!(announced < ready);
        assert!(!denied(&f.dispatcher, 7));
        // Every other client hears of it through the broadcast.
        assert!(f.dispatcher.test_has_queued_action(|action: &ClientManagerAction| {
            matches!(action, ClientManagerAction::RegistryGlobalAdded { name, .. } if *name == global)
        }));
    }

    #[test]
    fn destroy_withdraws_the_global_and_retires_the_seat() {
        let mut f = new_fixture();
        let seat = create(&mut f, 7);
        let global = ready_name(&f.dispatcher, 7).unwrap();
        send(&mut f, 7, 0, &[]).unwrap();
        assert!(!f.state.seats.contains(seat));
        assert!(f.state.seats.get(seat).is_some(), "retired until queued events are written");
        assert!(!f
            .state
            .globals
            .iter()
            .any(|(name, _)| name.as_u32() == global));
        assert!(f.dispatcher.test_has_queued_action(|action: &ClientManagerAction| {
            matches!(action, ClientManagerAction::RegistryGlobalRemoved { name } if *name == global)
        }));
        assert!(f
            .dispatcher
            .test_has_queued_action(|action: &ClientManagerAction| {
                matches!(action, ClientManagerAction::PurgeRetiredSeats)
            }));
        assert!(!f
            .client
            .contains_object(ExtTransientSeatV1Id::from(7), &f.state));
        assert_eq!(f.state.seats.transient_count(), 0);
        assert!(f.state.seats.tombstone_is_pristine());
    }

    #[test]
    fn a_virtual_pointer_on_a_removed_transient_seat_is_inert() {
        let mut f = new_fixture();
        let seat = create(&mut f, 7);
        add_virtual_pointer(&mut f, seat);
        send(&mut f, 7, 0, &[]).unwrap();
        f.state.seats.purge_retired();
        let seat0_before = f.state.seats.seat0.pointer_position();
        // motion(time 5, dx 30, dy 20) and button(time 6, BTN_LEFT, pressed)
        send(&mut f, 22, 0, &[5, fixed(30.0), fixed(20.0)]).unwrap();
        send(&mut f, 22, 2, &[6, 0x110, 1]).unwrap();
        assert_eq!(f.state.seats.seat0.pointer_position(), seat0_before);
        assert!(!f.state.seats.seat0.pointer_button_pressed(0x110));
        // Destroying it afterwards is fine too.
        send(&mut f, 22, 8, &[]).unwrap();
        assert!(f.state.seats.tombstone_is_pristine());
    }

    #[test]
    fn client_disconnect_removes_the_seat() {
        let mut f = new_fixture();
        let seat = create(&mut f, 7);
        // The client also holds the seat's wl_seat and a virtual pointer on it;
        // their disconnect handlers run in any order around the removal.
        add_virtual_pointer(&mut f, seat);
        assert_eq!(f.state.seats[seat].virtual_pointers, 1);
        f.client
            .process(&mut f.state, ClientAction::Close, &mut f.dispatcher)
            .unwrap();
        assert!(!f.state.seats.contains(seat));
        assert_eq!(f.state.seats.transient_count(), 0);
        assert_eq!(f.state.seats.seat0.virtual_pointers, 0);
        assert!(f.state.seats.tombstone_is_pristine());
    }

    #[test]
    fn create_past_the_per_client_limit_is_denied() {
        let mut f = new_fixture();
        for id in 7..7 + MAX_TRANSIENT_SEATS_PER_CLIENT as u32 {
            create(&mut f, id);
        }
        send(&mut f, 6, 0, &[30]).unwrap();
        assert!(denied(&f.dispatcher, 30));
        assert!(ready_name(&f.dispatcher, 30).is_none());
        assert_eq!(f.state.seats.transient_count(), MAX_TRANSIENT_SEATS_PER_CLIENT);
        assert!(f
            .client
            .contains_object(ExtTransientSeatV1Id::from(30), &f.state));
        // Destroying the denied object removes nothing.
        send(&mut f, 30, 0, &[]).unwrap();
        assert!(!f
            .client
            .contains_object(ExtTransientSeatV1Id::from(30), &f.state));
        assert_eq!(f.state.seats.transient_count(), MAX_TRANSIENT_SEATS_PER_CLIENT);
    }

    #[test]
    fn create_past_the_global_limit_is_denied() {
        let mut f = new_fixture();
        let mut raw: u64 = 2;
        while f.state.seats.transient_count() < crate::seats::MAX_TRANSIENT_SEATS {
            let owner = ClientId::from_raw(raw);
            for _ in 0..MAX_TRANSIENT_SEATS_PER_CLIENT {
                if f.state.seats.transient_count() == crate::seats::MAX_TRANSIENT_SEATS {
                    break;
                }
                crate::seats::create_transient_seat(&mut f.state, &mut f.dispatcher, owner)
                    .unwrap();
            }
            raw += 1;
        }
        send(&mut f, 6, 0, &[30]).unwrap();
        assert!(denied(&f.dispatcher, 30));
        assert!(ready_name(&f.dispatcher, 30).is_none());
        assert_eq!(f.state.seats.transient_count(), crate::seats::MAX_TRANSIENT_SEATS);
    }

    #[test]
    fn destroying_the_manager_keeps_transient_seats() {
        let mut f = new_fixture();
        let seat = create(&mut f, 7);
        send(&mut f, 6, 1, &[]).unwrap();
        assert!(!f
            .client
            .contains_object(ExtTransientSeatManagerV1Id::from(6), &f.state));
        assert!(f.state.seats.contains(seat));
        assert!(f
            .client
            .contains_object(ExtTransientSeatV1Id::from(7), &f.state));
    }

    #[test]
    fn a_virtual_pointer_on_a_transient_seat_moves_that_seat_only() {
        let mut f = new_fixture();
        let seat = create(&mut f, 7);
        let seat0_before = f.state.seats.seat0.pointer_position();
        add_virtual_pointer(&mut f, seat);
        assert!(f.state.seats[seat].has_pointer(), "its cursor is drawn");
        // motion(time 5, dx 30, dy 20): accepts_input passes, the seat is live.
        send(&mut f, 22, 0, &[5, fixed(30.0), fixed(20.0)]).unwrap();
        assert_eq!(f.state.seats[seat].pointer_position(), (530.0, 270.0));
        assert_eq!(f.state.seats.seat0.pointer_position(), seat0_before);
        // Pointer motion on the transient seat is activity on seat0 too (D6).
        assert!(f.state.seats.seat0.last_real_input().is_some());
    }
}
