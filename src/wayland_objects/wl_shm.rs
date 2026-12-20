use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    drm::{
        Format, ABGR16161616F, ABGR2101010, ARGB2101010, ARGB8888, XBGR16161616F, XBGR2101010,
        XRGB2101010, XRGB8888,
    },
    globals::{Global, GlobalName},
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{wl_shm, Constants, NewId, WaylandId, WlShmId},
    state::State,
    wayland_objects::{wl_display::WlDisplay, wl_shm_pool::WlShmPool},
};

#[derive(Debug)]
pub struct WlShmGlobal;

impl WlShmGlobal {
    pub fn new() -> Box<dyn Global> {
        Box::new(Self {})
    }
}

/// Client SHM formats, in the order `wl_shm.format` is sent.
///
/// XRGB8888 comes first, then ARGB8888. Wider formats follow in the same
/// opaque-then-alpha order: 10-bit, then FP16.
pub static SHM_FORMATS: [&'static Format; 8] = [
    XRGB8888,
    ARGB8888,
    XRGB2101010,
    ARGB2101010,
    XBGR2101010,
    ABGR2101010,
    XBGR16161616F,
    ABGR16161616F,
];

/// A format in [`SHM_FORMATS`] that every current renderer can upload.
///
/// With no DRM device yet, every listed format is accepted. A GLES 2 device
/// drops the 10-bit and FP16 formats.
pub(crate) fn shm_format_supported(state: &crate::state::State, format: &Format) -> bool {
    state
        .drm
        .iter()
        .all(|(_, drm)| drm.accepts_shm_format(format.drm))
}

impl Global for WlShmGlobal {
    fn interface(&self) -> (&'static str, u32) {
        (WlShm::INTERFACE_NAME, WlShm::INTERFACE_VERSION)
    }
    fn bind(
        &self,
        client: &mut Client,
        state: &mut State,
        id: NewId,
        version: u32,
        dispatcher: &mut ClientDispatcher,
    ) {
        let id = WlShmId::from(id);
        let codes: Vec<u32> = SHM_FORMATS
            .iter()
            .filter(|format| shm_format_supported(state, format))
            .filter_map(|format| format.wayland_shm_id)
            .collect();
        let (_, wl_shm) = client.insert_object(state, WlShm { id, version });

        for code in codes {
            wl_shm.send_event(wl_shm::Event::Format { format: code }, dispatcher);
        }
    }
}

#[derive(Debug)]
pub struct WlShm {
    id: WlShmId,
    version: u32,
}

impl WlShm {
    pub fn new(id: WlShmId, version: u32) -> Self {
        Self { id, version }
    }
}

impl WaylandObject for WlShm {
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
        use crate::protocol_generated::wl_shm::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            CreatePool { id, fd, size } => {
                if size <= 0 {
                    client.send_protocol_error(
                        dispatcher,
                        this.wayland_id().into(),
                        wl_shm::Error::InvalidStride as u32,
                        "invalid SHM pool size",
                    );
                    return Ok(());
                }
                let size = usize::try_from(size).unwrap();
                let version = this.rref(state).version;
                match WlShmPool::new(id, fd, size, version) {
                    Ok(pool) => {
                        client.insert_object(state, pool);
                    }
                    Err(err) => {
                        log::warn!("failed to map SHM pool {:?}: {:?}", id, err);
                        client.send_protocol_error(
                            dispatcher,
                            this.wayland_id().into(),
                            wl_shm::Error::InvalidFd as u32,
                            "failed to map SHM pool",
                        );
                    }
                }
            }
            Release => {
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

crate::object::impl_object_for_wayland!(WlShm);

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        os::fd::{AsRawFd, OwnedFd},
    };

    use crate::{
        clients::{Arguments, Client, ClientManagerAction, RawRequest},
        protocol_generated::{wl_shm, WlBufferId, WlShmId, WlShmPoolId},
        runner::Dispatcher,
        state::State,
        test_support::{memfd_with_bytes, state_for_tests, test_client_and_dispatcher},
    };

    use super::WlShm;

    struct Fixture {
        state: State,
        client: Client,
        dispatcher: Dispatcher,
    }

    fn new_fixture() -> Fixture {
        let mut state = state_for_tests();
        let (mut client, dispatcher) = test_client_and_dispatcher(1);
        client.insert_object(&mut state, WlShm::new(WlShmId::from(5), 2));
        Fixture { state, client, dispatcher }
    }

    fn create_pool(fixture: &mut Fixture, fd: OwnedFd, size: i32) {
        let mut fds = VecDeque::from([fd]);
        let request = RawRequest {
            object_id: 5,
            request_id: 0,
            arguments: Arguments::from_words(VecDeque::from([9, size as u32])),
            fds: Some(&mut fds),
        };
        let mut client_dispatcher = fixture.client.test_dispatcher(&mut fixture.dispatcher);
        client_dispatcher.set_requester_object_id_for_tests(5.into());
        fixture
            .client
            .dispatch_request_for_tests(
                WlShmId::from(5),
                &mut fixture.state,
                request,
                &mut client_dispatcher,
            )
            .unwrap();
    }

    /// `(object, code)` of every `wl_display.error` queued for the client.
    fn errors(fixture: &Fixture) -> Vec<(u32, u32)> {
        let mut errors = Vec::new();
        fixture.dispatcher.test_for_each_sent_event(|event| {
            let buffer = &event.buffer;
            let word = |at: usize| u32::from_ne_bytes(buffer[at..at + 4].try_into().unwrap());
            let mut offset = 0;
            while offset + 8 <= buffer.len() {
                let size = (word(offset + 4) >> 16) as usize;
                if size < 8 || offset + size > buffer.len() {
                    break;
                }
                if word(offset) == 1 && word(offset + 4) as u16 == 0 && size >= 16 {
                    errors.push((word(offset + 8), word(offset + 12)));
                }
                offset += size;
            }
        });
        errors
    }

    fn has_pool(fixture: &Fixture) -> bool {
        fixture
            .client
            .resolve(WlShmPoolId::from(9), &fixture.state)
            .is_some()
    }

    #[test]
    fn create_pool_maps_a_writable_file() {
        let mut fixture = new_fixture();
        create_pool(&mut fixture, memfd_with_bytes(&[0; 4096]), 4096);
        assert_eq!(errors(&fixture), []);
        assert!(has_pool(&fixture));
    }

    #[test]
    fn create_pool_with_a_non_positive_size_is_invalid_stride() {
        for size in [0, -1, i32::MIN] {
            let mut fixture = new_fixture();
            create_pool(&mut fixture, memfd_with_bytes(&[0; 4096]), size);
            assert_eq!(errors(&fixture), [(5, wl_shm::Error::InvalidStride as u32)]);
            assert!(!has_pool(&fixture));
        }
    }

    #[test]
    fn create_pool_with_a_read_only_fd_is_invalid_fd() {
        let writable = memfd_with_bytes(&[0; 4096]);
        let path = format!("/proc/self/fd/{}", writable.as_raw_fd());
        let read_only = OwnedFd::from(std::fs::File::open(path).unwrap());
        let mut fixture = new_fixture();
        create_pool(&mut fixture, read_only, 4096);
        assert_eq!(errors(&fixture), [(5, wl_shm::Error::InvalidFd as u32)]);
        assert!(!has_pool(&fixture));
    }

    #[test]
    fn create_pool_with_an_unmappable_fd_is_invalid_fd() {
        let (read_end, _write_end) = std::io::pipe().unwrap();
        let mut fixture = new_fixture();
        create_pool(&mut fixture, OwnedFd::from(read_end), 4096);
        assert_eq!(errors(&fixture), [(5, wl_shm::Error::InvalidFd as u32)]);
        assert!(!has_pool(&fixture));
    }

    #[test]
    fn a_request_on_a_pool_that_raised_sigbus_disconnects_the_client() {
        crate::shm_sigbus::install().unwrap();
        let mut fixture = new_fixture();
        create_pool(&mut fixture, memfd_with_bytes(&[]), 4096);
        assert!(has_pool(&fixture));

        let mem = fixture
            .client
            .resolve(WlShmPoolId::from(9), &fixture.state)
            .unwrap()
            .rref(&fixture.state)
            .memory_for_tests();
        assert_eq!(mem.bytes_at(0, 4), &[0u8; 4]);
        assert!(mem.faulted());

        let request = RawRequest {
            object_id: 9,
            request_id: 0,
            arguments: Arguments::from_words(VecDeque::from([10, 0, 2, 2, 8, 0])),
            fds: None,
        };
        let mut client_dispatcher = fixture.client.test_dispatcher(&mut fixture.dispatcher);
        client_dispatcher.set_requester_object_id_for_tests(9.into());
        fixture
            .client
            .dispatch_request_for_tests(
                WlShmPoolId::from(9),
                &mut fixture.state,
                request,
                &mut client_dispatcher,
            )
            .unwrap();

        assert_eq!(errors(&fixture), [(9, wl_shm::Error::InvalidFd as u32)]);
        assert!(fixture
            .dispatcher
            .test_has_queued_action::<ClientManagerAction>(|action| {
                matches!(action, ClientManagerAction::Close { id } if *id == fixture.client.client_id())
            }));
        assert!(fixture
            .client
            .resolve(WlBufferId::from(10), &fixture.state)
            .is_none());
    }
}
