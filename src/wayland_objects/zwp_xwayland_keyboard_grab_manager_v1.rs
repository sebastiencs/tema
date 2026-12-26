use crate::{
    clients::{Client, ClientDispatcher, RawRequest, Resolved},
    globals::Global,
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{
        zwp_xwayland_keyboard_grab_manager_v1, Constants, NewId, WaylandId,
        ZwpXwaylandKeyboardGrabManagerV1Id,
    },
    seats::SeatId,
    state::State,
    wayland_objects::{
        wl_display::WlDisplay, zwp_xwayland_keyboard_grab_v1::ZwpXwaylandKeyboardGrabV1,
    },
};

#[derive(Debug)]
pub struct ZwpXwaylandKeyboardGrabManagerV1Global;

impl ZwpXwaylandKeyboardGrabManagerV1Global {
    pub fn new() -> Box<dyn Global> {
        Box::new(Self)
    }
}

impl Global for ZwpXwaylandKeyboardGrabManagerV1Global {
    fn interface(&self) -> (&'static str, u32) {
        (
            ZwpXwaylandKeyboardGrabManagerV1::INTERFACE_NAME,
            ZwpXwaylandKeyboardGrabManagerV1::INTERFACE_VERSION,
        )
    }

    fn xwayland_only(&self) -> bool {
        true
    }

    fn bind(
        &self,
        client: &mut Client,
        state: &mut State,
        id: NewId,
        _version: u32,
        _dispatcher: &mut ClientDispatcher,
    ) {
        client.insert_object(state, ZwpXwaylandKeyboardGrabManagerV1 { id: id.into() });
    }
}

#[derive(Debug)]
pub struct ZwpXwaylandKeyboardGrabManagerV1 {
    id: ZwpXwaylandKeyboardGrabManagerV1Id,
}

impl ZwpXwaylandKeyboardGrabManagerV1 {
    #[cfg(test)]
    pub(crate) fn new_for_tests(id: ZwpXwaylandKeyboardGrabManagerV1Id) -> Self {
        Self { id }
    }
}

impl WaylandObject for ZwpXwaylandKeyboardGrabManagerV1 {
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
        use zwp_xwayland_keyboard_grab_manager_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                client.delete_id(
                    &WlDisplay::default(),
                    state,
                    dispatcher,
                    this.wayland_id().into(),
                );
            }
            GrabKeyboard { id, surface, seat } => {
                let surface = client.resolve_or_disconnect(surface, state, dispatcher)?;
                let seat = client.resolve_or_disconnect(seat, state, dispatcher)?;
                let seat_id = seat
                    .try_ref(state)
                    .map(|s| s.seat())
                    .unwrap_or(SeatId::TOMBSTONE);
                if seat_id == SeatId::TOMBSTONE {
                    client.insert_object(
                        state,
                        ZwpXwaylandKeyboardGrabV1::new(id, None, false, SeatId::TOMBSTONE),
                    );
                } else {
                    let granted = !surface.rref(state).shortcuts_inhibit_denied(seat_id);
                    let (grab, _) = client.insert_object(
                        state,
                        ZwpXwaylandKeyboardGrabV1::new(id, Some(surface), granted, seat_id),
                    );
                    let previous = surface
                        .ref_mut(state)
                        .set_xwayland_keyboard_grab(seat_id, grab);
                    crate::wayland_objects::zwp_xwayland_keyboard_grab_v1::detach_destroyed_surface(
                        previous, state,
                    );
                    log::info!(
                        "xwayland keyboard grab client={:?} surface={:?} seat={:?} granted={}",
                        client.client_id(),
                        surface,
                        seat_id,
                        granted,
                    );
                }
            }
        }
        Ok(())
    }
}

crate::object::impl_object_for_wayland!(ZwpXwaylandKeyboardGrabManagerV1);

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::globals::{ClientClass, Globals},
    };

    #[test]
    fn xwayland_keyboard_grab_global_is_xwayland_only() {
        let global = ZwpXwaylandKeyboardGrabManagerV1Global;
        assert!(global.xwayland_only());
        assert_eq!(global.interface(), ("zwp_xwayland_keyboard_grab_manager_v1", 1));

        let xwayland = ClientClass { xwayland: true, sandboxed: false };
        let normal = ClientClass { xwayland: false, sandboxed: false };
        let sandboxed = ClientClass { xwayland: false, sandboxed: true };

        assert!(xwayland.may_see(&global));
        assert!(!normal.may_see(&global));
        assert!(!sandboxed.may_see(&global));

        let mut globals = Globals::new();
        globals.initialize();
        let name = globals
            .name_for_interface(ZwpXwaylandKeyboardGrabManagerV1::INTERFACE_NAME)
            .expect("zwp_xwayland_keyboard_grab_manager_v1 is registered");

        assert!(globals.iter_for(xwayland).any(|(n, _)| n == name));
        assert!(!globals.iter_for(normal).any(|(n, _)| n == name));
        assert!(!globals.iter_for(sandboxed).any(|(n, _)| n == name));
        assert!(!globals.is_hidden_from(name, xwayland));
        assert!(globals.is_hidden_from(name, normal));
        assert!(globals.is_hidden_from(name, sandboxed));
    }
}
