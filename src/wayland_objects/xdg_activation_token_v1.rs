use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    object::{RequestResult, WaylandObject},
    protocol_generated::{
        xdg_activation_token_v1, Constants, WaylandId, WlSeatId, WlSurfaceId,
        XdgActivationTokenV1Id,
    },
    seat::validate_activation_serial,
    state::State,
    wayland_objects::wl_display::WlDisplay,
};

#[derive(Debug)]
pub struct XdgActivationTokenV1 {
    id: XdgActivationTokenV1Id,
    committed: bool,
    seat: Option<Resolved<WlSeatId>>,
    serial: Option<u32>,
    surface: Option<Resolved<WlSurfaceId>>,
    app_id: Option<String>,
}

impl XdgActivationTokenV1 {
    pub fn new(id: XdgActivationTokenV1Id) -> Self {
        Self {
            id,
            committed: false,
            seat: None,
            serial: None,
            surface: None,
            app_id: None,
        }
    }

    fn already_used(&self, dispatcher: &mut ClientDispatcher) {
        self.send_error(
            dispatcher,
            xdg_activation_token_v1::Error::AlreadyUsed as u32,
            "xdg_activation_token_v1 has already been committed",
        );
    }

    fn send_done(&self, token: String, dispatcher: &mut ClientDispatcher) {
        self.send_event(xdg_activation_token_v1::Event::Done { token }, dispatcher);
    }
}

impl WaylandObject for XdgActivationTokenV1 {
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
        use xdg_activation_token_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            SetSerial { serial, seat } => {
                if this.rref(state).committed {
                    this.rref(state).already_used(dispatcher);
                    return Ok(());
                }
                let seat = client.resolve_or_disconnect(seat, state, dispatcher)?;
                let token = this.ref_mut(state);
                token.serial = Some(serial);
                token.seat = Some(seat);
            }
            SetAppId { app_id } => {
                if this.rref(state).committed {
                    this.rref(state).already_used(dispatcher);
                    return Ok(());
                }
                this.ref_mut(state).app_id = Some(app_id);
            }
            SetSurface { surface } => {
                if this.rref(state).committed {
                    this.rref(state).already_used(dispatcher);
                    return Ok(());
                }
                let surface = client.resolve_or_disconnect(surface, state, dispatcher)?;
                this.ref_mut(state).surface = Some(surface);
            }
            Commit => {
                {
                    let token = this.ref_mut(state);
                    if token.committed {
                        token.already_used(dispatcher);
                        return Ok(());
                    }
                    token.committed = true;
                }

                let (seat, serial, surface, app_id) = {
                    let token = this.rref(state);
                    (token.seat, token.serial, token.surface, token.app_id.clone())
                };
                let tracked = match (seat, serial, surface) {
                    (Some(seat), Some(serial), Some(surface)) => {
                        validate_activation_serial(state, client, seat, surface, serial)
                    }
                    _ => false,
                };

                let token = if tracked {
                    state.activation_tokens.issue_tracked(
                        client.client_id(),
                        seat.and_then(|seat| crate::seats::seat_of_wl_seat(state, seat)),
                        serial,
                        surface,
                        app_id,
                    )
                } else {
                    log::debug!(
                        "rejecting activation token commit client={:?} seat={:?} serial={:?} surface={:?}",
                        client.client_id(),
                        seat,
                        serial,
                        surface
                    );
                    state.activation_tokens.issue_untracked()
                };
                this.rref(state).send_done(token, dispatcher);
            }
            Destroy => {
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

crate::object::impl_object_for_wayland!(XdgActivationTokenV1);
