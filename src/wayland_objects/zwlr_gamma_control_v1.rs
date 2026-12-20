use std::{
    os::fd::{AsRawFd, OwnedFd},
    rc::Rc,
};

use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    drm::request_output,
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{zwlr_gamma_control_v1, Constants, WaylandId, ZwlrGammaControlV1Id},
    state::{OutputId, State},
    wayland_objects::wl_display::WlDisplay,
};

fn set_nonblocking(fd: i32) -> std::io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags == -1 {
        return Err(std::io::Error::last_os_error());
    }
    if (flags & libc::O_NONBLOCK) != 0 {
        return Ok(());
    }
    let result = unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    if result == -1 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[derive(Debug)]
pub struct ZwlrGammaControlV1 {
    id: ZwlrGammaControlV1Id,
    gamma_object: Option<Resolved<ZwlrGammaControlV1Id>>,
    output_id: Option<OutputId>,
    gamma_size: u32,
}

impl ZwlrGammaControlV1 {
    pub fn new(id: ZwlrGammaControlV1Id, output_id: Option<OutputId>, gamma_size: u32) -> Self {
        Self { id, gamma_object: None, output_id, gamma_size }
    }

    pub fn set_gamma_object(&mut self, gamma_object: Resolved<ZwlrGammaControlV1Id>) {
        self.gamma_object = Some(gamma_object);
    }

    pub fn send_gamma_size(&self, dispatcher: &mut ClientDispatcher) {
        self.send_event(
            zwlr_gamma_control_v1::Event::GammaSize { size: self.gamma_size },
            dispatcher,
        );
    }

    pub fn send_failed(&self, dispatcher: &mut ClientDispatcher) {
        self.send_event(zwlr_gamma_control_v1::Event::Failed, dispatcher);
    }

    pub fn output_id(&self) -> Option<OutputId> {
        self.output_id
    }

    fn release_gamma(id: Resolved<ZwlrGammaControlV1Id>, state: &mut State) -> Option<OutputId> {
        let control = id.try_ref_mut(state)?;
        let output_id = control.output_id.take()?;
        let gamma_object = control.gamma_object;
        let reset_applied = state.set_output_gamma_lut(output_id, None).is_ok();
        if let Some(gamma_object) = gamma_object {
            state.clear_gamma_control_owner(output_id, gamma_object);
        }
        reset_applied.then_some(output_id)
    }

    fn release_gamma_and_schedule(
        id: Resolved<ZwlrGammaControlV1Id>,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        let Some(output_id) = Self::release_gamma(id, state) else {
            return;
        };
        request_output(state, output_id, dispatcher);
    }

    pub(crate) fn invalidate(
        id: Resolved<ZwlrGammaControlV1Id>,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        if id.try_ref(state).is_none() {
            return;
        }
        Self::release_gamma_and_schedule(id, state, dispatcher);
        if let Some(control) = id.try_ref(state) {
            control.send_failed(dispatcher);
        }
    }

    fn set_gamma_from_fd(
        id: Resolved<ZwlrGammaControlV1Id>,
        client: &mut Client,
        state: &mut State,
        fd: Rc<OwnedFd>,
        dispatcher: &mut ClientDispatcher,
    ) {
        let Ok(fd) = Rc::try_unwrap(fd) else {
            Self::invalidate(id, state, dispatcher);
            return;
        };
        let file = std::fs::File::from(fd);
        if set_nonblocking(file.as_raw_fd()).is_err() {
            Self::invalidate(id, state, dispatcher);
            return;
        }
        let (output_id, gamma_size) = {
            let control = id.rref(state);
            let Some(output_id) = control.output_id else {
                control.send_failed(dispatcher);
                return;
            };
            (output_id, control.gamma_size)
        };
        let expected_entries = gamma_size as usize * 3;
        let expected_bytes = expected_entries * std::mem::size_of::<u16>();
        let mut bytes = vec![0u8; expected_bytes];
        let n_read =
            unsafe { libc::pread(file.as_raw_fd(), bytes.as_mut_ptr().cast(), expected_bytes, 0) };
        if n_read < 0 {
            Self::invalidate(id, state, dispatcher);
            return;
        }
        if n_read as usize != expected_bytes {
            client.protocol_violation_disconnect(
                dispatcher,
                id.wayland_id().into(),
                zwlr_gamma_control_v1::Error::InvalidGamma as u32,
                "gamma table size does not match advertised gamma size",
            );
            return;
        }
        let mut extra = [0u8; 1];
        let extra_read = unsafe {
            libc::pread(
                file.as_raw_fd(),
                extra.as_mut_ptr().cast(),
                extra.len(),
                expected_bytes as libc::off_t,
            )
        };
        if extra_read < 0 {
            Self::invalidate(id, state, dispatcher);
            return;
        }
        if extra_read != 0 {
            client.protocol_violation_disconnect(
                dispatcher,
                id.wayland_id().into(),
                zwlr_gamma_control_v1::Error::InvalidGamma as u32,
                "gamma table size does not match advertised gamma size",
            );
            return;
        }

        let raw = bytes
            .chunks_exact(2)
            .map(|chunk| u16::from_ne_bytes([chunk[0], chunk[1]]))
            .collect::<Vec<_>>();
        let ramp_size = gamma_size as usize;
        let (red, rest) = raw.split_at(ramp_size);
        let (green, blue) = rest.split_at(ramp_size);
        let mut interleaved = Vec::with_capacity(raw.len());
        for index in 0..ramp_size {
            interleaved.push(red[index]);
            interleaved.push(green[index]);
            interleaved.push(blue[index]);
        }

        if state
            .set_output_gamma_lut(output_id, Some(interleaved))
            .is_err()
        {
            Self::invalidate(id, state, dispatcher);
            return;
        }

        request_output(state, output_id, dispatcher);
    }
}

impl WaylandObject for ZwlrGammaControlV1 {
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
        use zwlr_gamma_control_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                Self::release_gamma_and_schedule(this, state, dispatcher);
                client.delete_id(
                    &WlDisplay::default(),
                    state,
                    dispatcher,
                    this.wayland_id().into(),
                );
            }
            SetGamma { fd } => Self::set_gamma_from_fd(this, client, state, fd, dispatcher),
        }
        Ok(())
    }

    fn on_client_disconnect(
        id: Resolved<Self::Id>,
        _client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        Self::release_gamma_and_schedule(id, state, dispatcher);
    }
}

crate::object::impl_object_for_wayland!(ZwlrGammaControlV1);
