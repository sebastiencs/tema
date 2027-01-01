use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{wl_pointer, WaylandId, WlPointerId, WlSurfaceId},
    seat::{
        pointer_scroll_protocol_events, PointerScrollAxis, PointerScrollDirection,
        PointerScrollFrame, PointerScrollSource, PointerScrollWireEvent,
    },
    seats::SeatId,
    state::State,
    wayland_objects::wl_display::WlDisplay,
};

#[derive(Debug)]
pub struct WlPointer {
    id: WlPointerId,
    /// `wl_seat` version the client used when creating this object (`get_pointer`).
    version: u32,
    /// Seat of the `wl_seat` this pointer was created from.
    seat: SeatId,
}

impl WlPointer {
    pub fn new(id: WlPointerId, version: u32) -> Self {
        Self { id, version, seat: SeatId::SEAT0 }
    }

    pub(crate) fn on_seat(mut self, seat: SeatId) -> Self {
        self.seat = seat;
        self
    }

    pub(crate) fn seat(&self) -> SeatId {
        self.seat
    }

    pub fn send_enter(
        &self,
        serial: u32,
        surface: Resolved<WlSurfaceId>,
        x: f32,
        y: f32,
        dispatcher: &mut ClientDispatcher,
    ) {
        self.send_event(
            wl_pointer::Event::Enter {
                serial,
                surface: surface.wayland_id(),
                surface_x: x,
                surface_y: y,
            },
            dispatcher,
        );
    }

    pub fn send_leave(
        &self,
        serial: u32,
        surface: Resolved<WlSurfaceId>,
        dispatcher: &mut ClientDispatcher,
    ) {
        self.send_event(
            wl_pointer::Event::Leave { serial, surface: surface.wayland_id() },
            dispatcher,
        );
    }

    pub fn version(&self) -> u32 {
        self.version
    }

    pub fn send_motion(&self, time: u32, x: f32, y: f32, dispatcher: &mut ClientDispatcher) {
        self.send_event(wl_pointer::Event::Motion { time, surface_x: x, surface_y: y }, dispatcher);
    }

    pub fn send_button(
        &self,
        serial: u32,
        time: u32,
        button: u32,
        state: u32,
        dispatcher: &mut ClientDispatcher,
    ) {
        self.send_event(wl_pointer::Event::Button { serial, time, button, state }, dispatcher);
    }

    pub fn send_warp(&self, x: f32, y: f32, dispatcher: &mut ClientDispatcher) {
        self.send_event(wl_pointer::Event::Warp { surface_x: x, surface_y: y }, dispatcher);
    }

    pub fn send_frame(&self, dispatcher: &mut ClientDispatcher) {
        if self.version < wl_pointer::FRAME_SINCE {
            return;
        }
        self.send_event(wl_pointer::Event::Frame, dispatcher);
    }

    pub fn send_scroll(&self, frame: &PointerScrollFrame, dispatcher: &mut ClientDispatcher) {
        for event in pointer_scroll_protocol_events(self.version, frame) {
            self.send_scroll_wire_event(event, dispatcher);
        }
    }

    pub(crate) fn send_scroll_wire_event(
        &self,
        event: PointerScrollWireEvent,
        dispatcher: &mut ClientDispatcher,
    ) {
        self.send_event(scroll_wire_event(event), dispatcher);
    }
}

fn scroll_wire_event(event: PointerScrollWireEvent) -> wl_pointer::Event {
    use wl_pointer::Event::*;

    match event {
        PointerScrollWireEvent::Source(source) => {
            AxisSource { axis_source: scroll_source_code(source) }
        }
        PointerScrollWireEvent::Discrete { axis, discrete } => {
            AxisDiscrete { axis: scroll_axis_code(axis), discrete }
        }
        PointerScrollWireEvent::Value120 { axis, value120 } => {
            AxisValue120 { axis: scroll_axis_code(axis), value120 }
        }
        PointerScrollWireEvent::RelativeDirection { axis, direction } => AxisRelativeDirection {
            axis: scroll_axis_code(axis),
            direction: scroll_direction_code(direction),
        },
        PointerScrollWireEvent::Axis { time, axis, value_bits } => Axis {
            time,
            axis: scroll_axis_code(axis),
            value: f32::from_bits(value_bits),
        },
        PointerScrollWireEvent::Stop { time, axis } => {
            AxisStop { time, axis: scroll_axis_code(axis) }
        }
        PointerScrollWireEvent::Frame => Frame,
    }
}

fn scroll_axis_code(axis: PointerScrollAxis) -> u32 {
    match axis {
        PointerScrollAxis::Vertical => wl_pointer::Axis::VerticalScroll as u32,
        PointerScrollAxis::Horizontal => wl_pointer::Axis::HorizontalScroll as u32,
    }
}

fn scroll_source_code(source: PointerScrollSource) -> u32 {
    match source {
        PointerScrollSource::Wheel => wl_pointer::AxisSource::Wheel as u32,
        PointerScrollSource::Finger => wl_pointer::AxisSource::Finger as u32,
        PointerScrollSource::Continuous => wl_pointer::AxisSource::Continuous as u32,
        PointerScrollSource::WheelTilt => wl_pointer::AxisSource::WheelTilt as u32,
    }
}

fn scroll_direction_code(direction: PointerScrollDirection) -> u32 {
    match direction {
        PointerScrollDirection::Identical => wl_pointer::AxisRelativeDirection::Identical as u32,
        PointerScrollDirection::Inverted => wl_pointer::AxisRelativeDirection::Inverted as u32,
    }
}

impl WaylandObject for WlPointer {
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
        use wl_pointer::Request::*;

        let request = client.parse::<Self>(req, dispatcher)?;
        let seat = this.rref(state).seat;
        match request {
            SetCursor { serial, surface, hotspot_x, hotspot_y } => {
                if !state.seats.contains(seat) {
                    return Ok(());
                }
                let surface = match surface.to_opt() {
                    Some(surface) => {
                        Some(client.resolve_or_disconnect(surface, state, dispatcher)?)
                    }
                    None => None,
                };
                if !state.seats[seat].pointer_cursor_request_allowed(client.client_id(), serial) {
                    return Ok(());
                }
                if state.seats[seat]
                    .pointer_focus
                    .is_some_and(|f| crate::anr::is_surface_unresponsive(state, f.target.surface))
                {
                    return Ok(());
                }
                let previous_cursor_owner = state.seats[seat].cursor_owner_client_id();
                let cursor_changed = match surface {
                    None => state.seats[seat].clear_cursor(),
                    Some(surface) => {
                        {
                            let mut surface_object = surface.ref_mut(state);
                            if surface_object.set_cursor_role(dispatcher).is_err() {
                                return Ok(());
                            }
                        }
                        state.unassign_root_surface_workspace(surface);
                        // The hotspot arrives in the client's wire units. The
                        // cursor surface's attach offset is already logical:
                        // its commit divided that offset by S.
                        let scale = dispatcher.wire_scale();
                        state.seats[seat].set_cursor_surface(
                            surface,
                            scale.pos_to_logical(hotspot_x),
                            scale.pos_to_logical(hotspot_y),
                        )
                    }
                };
                if cursor_changed {
                    if let Some(prev_owner) = previous_cursor_owner {
                        if prev_owner != client.client_id() {
                            dispatcher.dispatch_to(
                                prev_owner,
                                crate::clients::ClientAction::RefreshSurfaceOutputs,
                            );
                        }
                    }
                    dispatcher.dispatch_to(
                        client.client_id(),
                        crate::clients::ClientAction::RefreshSurfaceOutputs,
                    );
                    let pointer_pos = state.seats[seat].pointer_position();
                    if seat == SeatId::SEAT0 && surface.is_none() {
                        crate::drm::request_cursor_outputs_for_points(
                            state,
                            [pointer_pos],
                            dispatcher,
                        );
                    } else {
                        crate::drm::request_outputs_for_points(state, [pointer_pos], dispatcher);
                    }
                }
            }
            Release => {
                if state.seats.contains(seat) {
                    state.seats[seat].unregister_pointer(this);
                }
                crate::capture::pointer_released(state, dispatcher, this);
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

crate::object::impl_object_for_wayland!(WlPointer);

#[cfg(test)]
mod tests {
    use crate::{
        clients::{Arguments, Client, ClientId, RawRequest},
        cursor::CursorSourceRef,
        input::{
            types::{SurfaceFocusPick, SurfaceRect},
            SurfaceFocus,
        },
        protocol_generated::{WlPointerId, WlSurfaceId},
        runner::Dispatcher,
        test_support::{state_for_tests, test_client_and_dispatcher},
        wayland_objects::wl_surface::WlSurface,
        wire_scale::WireScale,
    };

    use super::WlPointer;

    fn set_cursor(scale: WireScale) -> (i32, i32) {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(1);
        client.set_wire_scale_for_tests(scale);
        let (surface, _) = client.insert_object(
            &mut state,
            WlSurface::new(WlSurfaceId::from(4), ClientId::from_raw(1), 6),
        );
        let (pointer, _) =
            client.insert_object(&mut state, WlPointer::new(WlPointerId::from(5), 9));
        state.seats.seat0.pointer_focus = Some(SurfaceFocusPick {
            target: SurfaceFocus::new(surface),
            rect: SurfaceRect { x: 0, y: 0, width: 10, height: 10 },
        });
        state
            .seats
            .seat0
            .record_pointer_enter(client.client_id(), 7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        client_dispatcher.set_requester_object_id_for_tests(pointer.wayland_id().into());
        client
            .dispatch_request_for_tests(
                pointer.wayland_id(),
                &mut state,
                RawRequest {
                    object_id: 5,
                    request_id: 0,
                    arguments: Arguments::from_words(std::collections::VecDeque::from(vec![
                        7, 4, 9, 9,
                    ])),
                    fds: None,
                },
                &mut client_dispatcher,
            )
            .unwrap();
        drop(client_dispatcher);
        match state.seats.seat0.visible_cursor_source() {
            Some(CursorSourceRef::Surface { cursor }) => (cursor.hotspot_x, cursor.hotspot_y),
            other => panic!("cursor was not the surface: {other:?}"),
        }
    }

    #[test]
    fn a_wire_scaled_hotspot_is_stored_in_logical_units() {
        assert_eq!(set_cursor(WireScale::new(2)), (4, 4));
    }

    #[test]
    fn wire_scale_one_leaves_the_hotspot_unchanged() {
        assert_eq!(set_cursor(WireScale::ONE), (9, 9));
    }

    #[test]
    fn set_cursor_none_hides_compositor_default_cursor() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(1);
        assert!(state.seats.seat0.test_install_default_cursor());
        let (surface, _) = client.insert_object(
            &mut state,
            WlSurface::new(WlSurfaceId::from(4), ClientId::from_raw(1), 6),
        );
        let (pointer, _) =
            client.insert_object(&mut state, WlPointer::new(WlPointerId::from(5), 9));
        state.seats.seat0.pointer_focus = Some(SurfaceFocusPick {
            target: SurfaceFocus::new(surface),
            rect: SurfaceRect { x: 0, y: 0, width: 10, height: 10 },
        });
        state
            .seats
            .seat0
            .record_pointer_enter(client.client_id(), 7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        client_dispatcher.set_requester_object_id_for_tests(pointer.wayland_id().into());
        client
            .dispatch_request_for_tests(
                pointer.wayland_id(),
                &mut state,
                RawRequest {
                    object_id: 5,
                    request_id: 0,
                    arguments: Arguments::from_words(std::collections::VecDeque::from(vec![
                        7, 0, 0, 0,
                    ])),
                    fds: None,
                },
                &mut client_dispatcher,
            )
            .unwrap();
        drop(client_dispatcher);
        assert!(state.seats.seat0.visible_cursor_source().is_none());
        assert!(!state.seats.seat0.cursor_is_visible());
    }

    #[test]
    fn set_cursor_none_dispatches_refresh_to_previous_cursor_owner() {
        let mut state = state_for_tests();
        let (mut client1, mut dispatcher) = test_client_and_dispatcher(1);
        let mut client2 = Client::new_for_tests(ClientId::from_raw(2));
        let (cursor_surface, _) = client1.insert_object(
            &mut state,
            WlSurface::new(WlSurfaceId::from(4), client1.client_id(), 6),
        );
        assert!(state.seats.seat0.set_cursor_surface(cursor_surface, 0, 0));

        let (focus_surface, _) = client2.insert_object(
            &mut state,
            WlSurface::new(WlSurfaceId::from(14), client2.client_id(), 6),
        );
        let (pointer, _) =
            client2.insert_object(&mut state, WlPointer::new(WlPointerId::from(15), 9));
        state.seats.seat0.pointer_focus = Some(SurfaceFocusPick {
            target: SurfaceFocus::new(focus_surface),
            rect: SurfaceRect { x: 0, y: 0, width: 10, height: 10 },
        });
        state
            .seats
            .seat0
            .record_pointer_enter(client2.client_id(), 11);
        let mut client_dispatcher = client2.test_dispatcher(&mut dispatcher);
        client_dispatcher.set_requester_object_id_for_tests(pointer.wayland_id().into());
        client2
            .dispatch_request_for_tests(
                pointer.wayland_id(),
                &mut state,
                RawRequest {
                    object_id: 15,
                    request_id: 0,
                    arguments: Arguments::from_words(std::collections::VecDeque::from(vec![
                        11, 0, 0, 0,
                    ])),
                    fds: None,
                },
                &mut client_dispatcher,
            )
            .unwrap();
        drop(client_dispatcher);
        assert!(state.seats.seat0.visible_cursor_source().is_none());
        assert!(dispatcher.test_has_queued_action_for::<crate::clients::ClientAction, _>(
            client1.client_id(),
            |action| matches!(action, crate::clients::ClientAction::RefreshSurfaceOutputs),
        ));
        assert!(dispatcher.test_has_queued_action_for::<crate::clients::ClientAction, _>(
            client2.client_id(),
            |action| matches!(action, crate::clients::ClientAction::RefreshSurfaceOutputs),
        ));
    }
}
