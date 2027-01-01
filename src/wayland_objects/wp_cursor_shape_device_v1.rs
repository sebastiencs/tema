use crate::{
    clients::{Client, ClientDispatcher, RawRequest, Resolved},
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{
        wp_cursor_shape_device_v1, WaylandId, WlPointerId, WpCursorShapeDeviceV1Id,
    },
    state::State,
    wayland_objects::wl_display::WlDisplay,
};

/// `Shape::DndAsk` and `Shape::AllResize` were added in `wp_cursor_shape_device_v1` protocol version 2.
const CURSOR_SHAPE_EXTENDED_ENUM_VALUES_SINCE: u32 = 2;

#[derive(Clone, Copy, Debug)]
enum DeviceKind {
    Pointer { pointer: Resolved<WlPointerId> },
    Inert,
}

#[derive(Debug)]
pub struct WpCursorShapeDeviceV1 {
    id: WpCursorShapeDeviceV1Id,
    kind: DeviceKind,
    version: u32,
}

impl WpCursorShapeDeviceV1 {
    pub fn new_pointer(
        id: WpCursorShapeDeviceV1Id,
        pointer: Resolved<WlPointerId>,
        version: u32,
    ) -> Self {
        Self { id, kind: DeviceKind::Pointer { pointer }, version }
    }

    pub fn new_inert(id: WpCursorShapeDeviceV1Id, version: u32) -> Self {
        Self { id, kind: DeviceKind::Inert, version }
    }
}

impl WaylandObject for WpCursorShapeDeviceV1 {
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
        use wp_cursor_shape_device_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                client.delete_id(
                    &WlDisplay::default(),
                    state,
                    dispatcher,
                    this.wayland_id().into(),
                );
            }
            SetShape { serial, shape } => {
                let (kind, version) = {
                    let device = this.rref(state);
                    (device.kind, device.version)
                };
                let DeviceKind::Pointer { pointer } = kind else {
                    return Ok(());
                };
                if pointer.try_ref(state).is_none() {
                    return Ok(());
                }
                let Some(seat) = crate::seats::seat_of_wl_pointer(state, pointer) else {
                    return Ok(());
                };
                if !state.seats[seat].pointer_cursor_request_allowed(client.client_id(), serial) {
                    return Ok(());
                }
                let Some(icon_names) = cursor_icon_names(shape, version) else {
                    client.send_protocol_error(
                        dispatcher,
                        this.wayland_id().into(),
                        wp_cursor_shape_device_v1::Error::InvalidShape as u32,
                        "the specified cursor shape is invalid",
                    );
                    return Ok(());
                };
                if state.seats[seat]
                    .pointer_focus
                    .is_some_and(|f| crate::anr::is_surface_unresponsive(state, f.target.surface))
                {
                    return Ok(());
                }
                if state.seats[seat].set_named_cursor(client.client_id(), icon_names) {
                    dispatcher.dispatch_to(
                        client.client_id(),
                        crate::clients::ClientAction::RefreshSurfaceOutputs,
                    );
                    let pointer_pos = state.seats[seat].pointer_position();
                    if seat == crate::seats::SeatId::SEAT0 {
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
        }
        Ok(())
    }
}

crate::object::impl_object_for_wayland!(WpCursorShapeDeviceV1);

pub fn cursor_icon_names(shape: u32, version: u32) -> Option<&'static [&'static str]> {
    use wp_cursor_shape_device_v1::Shape;

    Some(match shape {
        value if value == Shape::Default as u32 => &["default", "left_ptr"],
        value if value == Shape::ContextMenu as u32 => &["context-menu", "context_menu"],
        value if value == Shape::Help as u32 => &["help", "question_arrow", "left_ptr_help"],
        value if value == Shape::Pointer as u32 => &["pointer", "hand2", "hand1"],
        value if value == Shape::Progress as u32 => &["progress", "left_ptr_watch", "watch"],
        value if value == Shape::Wait as u32 => &["wait", "watch"],
        value if value == Shape::Cell as u32 => &["cell", "plus"],
        value if value == Shape::Crosshair as u32 => &["crosshair", "cross"],
        value if value == Shape::Text as u32 => &["text", "xterm"],
        value if value == Shape::VerticalText as u32 => {
            &["vertical-text", "vertical-text", "xterm"]
        }
        value if value == Shape::Alias as u32 => &["alias", "link", "dnd-link"],
        value if value == Shape::Copy as u32 => &["copy", "dnd-copy", "plus"],
        value if value == Shape::Move as u32 => &["move", "dnd-move", "fleur"],
        value if value == Shape::NoDrop as u32 => &["no-drop", "dnd-none", "crossed_circle"],
        value if value == Shape::NotAllowed as u32 => {
            &["not-allowed", "forbidden", "crossed_circle"]
        }
        value if value == Shape::Grab as u32 => &["grab", "openhand", "hand1"],
        value if value == Shape::Grabbing as u32 => &["grabbing", "closedhand", "hand2"],
        value if value == Shape::EResize as u32 => &["e-resize", "right_side"],
        value if value == Shape::NResize as u32 => &["n-resize", "top_side"],
        value if value == Shape::NeResize as u32 => &["ne-resize", "top_right_corner"],
        value if value == Shape::NwResize as u32 => &["nw-resize", "top_left_corner"],
        value if value == Shape::SResize as u32 => &["s-resize", "bottom_side"],
        value if value == Shape::SeResize as u32 => &["se-resize", "bottom_right_corner"],
        value if value == Shape::SwResize as u32 => &["sw-resize", "bottom_left_corner"],
        value if value == Shape::WResize as u32 => &["w-resize", "left_side"],
        value if value == Shape::EwResize as u32 => {
            &["ew-resize", "sb_h_double_arrow", "h_double_arrow"]
        }
        value if value == Shape::NsResize as u32 => {
            &["ns-resize", "sb_v_double_arrow", "v_double_arrow"]
        }
        value if value == Shape::NeswResize as u32 => &["nesw-resize", "fd_double_arrow"],
        value if value == Shape::NwseResize as u32 => &["nwse-resize", "bd_double_arrow"],
        value if value == Shape::ColResize as u32 => {
            &["col-resize", "sb_h_double_arrow", "h_double_arrow"]
        }
        value if value == Shape::RowResize as u32 => {
            &["row-resize", "sb_v_double_arrow", "v_double_arrow"]
        }
        value if value == Shape::AllScroll as u32 => &["all-scroll", "fleur", "size_all"],
        value if value == Shape::ZoomIn as u32 => &["zoom-in"],
        value if value == Shape::ZoomOut as u32 => &["zoom-out"],
        value
            if value == Shape::DndAsk as u32
                && version >= CURSOR_SHAPE_EXTENDED_ENUM_VALUES_SINCE =>
        {
            &["dnd-ask", "question_arrow"]
        }
        value
            if value == Shape::AllResize as u32
                && version >= CURSOR_SHAPE_EXTENDED_ENUM_VALUES_SINCE =>
        {
            &["all-resize", "fleur", "size_all"]
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use {super::cursor_icon_names, crate::protocol_generated::wp_cursor_shape_device_v1::Shape};

    #[test]
    fn version_one_rejects_v2_only_shapes() {
        assert!(cursor_icon_names(Shape::DndAsk as u32, 1).is_none());
        assert!(cursor_icon_names(Shape::AllResize as u32, 1).is_none());
    }

    #[test]
    fn version_two_accepts_v2_only_shapes() {
        assert!(cursor_icon_names(Shape::DndAsk as u32, 2).is_some());
        assert!(cursor_icon_names(Shape::AllResize as u32, 2).is_some());
    }

    #[test]
    fn set_shape_on_a_removed_seat_is_ignored() {
        use std::collections::VecDeque;

        use {
            super::WpCursorShapeDeviceV1,
            crate::{
                clients::{Arguments, Client, ClientId, RawRequest},
                protocol_generated::{WlPointerId, WpCursorShapeDeviceV1Id},
                runner::Dispatcher,
                seats::SeatId,
                test_support::state_for_tests,
                wayland_objects::wl_pointer::WlPointer,
            },
        };
        let mut state = state_for_tests();
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let (pointer, _) = client.insert_object(
            &mut state,
            WlPointer::new(WlPointerId::from(5), 9).on_seat(SeatId::TOMBSTONE),
        );
        let (device, _) = client.insert_object(
            &mut state,
            WpCursorShapeDeviceV1::new_pointer(WpCursorShapeDeviceV1Id::from(6), pointer, 2),
        );
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        client_dispatcher.set_requester_object_id_for_tests(6.into());
        let request = RawRequest {
            object_id: 6,
            request_id: 1,
            arguments: Arguments::from_words(VecDeque::from([1, 1])),
            fds: None,
        };
        client
            .dispatch_request_for_tests(
                device.wayland_id(),
                &mut state,
                request,
                &mut client_dispatcher,
            )
            .unwrap();
        assert!(state.seats.tombstone_is_pristine());
    }
}
