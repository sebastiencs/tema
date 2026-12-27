use std::{
    collections::BTreeMap,
    mem::size_of,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    rc::Rc,
};

use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    dmabuf::{DmaBuf, DmaBufId, DmaBufPlane},
    dmabuf_feedback::render_dev_t,
    drm::{client_format, Modifier},
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{zwp_linux_buffer_params_v1, WaylandId, ZwpLinuxBufferParamsV1Id},
    render::Renderer,
    state::{DrmId, State},
    wayland_objects::wl_buffer::{NewDmabufWlBufferParams, WlBuffer},
};

#[derive(Debug)]
struct PendingPlane {
    fd: Rc<OwnedFd>,
    offset: u32,
    stride: u32,
    modifier: Modifier,
}

#[derive(Debug)]
pub struct ZwpLinuxBufferParamsV1 {
    id: ZwpLinuxBufferParamsV1Id,
    /// Version of the `zwp_linux_dmabuf_v1` that created these params.
    version: u32,
    used: bool,
    planes: BTreeMap<u32, PendingPlane>,
    /// Last `set_sampling_device` value. A later call replaces it.
    sampling_device: Option<libc::dev_t>,
}

impl ZwpLinuxBufferParamsV1 {
    pub fn new(id: ZwpLinuxBufferParamsV1Id, version: u32) -> Self {
        Self {
            id,
            version,
            used: false,
            planes: BTreeMap::new(),
            sampling_device: None,
        }
    }

    fn already_used(
        &self,
        dispatcher: &mut ClientDispatcher,
    ) -> Result<(), zwp_linux_buffer_params_v1::Error> {
        if self.used {
            self.send_error(
                dispatcher,
                zwp_linux_buffer_params_v1::Error::AlreadyUsed as u32,
                "buffer params already used",
            );
            Err(zwp_linux_buffer_params_v1::Error::AlreadyUsed)
        } else {
            Ok(())
        }
    }

    fn build_dmabuf(
        &self,
        width: i32,
        height: i32,
        format: u32,
    ) -> Result<DmaBuf, (zwp_linux_buffer_params_v1::Error, String)> {
        if width <= 0 || height <= 0 {
            return Err((
                zwp_linux_buffer_params_v1::Error::InvalidDimensions,
                "invalid dma-buf params".to_string(),
            ));
        }
        let drm_format = crate::kms::DrmFourcc::try_from(format).map_err(|_| {
            log::warn!("linux-dmabuf rejected unknown fourcc {format:#010x}");
            (
                zwp_linux_buffer_params_v1::Error::InvalidFormat,
                format!("unsupported dma-buf format {format:#010x}"),
            )
        })?;
        let format = client_format(drm_format).ok_or_else(|| {
            log::warn!(
                "linux-dmabuf rejected unsupported client format {drm_format:?} ({format:#010x})"
            );
            (
                zwp_linux_buffer_params_v1::Error::InvalidFormat,
                format!("unsupported dma-buf format {drm_format:?} ({format:#010x})"),
            )
        })?;
        if self.planes.is_empty() {
            return Err((
                zwp_linux_buffer_params_v1::Error::Incomplete,
                "invalid dma-buf params".to_string(),
            ));
        }
        let max_plane = *self.planes.keys().last().unwrap();
        if self.planes.len() != (max_plane as usize + 1) {
            return Err((
                zwp_linux_buffer_params_v1::Error::Incomplete,
                "invalid dma-buf params".to_string(),
            ));
        }

        let mut modifier = None;
        let planes = self
            .planes
            .iter()
            .map(|(index, plane)| {
                if *index > 3 {
                    return Err((
                        zwp_linux_buffer_params_v1::Error::PlaneIdx,
                        "invalid dma-buf params".to_string(),
                    ));
                }
                if let Some(existing) = modifier {
                    if existing != plane.modifier {
                        log::warn!(
                            "linux-dmabuf rejected mismatched plane modifiers {existing:?} != {:?}",
                            plane.modifier
                        );
                        return Err((
                            zwp_linux_buffer_params_v1::Error::InvalidFormat,
                            "dma-buf planes have different modifiers".to_string(),
                        ));
                    }
                } else {
                    modifier = Some(plane.modifier);
                }
                let fd = plane.fd.as_raw_fd();
                let fd = unsafe { OwnedFd::from_raw_fd(libc::dup(fd)) };
                Ok(DmaBufPlane { offset: plane.offset, stride: plane.stride, fd })
            })
            .collect::<Result<Vec<_>, _>>()?;

        Ok(DmaBuf {
            id: DmaBufId::next(),
            width,
            height,
            format,
            modifier: modifier.unwrap_or(Modifier::INVALID),
            planes: planes.into_boxed_slice(),
            sampling_device: self.sampling_device,
        })
    }
}

struct NamedDev {
    render_dev: Option<libc::dev_t>,
    primary_dev: Option<libc::dev_t>,
}

/// `None` means there is no device, so the buffer is accepted.
/// A sampling device that was never advertised falls back to every device.
fn indexes_to_test(devices: &[NamedDev], sampling: Option<libc::dev_t>) -> Option<Vec<usize>> {
    if devices.is_empty() {
        return None;
    }
    if let Some(sampling) = sampling {
        let matched: Vec<_> = devices
            .iter()
            .enumerate()
            .filter(|(_, device)| {
                device.render_dev == Some(sampling) || device.primary_dev == Some(sampling)
            })
            .map(|(index, _)| index)
            .collect();
        if !matched.is_empty() {
            return Some(matched);
        }
        log::debug!("linux-dmabuf sampling device {sampling:#x} was not advertised");
    }
    Some((0..devices.len()).collect())
}

fn named_import_ok(
    state: &mut State,
    dmabuf: &DmaBuf,
    named: &[NamedDev],
    drm_ids: &[DrmId],
) -> bool {
    let Some(indexes) = indexes_to_test(named, dmabuf.sampling_device) else {
        log::debug!("linux-dmabuf create accepted with no DRM device");
        return true;
    };
    indexes.into_iter().any(|index| {
        state
            .drm
            .try_get_mut(drm_ids[index])
            .is_some_and(|drm| drm.test_import_client_dmabuf(dmabuf).is_ok())
    })
}

/// True when some selected device can sample `dmabuf`, or when no device exists yet.
fn client_dmabuf_importable(state: &mut State, dmabuf: &DmaBuf) -> bool {
    #[cfg(test)]
    if let Some(devices) = state.dmabuf_importers.as_mut() {
        let named: Vec<_> = devices
            .iter()
            .map(|device| NamedDev {
                render_dev: device.render_dev,
                primary_dev: device.primary_dev,
            })
            .collect();
        let Some(indexes) = indexes_to_test(&named, dmabuf.sampling_device) else {
            log::debug!("linux-dmabuf create accepted with no DRM device");
            return true;
        };
        return indexes
            .into_iter()
            .any(|index| devices[index].renderer.test_import_dmabuf(dmabuf).is_ok());
    }
    let listed: Vec<_> = state
        .drm
        .iter()
        .map(|(id, drm)| {
            (id, NamedDev { render_dev: render_dev_t(drm), primary_dev: drm.devnum() })
        })
        .collect();
    let (drm_ids, named): (Vec<_>, Vec<_>) = listed.into_iter().unzip();
    named_import_ok(state, dmabuf, &named, &drm_ids)
}

impl WaylandObject for ZwpLinuxBufferParamsV1 {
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
        use zwp_linux_buffer_params_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                use crate::wayland_objects::wl_display::WlDisplay;
                client.delete_id(
                    &WlDisplay::default(),
                    state,
                    dispatcher,
                    this.wayland_id().into(),
                );
            }
            Add { fd, plane_idx, offset, stride, modifier_hi, modifier_lo } => {
                let params = this.ref_mut(state);
                if params.already_used(dispatcher).is_err() {
                    return Ok(());
                }
                if plane_idx > 3 {
                    params.send_error(
                        dispatcher,
                        zwp_linux_buffer_params_v1::Error::PlaneIdx as u32,
                        "plane index out of bounds",
                    );
                    return Ok(());
                }
                if params.planes.contains_key(&plane_idx) {
                    params.send_error(
                        dispatcher,
                        zwp_linux_buffer_params_v1::Error::PlaneSet as u32,
                        "plane index already set",
                    );
                    return Ok(());
                }
                let modifier = Modifier(((modifier_hi as u64) << 32) | modifier_lo as u64);
                params
                    .planes
                    .insert(plane_idx, PendingPlane { fd, offset, stride, modifier });
            }
            Create { width, height, format, flags } => {
                let built = {
                    let params = this.ref_mut(state);
                    if params.already_used(dispatcher).is_err() {
                        return Ok(());
                    }
                    params.used = true;
                    params.build_dmabuf(width, height, format)
                };
                let y_inverted = (flags & zwp_linux_buffer_params_v1::Flags::YInvert as u32) != 0;
                match built {
                    Ok(dmabuf) => {
                        if !client_dmabuf_importable(state, &dmabuf) {
                            this.rref(state)
                                .send_event(zwp_linux_buffer_params_v1::Event::Failed, dispatcher);
                            return Ok(());
                        }
                        match WlBuffer::new_dmabuf(NewDmabufWlBufferParams {
                            id: client.allocate_server_object_id(),
                            dmabuf,
                            y_inverted,
                            import_rejected: false,
                        }) {
                            Ok(buffer) => {
                                let (buffer, _) = client.insert_object(state, buffer);
                                let buffer_wayland_id: WaylandId = buffer.wayland_id().into();
                                this.rref(state).send_event(
                                    zwp_linux_buffer_params_v1::Event::Created {
                                        buffer: buffer_wayland_id.into(),
                                    },
                                    dispatcher,
                                );
                                log::debug!(
                                    "created client dma-buf wl_buffer {:?}",
                                    buffer_wayland_id
                                );
                            }
                            Err(_) => this
                                .rref(state)
                                .send_event(zwp_linux_buffer_params_v1::Event::Failed, dispatcher),
                        }
                    }
                    Err((error, message)) => {
                        this.rref(state)
                            .send_error(dispatcher, error as u32, &message);
                    }
                }
            }
            CreateImmed { buffer_id, width, height, format, flags } => {
                let built = {
                    let params = this.ref_mut(state);
                    if params.already_used(dispatcher).is_err() {
                        return Ok(());
                    }
                    params.used = true;
                    params.build_dmabuf(width, height, format)
                };
                let y_inverted = (flags & zwp_linux_buffer_params_v1::Flags::YInvert as u32) != 0;
                match built {
                    Ok(dmabuf) => {
                        let rejected = !client_dmabuf_importable(state, &dmabuf);
                        match WlBuffer::new_dmabuf(NewDmabufWlBufferParams {
                            id: buffer_id,
                            dmabuf,
                            y_inverted,
                            import_rejected: rejected,
                        }) {
                            Ok(buffer) => {
                                if rejected {
                                    client.insert_object(state, buffer);
                                    this.rref(state).send_event(
                                        zwp_linux_buffer_params_v1::Event::Failed,
                                        dispatcher,
                                    );
                                } else {
                                    client.insert_object(state, buffer);
                                    log::debug!(
                                        "created immediate dma-buf wl_buffer {:?}",
                                        buffer_id
                                    );
                                }
                            }
                            Err(_) => this.rref(state).send_error(
                                dispatcher,
                                zwp_linux_buffer_params_v1::Error::InvalidWlBuffer as u32,
                                "failed to create wl_buffer from dma-buf params",
                            ),
                        }
                    }
                    Err((error, message)) => {
                        this.rref(state)
                            .send_error(dispatcher, error as u32, &message);
                    }
                }
            }
            SetSamplingDevice { device } => {
                {
                    let params = this.rref(state);
                    if params.version < zwp_linux_buffer_params_v1::SET_SAMPLING_DEVICE_SINCE {
                        client.protocol_violation_disconnect(
                            dispatcher,
                            this.wayland_id().into(),
                            crate::protocol_generated::wl_display::Error::InvalidMethod as u32,
                            "set_sampling_device is not advertised by this compositor version",
                        );
                        return Ok(());
                    }
                    if params.already_used(dispatcher).is_err() {
                        return Ok(());
                    }
                }
                let Some(dev) = dev_t_from_array(device.as_bytes()) else {
                    this.rref(state).send_error(
                        dispatcher,
                        zwp_linux_buffer_params_v1::Error::InvalidDevTSize as u32,
                        "sampling device array is not the size of dev_t",
                    );
                    return Ok(());
                };
                this.ref_mut(state).sampling_device = Some(dev);
            }
        }
        Ok(())
    }
}

crate::object::impl_object_for_wayland!(ZwpLinuxBufferParamsV1);

fn dev_t_from_array(bytes: &[u8]) -> Option<libc::dev_t> {
    let bytes: [u8; size_of::<libc::dev_t>()] = bytes.try_into().ok()?;
    Some(libc::dev_t::from_ne_bytes(bytes))
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, fs::File, os::fd::OwnedFd};

    use {
        super::*,
        crate::{
            clients::{Arguments, Client, ClientId, RawRequest},
            render::mock::{MockDmabufImporter, MockRenderer},
            runner::Dispatcher,
            test_support::state_for_tests,
            wayland_objects::wl_buffer::WlBuffer,
        },
    };

    fn array_words(bytes: &[u8]) -> Vec<u32> {
        let mut padded = bytes.to_vec();
        while !padded.len().is_multiple_of(4) {
            padded.push(0);
        }
        let mut words = vec![bytes.len() as u32];
        for chunk in padded.chunks(4) {
            words.push(u32::from_ne_bytes(chunk.try_into().unwrap()));
        }
        words
    }

    fn dispatch(
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut Dispatcher,
        opcode: u16,
        words: &[u32],
        mut fds: VecDeque<OwnedFd>,
    ) {
        let mut client_dispatcher = client.test_dispatcher(dispatcher);
        client_dispatcher.set_requester_object_id_for_tests(4.into());
        let request = RawRequest {
            object_id: 4,
            request_id: opcode,
            arguments: Arguments::from_words(VecDeque::from(words.to_vec())),
            fds: Some(&mut fds),
        };
        client
            .dispatch_request_for_tests(WaylandId::from(4), state, request, &mut client_dispatcher)
            .unwrap();
    }

    fn error_codes(dispatcher: &Dispatcher) -> Vec<u32> {
        let mut codes = Vec::new();
        dispatcher.test_for_each_sent_event(|event| {
            let buffer = &event.buffer;
            if buffer.len() < 16 {
                return;
            }
            let object_id = u32::from_ne_bytes(buffer[0..4].try_into().unwrap());
            let opcode = u32::from_ne_bytes(buffer[4..8].try_into().unwrap()) & 0xffff;
            if object_id != 1 || opcode != 0 {
                return;
            }
            codes.push(u32::from_ne_bytes(buffer[12..16].try_into().unwrap()));
        });
        codes
    }

    #[test]
    fn set_sampling_device_rejects_the_wrong_size_and_reaches_the_buffer() {
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let (_, _) = client.insert_object(
            &mut state,
            ZwpLinuxBufferParamsV1::new(ZwpLinuxBufferParamsV1Id::from(4), 6),
        );

        dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            4,
            &array_words(&[1, 2, 3, 4]),
            VecDeque::new(),
        );
        dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            4,
            &array_words(&[1, 2, 3, 4, 5, 6, 7, 8, 9]),
            VecDeque::new(),
        );
        assert_eq!(
            error_codes(&dispatcher),
            vec![
                zwp_linux_buffer_params_v1::Error::InvalidDevTSize as u32,
                zwp_linux_buffer_params_v1::Error::InvalidDevTSize as u32,
            ]
        );

        let dev: libc::dev_t = 0x1122_3344_5566_7788;
        dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            4,
            &array_words(&dev.to_ne_bytes()),
            VecDeque::new(),
        );
        let fd = OwnedFd::from(File::open("/dev/null").unwrap());
        dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            1,
            &[0, 0, 4, 0, 0],
            VecDeque::from([fd]),
        );
        let format = crate::kms::DrmFourcc::Argb8888 as u32;
        dispatch(&mut client, &mut state, &mut dispatcher, 2, &[1, 1, format, 0], VecDeque::new());
        dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            4,
            &array_words(&dev.to_ne_bytes()),
            VecDeque::new(),
        );

        let ids: Vec<_> = state.objects.iter().map(|(id, _)| id).collect();
        let sampling = ids.into_iter().find_map(|id| {
            state
                .objects
                .try_ref_object::<WlBuffer>(id)?
                .content()
                .dmabuf()
                .and_then(|dmabuf| dmabuf.sampling_device)
        });
        assert_eq!(sampling, Some(dev));
        assert!(error_codes(&dispatcher)
            .contains(&(zwp_linux_buffer_params_v1::Error::AlreadyUsed as u32)));
    }

    #[test]
    fn set_sampling_device_before_version_6_disconnects() {
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let (_, _) = client.insert_object(
            &mut state,
            ZwpLinuxBufferParamsV1::new(ZwpLinuxBufferParamsV1Id::from(4), 5),
        );
        dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            4,
            &array_words(&1u64.to_ne_bytes()),
            VecDeque::new(),
        );
        assert!(dispatcher.test_has_queued_action(
            |action: &crate::clients::ClientManagerAction| {
                matches!(action, crate::clients::ClientManagerAction::Close { .. })
            }
        ));
        assert_eq!(
            error_codes(&dispatcher),
            vec![crate::protocol_generated::wl_display::Error::InvalidMethod as u32]
        );
    }

    fn params_opcodes(dispatcher: &Dispatcher) -> Vec<u16> {
        let mut opcodes = Vec::new();
        dispatcher.test_for_each_sent_event(|event| {
            let buffer = &event.buffer;
            if buffer.len() < 8 {
                return;
            }
            let object_id = u32::from_ne_bytes(buffer[0..4].try_into().unwrap());
            if object_id != 4 {
                return;
            }
            opcodes.push((u32::from_ne_bytes(buffer[4..8].try_into().unwrap()) & 0xffff) as u16);
        });
        opcodes
    }

    fn importer(
        render_dev: libc::dev_t,
        primary_dev: libc::dev_t,
        fail: bool,
    ) -> MockDmabufImporter {
        let mut renderer = MockRenderer::default();
        if fail {
            renderer.fail_dmabuf_import();
        }
        MockDmabufImporter {
            render_dev: Some(render_dev),
            primary_dev: Some(primary_dev),
            renderer,
        }
    }

    fn add_plane(client: &mut Client, state: &mut State, dispatcher: &mut Dispatcher) {
        let fd = OwnedFd::from(File::open("/dev/null").unwrap());
        dispatch(client, state, dispatcher, 1, &[0, 0, 4, 0, 0], VecDeque::from([fd]));
    }

    fn create_buffer(client: &mut Client, state: &mut State, dispatcher: &mut Dispatcher) {
        let format = crate::kms::DrmFourcc::Argb8888 as u32;
        dispatch(client, state, dispatcher, 2, &[1, 1, format, 0], VecDeque::new());
    }

    fn closed(dispatcher: &Dispatcher) -> bool {
        dispatcher.test_has_queued_action(|action: &crate::clients::ClientManagerAction| {
            matches!(action, crate::clients::ClientManagerAction::Close { .. })
        })
    }

    #[test]
    fn create_accepts_a_buffer_when_no_device_can_test_it() {
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let mut state = state_for_tests();
        state.dmabuf_importers = Some(Vec::new());
        let mut dispatcher = Dispatcher::default();
        let (_, _) = client.insert_object(
            &mut state,
            ZwpLinuxBufferParamsV1::new(ZwpLinuxBufferParamsV1Id::from(4), 6),
        );
        add_plane(&mut client, &mut state, &mut dispatcher);
        create_buffer(&mut client, &mut state, &mut dispatcher);
        assert_eq!(params_opcodes(&dispatcher), vec![0]);
        assert!(!closed(&dispatcher));
    }

    #[test]
    fn create_sends_failed_when_the_mock_renderer_rejects_the_import() {
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let mut state = state_for_tests();
        state.dmabuf_importers = Some(vec![importer(10, 1, true)]);
        let mut dispatcher = Dispatcher::default();
        let (_, _) = client.insert_object(
            &mut state,
            ZwpLinuxBufferParamsV1::new(ZwpLinuxBufferParamsV1Id::from(4), 6),
        );
        add_plane(&mut client, &mut state, &mut dispatcher);
        create_buffer(&mut client, &mut state, &mut dispatcher);
        assert_eq!(params_opcodes(&dispatcher), vec![1]);
        assert!(!closed(&dispatcher));
        let ids: Vec<_> = state.objects.iter().map(|(id, _)| id).collect();
        assert!(ids
            .into_iter()
            .all(|id| state.objects.try_ref_object::<WlBuffer>(id).is_none()));
    }

    #[test]
    fn sampling_device_tests_only_the_matching_renderer() {
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let mut state = state_for_tests();
        state.dmabuf_importers = Some(vec![importer(10, 1, true), importer(11, 2, false)]);
        let mut dispatcher = Dispatcher::default();
        let (_, _) = client.insert_object(
            &mut state,
            ZwpLinuxBufferParamsV1::new(ZwpLinuxBufferParamsV1Id::from(4), 6),
        );
        dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            4,
            &array_words(&10u64.to_ne_bytes()),
            VecDeque::new(),
        );
        add_plane(&mut client, &mut state, &mut dispatcher);
        create_buffer(&mut client, &mut state, &mut dispatcher);
        assert_eq!(params_opcodes(&dispatcher), vec![1]);
        let devices = state.dmabuf_importers.as_ref().unwrap();
        assert!(devices[0].renderer.made_current());
        assert!(!devices[1].renderer.made_current());

        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let mut state = state_for_tests();
        state.dmabuf_importers = Some(vec![importer(10, 1, true), importer(11, 2, false)]);
        let mut dispatcher = Dispatcher::default();
        let (_, _) = client.insert_object(
            &mut state,
            ZwpLinuxBufferParamsV1::new(ZwpLinuxBufferParamsV1Id::from(4), 6),
        );
        dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            4,
            &array_words(&2u64.to_ne_bytes()),
            VecDeque::new(),
        );
        add_plane(&mut client, &mut state, &mut dispatcher);
        create_buffer(&mut client, &mut state, &mut dispatcher);
        assert_eq!(params_opcodes(&dispatcher), vec![0]);
        let devices = state.dmabuf_importers.as_ref().unwrap();
        assert!(!devices[0].renderer.made_current());
        assert!(devices[1].renderer.made_current());
    }

    #[test]
    fn an_unknown_sampling_device_tries_every_renderer() {
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let mut state = state_for_tests();
        state.dmabuf_importers = Some(vec![importer(10, 1, true), importer(11, 2, false)]);
        let mut dispatcher = Dispatcher::default();
        let (_, _) = client.insert_object(
            &mut state,
            ZwpLinuxBufferParamsV1::new(ZwpLinuxBufferParamsV1Id::from(4), 6),
        );
        dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            4,
            &array_words(&99u64.to_ne_bytes()),
            VecDeque::new(),
        );
        add_plane(&mut client, &mut state, &mut dispatcher);
        create_buffer(&mut client, &mut state, &mut dispatcher);
        assert_eq!(params_opcodes(&dispatcher), vec![0]);
        let devices = state.dmabuf_importers.as_ref().unwrap();
        assert!(devices[0].renderer.made_current());
        assert!(devices[1].renderer.made_current());
    }

    #[test]
    fn create_immed_sends_failed_and_keeps_an_unusable_buffer() {
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let mut state = state_for_tests();
        state.dmabuf_importers = Some(vec![importer(10, 1, true)]);
        let mut dispatcher = Dispatcher::default();
        let (_, _) = client.insert_object(
            &mut state,
            ZwpLinuxBufferParamsV1::new(ZwpLinuxBufferParamsV1Id::from(4), 6),
        );
        add_plane(&mut client, &mut state, &mut dispatcher);
        let format = crate::kms::DrmFourcc::Argb8888 as u32;
        dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            3,
            &[7, 1, 1, format, 0],
            VecDeque::new(),
        );
        assert_eq!(params_opcodes(&dispatcher), vec![1]);
        assert!(!closed(&dispatcher));
        let ids: Vec<_> = state.objects.iter().map(|(id, _)| id).collect();
        let rejected = ids.into_iter().any(|id| {
            state
                .objects
                .try_ref_object::<WlBuffer>(id)
                .is_some_and(|buffer| buffer.content().import_rejected())
        });
        assert!(rejected);
    }

    #[test]
    fn abgr8888_and_xbgr8888_build_dmabuf_succeeds() {
        let mut params = ZwpLinuxBufferParamsV1::new(ZwpLinuxBufferParamsV1Id::from(4), 6);
        let fd = Rc::new(OwnedFd::from(File::open("/dev/null").unwrap()));
        params
            .planes
            .insert(0, PendingPlane { fd, offset: 0, stride: 4, modifier: Modifier::INVALID });

        let abgr = params
            .build_dmabuf(1, 1, crate::kms::DrmFourcc::Abgr8888 as u32)
            .unwrap();
        assert_eq!(abgr.format.drm, crate::kms::DrmFourcc::Abgr8888);
        assert!(abgr.format.has_alpha);

        let xbgr = params
            .build_dmabuf(1, 1, crate::kms::DrmFourcc::Xbgr8888 as u32)
            .unwrap();
        assert_eq!(xbgr.format.drm, crate::kms::DrmFourcc::Xbgr8888);
        assert!(!xbgr.format.has_alpha);
    }

    #[test]
    fn unsupported_fourcc_returns_invalid_format_with_fourcc_in_message() {
        let params = ZwpLinuxBufferParamsV1::new(ZwpLinuxBufferParamsV1Id::from(4), 6);

        let rgba = crate::kms::DrmFourcc::Rgba8888;
        let (err, message) = params.build_dmabuf(1, 1, rgba as u32).unwrap_err();
        assert_eq!(err, zwp_linux_buffer_params_v1::Error::InvalidFormat);
        assert!(message.contains(&format!("{:#010x}", rgba as u32)));
        assert!(message.contains("Rgba8888"));

        let (err, message) = params.build_dmabuf(1, 1, 0xDEAD_BEEF).unwrap_err();
        assert_eq!(err, zwp_linux_buffer_params_v1::Error::InvalidFormat);
        assert!(message.contains("0xdeadbeef"));
    }
}
