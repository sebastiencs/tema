//! single-pixel-buffer-v1: 1x1 `wl_buffer`s holding one premultiplied color.

use crate::{
    clients::{Client, ClientDispatcher, RawRequest, Resolved},
    globals::Global,
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{
        wp_single_pixel_buffer_manager_v1, Constants, NewId, WaylandId,
        WpSinglePixelBufferManagerV1Id,
    },
    state::State,
    wayland_objects::{wl_buffer::WlBuffer, wl_display::WlDisplay},
};

#[derive(Debug)]
pub struct WpSinglePixelBufferManagerV1Global;

impl WpSinglePixelBufferManagerV1Global {
    pub fn new() -> Box<dyn Global> {
        Box::new(Self)
    }
}

impl Global for WpSinglePixelBufferManagerV1Global {
    fn interface(&self) -> (&'static str, u32) {
        (
            WpSinglePixelBufferManagerV1::INTERFACE_NAME,
            WpSinglePixelBufferManagerV1::INTERFACE_VERSION,
        )
    }

    fn bind(
        &self,
        client: &mut Client,
        state: &mut State,
        id: NewId,
        _version: u32,
        _dispatcher: &mut ClientDispatcher,
    ) {
        client.insert_object(state, WpSinglePixelBufferManagerV1 { id: id.into() });
    }
}

/// Stateless factory. Its buffers outlive it.
#[derive(Debug)]
pub struct WpSinglePixelBufferManagerV1 {
    id: WpSinglePixelBufferManagerV1Id,
}

impl WaylandObject for WpSinglePixelBufferManagerV1 {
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
        use wp_single_pixel_buffer_manager_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                client.delete_id(
                    &WlDisplay::default(),
                    state,
                    dispatcher,
                    this.wayland_id().into(),
                );
            }
            CreateU32RgbaBuffer { id, r, g, b, a } => {
                client.insert_object(state, WlBuffer::new_single_pixel(id, r, g, b, a));
            }
        }
        Ok(())
    }
}

crate::object::impl_object_for_wayland!(WpSinglePixelBufferManagerV1);

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use crate::{
        clients::{Arguments, Client, ClientId, ClientManagerAction, RawRequest, Resolved},
        globals::{Global, Globals},
        object::RequestResult,
        protocol_generated::{Constants, NewId, WlBufferId, WpSinglePixelBufferManagerV1Id},
        test_support::{state_for_tests, test_client_and_dispatcher},
    };

    use super::{WpSinglePixelBufferManagerV1, WpSinglePixelBufferManagerV1Global};

    struct Fixture {
        state: crate::state::State,
        client: Client,
        dispatcher: crate::runner::Dispatcher,
        manager: Resolved<WpSinglePixelBufferManagerV1Id>,
    }

    fn new_fixture() -> Fixture {
        let mut state = state_for_tests();
        let (mut client, dispatcher) = test_client_and_dispatcher(1);
        let (manager, _) = client.insert_object(
            &mut state,
            WpSinglePixelBufferManagerV1 { id: WpSinglePixelBufferManagerV1Id::from(6) },
        );
        Fixture { state, client, dispatcher, manager }
    }

    fn dispatch(fixture: &mut Fixture, request_id: u16, words: &[u32]) -> RequestResult {
        let request = RawRequest {
            object_id: 6,
            request_id,
            arguments: Arguments::from_words(VecDeque::from(words.to_vec())),
            fds: None,
        };
        let mut client_dispatcher = fixture.client.test_dispatcher(&mut fixture.dispatcher);
        client_dispatcher.set_requester_object_id_for_tests(6.into());
        fixture.client.dispatch_request_for_tests(
            fixture.manager.wayland_id(),
            &mut fixture.state,
            request,
            &mut client_dispatcher,
        )
    }

    fn closed(fixture: &Fixture) -> bool {
        fixture.dispatcher.test_has_queued_action(|action: &ClientManagerAction| {
            matches!(action, ClientManagerAction::Close { id } if *id == ClientId::from_raw(1))
        })
    }

    fn buffer_bytes(fixture: &Fixture, id: u32) -> Vec<u8> {
        let buffer = fixture
            .client
            .resolve(WlBufferId::from(id), &fixture.state)
            .expect("single-pixel wl_buffer");
        let content = buffer.rref(&fixture.state).content();
        assert_eq!(content.dimensions(), (1, 1));
        content
            .shm_sample()
            .expect("single pixel sample")
            .bytes
            .to_vec()
    }

    #[test]
    fn the_single_pixel_global_is_advertised_at_version_one() {
        let mut globals = Globals::new();
        globals.initialize();
        assert!(globals.contains_interface(WpSinglePixelBufferManagerV1::INTERFACE_NAME));

        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(1);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let global = WpSinglePixelBufferManagerV1Global;
        global.bind(&mut client, &mut state, NewId::from(6), 1, &mut client_dispatcher);
        assert!(client.contains_object(WpSinglePixelBufferManagerV1Id::from(6), &state));
        assert_eq!(
            WpSinglePixelBufferManagerV1Global.interface(),
            ("wp_single_pixel_buffer_manager_v1", 1)
        );
    }

    #[test]
    fn create_makes_an_opaque_one_by_one_buffer() {
        let mut fixture = new_fixture();
        dispatch(&mut fixture, 1, &[7, 0, u32::MAX, 0, u32::MAX]).unwrap();
        assert_eq!(buffer_bytes(&fixture, 7), vec![0, 255, 0, 255]);
        let buffer = fixture
            .client
            .resolve(WlBufferId::from(7), &fixture.state)
            .unwrap();
        assert!(!buffer.rref(&fixture.state).content().format().has_alpha);
        assert!(!closed(&fixture));
    }

    #[test]
    fn create_keeps_premultiplied_translucent_values() {
        let mut fixture = new_fixture();
        dispatch(&mut fixture, 1, &[7, 0x8000_0000, 0, 0, 0x8000_0000]).unwrap();
        assert_eq!(buffer_bytes(&fixture, 7), vec![0, 0, 128, 128]);
        let buffer = fixture
            .client
            .resolve(WlBufferId::from(7), &fixture.state)
            .unwrap();
        assert!(buffer.rref(&fixture.state).content().format().has_alpha);
        assert!(!closed(&fixture));
    }

    #[test]
    fn destroying_the_manager_leaves_its_buffers() {
        let mut fixture = new_fixture();
        dispatch(&mut fixture, 1, &[7, 0, 0, 0, u32::MAX]).unwrap();
        dispatch(&mut fixture, 0, &[]).unwrap();
        assert!(!fixture
            .client
            .contains_object(WpSinglePixelBufferManagerV1Id::from(6), &fixture.state));
        assert!(fixture
            .client
            .contains_object(WlBufferId::from(7), &fixture.state));
        assert!(!closed(&fixture));
    }
}
