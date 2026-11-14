//! `zwlr_virtual_pointer_v1`.
//!
//! Requests enter the same seat functions as libinput pointer events, so
//! compositor bindings, interactive grabs, drags, pointer constraints and the
//! session-lock gate see them like a mouse. Accepted input counts as user
//! activity. Motion and buttons apply at once; scroll is collected until
//! `frame`. Client timestamps are replaced by the compositor clock.

use std::collections::BTreeSet;

use crate::{
    clients::{Client, ClientDispatcher, RawRequest},
    object::{Object, Parser, RequestResult},
    protocol_generated::{
        wl_display, wl_pointer, zwlr_virtual_pointer_v1, WaylandId, ZwlrVirtualPointerV1Id,
    },
    region::RectI,
    runner::Dispatcher,
    seat::{
        self, monotonic_time_msec, monotonic_time_usec, PointerScrollAxis, PointerScrollSource,
    },
    state::{GrabbedObject, OutputId, State},
    wayland_objects::wl_display::WlDisplay,
};

const AXIS_VERTICAL: u32 = wl_pointer::Axis::VerticalScroll as u32;
const AXIS_HORIZONTAL: u32 = wl_pointer::Axis::HorizontalScroll as u32;
const SOURCE_WHEEL: u32 = wl_pointer::AxisSource::Wheel as u32;
const SOURCE_FINGER: u32 = wl_pointer::AxisSource::Finger as u32;
const SOURCE_CONTINUOUS: u32 = wl_pointer::AxisSource::Continuous as u32;
const SOURCE_WHEEL_TILT: u32 = wl_pointer::AxisSource::WheelTilt as u32;

#[derive(Debug)]
pub struct ZwlrVirtualPointerV1 {
    id: ZwlrVirtualPointerV1Id,
    /// Output named by `create_virtual_pointer_with_output`. Absolute motion
    /// spans it while it is in the layout, and the whole layout otherwise.
    output: Option<OutputId>,
    /// Created by a manager whose bind was refused. All input is dropped.
    inert: bool,
    /// Buttons this pointer pressed and the seat accepted.
    pressed: BTreeSet<u32>,
}

impl ZwlrVirtualPointerV1 {
    pub(crate) fn new(id: ZwlrVirtualPointerV1Id, output: Option<OutputId>, inert: bool) -> Self {
        Self { id, output, inert, pressed: BTreeSet::new() }
    }

    fn error(
        &self,
        client: &mut Client,
        dispatcher: &mut ClientDispatcher,
        code: u32,
        message: &str,
    ) {
        client.protocol_violation_disconnect(dispatcher, self.id.into(), code, message);
    }

    /// Input reaches the seat only from a live pointer while the session is
    /// active and no shutdown is under way, the same gates as the libinput
    /// event loop (`Libinput::process`, arm `Event`).
    fn accepts_input(&self, state: &State, dispatcher: &Dispatcher) -> bool {
        !self.inert && state.session_active && !dispatcher.shutdown_requested()
    }

    /// Layout rectangle that `motion_absolute` spans.
    fn absolute_rect(&self, state: &State) -> Option<RectI> {
        self.output
            .and_then(|output_id| state.output_bounds(output_id))
            .or_else(|| state.output_layout_bounds())
    }

    /// Release the buttons this pointer still holds. Not activity.
    fn release_pressed(&mut self, state: &mut State, dispatcher: &mut Dispatcher) {
        if self.pressed.is_empty() {
            return;
        }
        let buttons: Vec<u32> = std::mem::take(&mut self.pressed).into_iter().collect();
        let time = monotonic_time_msec();
        for button in buttons {
            if state.seat.pointer_button_pressed(button) {
                seat::handle_pointer_button(state, dispatcher, button, 0, time);
            }
        }
    }
}

/// `(x, y)` in `0..=extent` mapped onto `rect`, kept inside `rect`, then
/// clamped to the outputs like libinput absolute motion. `None` when an
/// extent is zero.
fn absolute_position(
    state: &State,
    rect: RectI,
    x: u32,
    y: u32,
    x_extent: u32,
    y_extent: u32,
) -> Option<(f64, f64)> {
    if x_extent == 0 || y_extent == 0 {
        return None;
    }
    let raw_x = rect.x as f64 + x as f64 / x_extent as f64 * rect.width as f64;
    let raw_y = rect.y as f64 + y as f64 / y_extent as f64 * rect.height as f64;
    // `x == x_extent` lands on the first pixel after `rect`, which can be a
    // neighbouring output. Keep the point on the last pixel of `rect`.
    let x = inside(raw_x, rect.x, rect.width);
    let y = inside(raw_y, rect.y, rect.height);
    Some(
        state
            .clamp_point_to_outputs(x, y)
            .map(|(x, y)| (x as f64, y as f64))
            .unwrap_or((x as f64, y as f64)),
    )
}

/// `value` rounded and clamped to `start..=start + len - 1`.
fn inside(value: f64, start: i32, len: i32) -> i32 {
    let last = i64::from(start) + i64::from(len.max(1)) - 1;
    (value.round() as i64).clamp(i64::from(start), last) as i32
}

fn scroll_axis(axis: u32) -> Option<PointerScrollAxis> {
    match axis {
        AXIS_VERTICAL => Some(PointerScrollAxis::Vertical),
        AXIS_HORIZONTAL => Some(PointerScrollAxis::Horizontal),
        _ => None,
    }
}

fn scroll_source(source: u32) -> Option<PointerScrollSource> {
    match source {
        SOURCE_WHEEL => Some(PointerScrollSource::Wheel),
        SOURCE_FINGER => Some(PointerScrollSource::Finger),
        SOURCE_CONTINUOUS => Some(PointerScrollSource::Continuous),
        SOURCE_WHEEL_TILT => Some(PointerScrollSource::WheelTilt),
        _ => None,
    }
}

impl Object for ZwlrVirtualPointerV1 {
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
        use zwlr_virtual_pointer_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Motion { time: _, dx, dy } => {
                if !self.accepts_input(state, dispatcher) {
                    return Ok(());
                }
                seat::record_real_input(state, dispatcher);
                let (dx, dy) = (f64::from(dx), f64::from(dy));
                seat::handle_pointer_motion(
                    state,
                    dispatcher,
                    dx,
                    dy,
                    dx,
                    dy,
                    monotonic_time_msec(),
                    monotonic_time_usec(),
                );
            }
            MotionAbsolute { time: _, x, y, x_extent, y_extent } => {
                if !self.accepts_input(state, dispatcher) {
                    return Ok(());
                }
                seat::record_real_input(state, dispatcher);
                let Some(rect) = self.absolute_rect(state) else {
                    return Ok(());
                };
                let Some((x, y)) = absolute_position(state, rect, x, y, x_extent, y_extent) else {
                    return Ok(());
                };
                seat::handle_pointer_motion_absolute(
                    state,
                    dispatcher,
                    x,
                    y,
                    monotonic_time_msec(),
                );
            }
            Button { time: _, button, state: button_state } => {
                if button_state > 1 {
                    self.error(
                        client,
                        dispatcher,
                        wl_display::Error::InvalidMethod as u32,
                        "zwlr_virtual_pointer_v1.button state must be released or pressed",
                    );
                    return Ok(());
                }
                let pressed = button_state == 1;
                if !self.accepts_input(state, dispatcher) {
                    if !pressed {
                        self.pressed.remove(&button);
                    }
                    return Ok(());
                }
                seat::record_real_input(state, dispatcher);
                if pressed {
                    if self.pressed.contains(&button) || state.seat.pointer_button_pressed(button) {
                        return Ok(());
                    }
                    self.pressed.insert(button);
                } else if !self.pressed.remove(&button)
                    || !state.seat.pointer_button_pressed(button)
                {
                    return Ok(());
                }
                seat::handle_pointer_button(
                    state,
                    dispatcher,
                    button,
                    button_state,
                    monotonic_time_msec(),
                );
            }
            Axis { time: _, axis, value: _ } => {
                if scroll_axis(axis).is_none() {
                    self.error(
                        client,
                        dispatcher,
                        zwlr_virtual_pointer_v1::Error::InvalidAxis as u32,
                        "zwlr_virtual_pointer_v1.axis: unknown axis",
                    );
                    return Ok(());
                }
            }
            AxisSource { axis_source } => {
                if scroll_source(axis_source).is_none() {
                    self.error(
                        client,
                        dispatcher,
                        zwlr_virtual_pointer_v1::Error::InvalidAxisSource as u32,
                        "zwlr_virtual_pointer_v1.axis_source: unknown axis source",
                    );
                    return Ok(());
                }
            }
            AxisStop { time: _, axis } => {
                if scroll_axis(axis).is_none() {
                    self.error(
                        client,
                        dispatcher,
                        zwlr_virtual_pointer_v1::Error::InvalidAxis as u32,
                        "zwlr_virtual_pointer_v1.axis_stop: unknown axis",
                    );
                    return Ok(());
                }
            }
            AxisDiscrete { time: _, axis, value: _, discrete: _ } => {
                if scroll_axis(axis).is_none() {
                    self.error(
                        client,
                        dispatcher,
                        zwlr_virtual_pointer_v1::Error::InvalidAxis as u32,
                        "zwlr_virtual_pointer_v1.axis_discrete: unknown axis",
                    );
                    return Ok(());
                }
            }
            Frame => {}
            Destroy => {
                self.release_pressed(state, dispatcher);
                client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
            }
        }
        Ok(())
    }

    fn on_client_disconnect(
        &mut self,
        _client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        self.release_pressed(state, dispatcher);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use crate::{
        clients::{Arguments, Client, ClientId, ClientManagerAction, RawRequest},
        io_uring::model::IoUringAction,
        object::{Object, RequestResult},
        protocol_generated::{
            wl_display, WlOutputId, WlSeatId, ZwlrVirtualPointerManagerV1Id, ZwlrVirtualPointerV1Id,
        },
        runner::Dispatcher,
        state::{OutputId, State},
        test_support::{state_for_tests, test_output_drm1_crtc},
        wayland_objects::{
            wl_output::WlOutput, wl_seat::WlSeat,
            zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
        },
    };

    use super::ZwlrVirtualPointerV1;

    struct Fixture {
        state: State,
        dispatcher: Dispatcher,
        vp: Client,
        right: OutputId,
    }

    /// Left output 0..1000 x 0..500, right output 1000..1800 x 0..600.
    /// `wl_output` 7 is the right output, 8 the left one. Pointer 40 is unbound,
    /// 41 is bound to the right output, 43 to the left output.
    fn new_fixture() -> Fixture {
        let mut state = state_for_tests();
        let left = state.insert_output(test_output_drm1_crtc(1, 0, 0, 1000, 500));
        let right = state.insert_output(test_output_drm1_crtc(2, 1000, 0, 800, 600));
        let mut vp = Client::new_for_tests(ClientId::from_raw(2));
        let _ = vp.insert_object(&mut state, WlSeat::new(WlSeatId::from(4)));
        let _ = vp.insert_object(&mut state, WlOutput::new(WlOutputId::from(7), right, 4));
        let _ = vp.insert_object(&mut state, WlOutput::new(WlOutputId::from(8), left, 4));
        let _ = vp.insert_object(
            &mut state,
            ZwlrVirtualPointerManagerV1::new(ZwlrVirtualPointerManagerV1Id::from(6), 2, true),
        );
        let mut fixture = Fixture { state, dispatcher: Dispatcher::default(), vp, right };
        call(&mut fixture.vp, &mut fixture.state, &mut fixture.dispatcher, 6, 0, &[4, 40]).unwrap();
        call(&mut fixture.vp, &mut fixture.state, &mut fixture.dispatcher, 6, 2, &[4, 7, 41])
            .unwrap();
        call(&mut fixture.vp, &mut fixture.state, &mut fixture.dispatcher, 6, 2, &[4, 8, 43])
            .unwrap();
        fixture
    }

    fn fixed(value: f64) -> u32 {
        (value * 256.0).round() as i32 as u32
    }

    fn call(
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut Dispatcher,
        wire_id: u32,
        request_id: u16,
        words: &[u32],
    ) -> RequestResult {
        let object = client
            .object_id_for_wayland(wire_id)
            .unwrap_or_else(|| panic!("missing object {wire_id}"));
        let request = RawRequest {
            object_id: wire_id,
            request_id,
            arguments: Arguments::from_words(VecDeque::from(words.to_vec())),
            fds: None,
        };
        let mut client_dispatcher = client.test_dispatcher(dispatcher);
        client_dispatcher.set_requester_object_id_for_tests(wire_id.into());
        state
            .objects
            .grab(object)
            .on(client, state, request, &mut client_dispatcher)
    }

    fn send(fixture: &mut Fixture, wire_id: u32, request_id: u16, words: &[u32]) -> RequestResult {
        call(
            &mut fixture.vp,
            &mut fixture.state,
            &mut fixture.dispatcher,
            wire_id,
            request_id,
            words,
        )
    }

    fn closed(dispatcher: &Dispatcher, client: ClientId) -> bool {
        dispatcher.test_has_queued_action(|action: &ClientManagerAction| {
            matches!(action, ClientManagerAction::Close { id } if *id == client)
        })
    }

    fn events(dispatcher: &Dispatcher, object: u32) -> Vec<(u32, Vec<u32>)> {
        let mut events = Vec::new();
        dispatcher.test_for_each_queued_action::<IoUringAction>(|action| {
            if let IoUringAction::Sendmsg { buffer, .. } = action {
                if buffer.len() >= 8
                    && u32::from_ne_bytes(buffer[0..4].try_into().unwrap()) == object
                {
                    let opcode = u32::from_ne_bytes(buffer[4..8].try_into().unwrap()) & 0xffff;
                    let mut args = Vec::new();
                    let mut offset = 8;
                    while offset + 4 <= buffer.len() {
                        args.push(u32::from_ne_bytes(
                            buffer[offset..offset + 4].try_into().unwrap(),
                        ));
                        offset += 4;
                    }
                    events.push((opcode, args));
                }
            }
        });
        events
    }

    fn error_code(dispatcher: &Dispatcher) -> Option<u32> {
        events(dispatcher, 1)
            .into_iter()
            .find_map(|(opcode, args)| (opcode == 0 && args.len() >= 2).then_some(args[1]))
    }

    #[test]
    fn relative_motion_moves_the_pointer_and_counts_as_activity() {
        let mut f = new_fixture();
        send(&mut f, 40, 0, &[5, fixed(30.0), fixed(20.0)]).unwrap();
        assert_eq!(f.state.seat.pointer_position(), (30.0, 20.0));
        assert!(f.state.seat.last_real_input().is_some());
    }

    #[test]
    fn absolute_motion_spans_the_whole_layout() {
        let mut f = new_fixture();
        send(&mut f, 40, 1, &[5, 900, 300, 1800, 600]).unwrap();
        assert_eq!(f.state.seat.pointer_position(), (900.0, 300.0));
    }

    #[test]
    fn absolute_motion_with_an_output_spans_that_output() {
        let mut f = new_fixture();
        send(&mut f, 41, 1, &[5, 400, 300, 800, 600]).unwrap();
        assert_eq!(f.state.seat.pointer_position(), (1400.0, 300.0));
    }

    #[test]
    fn absolute_motion_falls_back_to_the_layout_when_the_output_is_gone() {
        let mut f = new_fixture();
        f.state.remove_output(f.right, &mut f.dispatcher);
        send(&mut f, 41, 1, &[5, 500, 250, 1000, 500]).unwrap();
        assert_eq!(f.state.seat.pointer_position(), (500.0, 250.0));
    }

    #[test]
    fn absolute_motion_at_the_extent_stays_on_the_bound_output() {
        let mut f = new_fixture();
        send(&mut f, 43, 1, &[5, 1000, 250, 1000, 500]).unwrap();
        assert_eq!(f.state.seat.pointer_position(), (999.0, 250.0));
    }

    #[test]
    fn a_zero_extent_is_ignored() {
        let mut f = new_fixture();
        send(&mut f, 40, 1, &[5, 10, 10, 0, 600]).unwrap();
        assert_eq!(f.state.seat.pointer_position(), (0.0, 0.0));
        assert!(!closed(&f.dispatcher, ClientId::from_raw(2)));
    }

    #[test]
    fn destroy_releases_held_buttons() {
        let mut f = new_fixture();
        send(&mut f, 40, 2, &[5, 0x110, 1]).unwrap();
        assert!(f.state.seat.pointer_button_pressed(0x110));
        assert_eq!(f.state.seat.pointer_button_count(), 1);
        send(&mut f, 40, 8, &[]).unwrap();
        assert!(!f.state.seat.pointer_button_pressed(0x110));
        assert_eq!(f.state.seat.pointer_button_count(), 0);
        assert!(!f
            .vp
            .contains_object(ZwlrVirtualPointerV1Id::from(40), &f.state));
    }

    #[test]
    fn client_disconnect_releases_held_buttons() {
        let mut f = new_fixture();
        send(&mut f, 40, 2, &[5, 0x110, 1]).unwrap();
        let object_id = f.vp.object_id_for_wayland(40).unwrap();
        let mut client_dispatcher = f.vp.test_dispatcher(&mut f.dispatcher);
        {
            let mut pointer = f
                .state
                .objects
                .try_grab_object::<ZwlrVirtualPointerV1>(object_id)
                .unwrap();
            pointer.on_client_disconnect(&mut f.vp, &mut f.state, &mut client_dispatcher);
        }
        assert!(!f.state.seat.pointer_button_pressed(0x110));
        assert_eq!(f.state.seat.pointer_button_count(), 0);
    }

    #[test]
    fn a_button_held_by_another_device_is_not_pressed_twice() {
        let mut f = new_fixture();
        crate::seat::handle_pointer_button(&mut f.state, &mut f.dispatcher, 0x110, 1, 1);
        send(&mut f, 40, 2, &[5, 0x110, 1]).unwrap();
        assert_eq!(f.state.seat.pointer_button_count(), 1);
        send(&mut f, 40, 2, &[5, 0x110, 0]).unwrap();
        assert!(f.state.seat.pointer_button_pressed(0x110));
        assert_eq!(f.state.seat.pointer_button_count(), 1);
        crate::seat::handle_pointer_button(&mut f.state, &mut f.dispatcher, 0x110, 0, 2);
        assert_eq!(f.state.seat.pointer_button_count(), 0);
    }

    #[test]
    fn a_release_without_a_press_is_dropped() {
        let mut f = new_fixture();
        send(&mut f, 40, 2, &[5, 0x111, 0]).unwrap();
        assert_eq!(f.state.seat.pointer_button_count(), 0);
        assert!(!closed(&f.dispatcher, ClientId::from_raw(2)));
    }

    #[test]
    fn an_invalid_button_state_disconnects() {
        let mut f = new_fixture();
        let _ = send(&mut f, 40, 2, &[5, 0x110, 2]);
        assert!(closed(&f.dispatcher, ClientId::from_raw(2)));
        assert_eq!(error_code(&f.dispatcher), Some(wl_display::Error::InvalidMethod as u32));
    }

    #[test]
    fn invalid_axis_and_source_use_the_spec_codes() {
        let cases: [(u16, &[u32], u32); 4] = [
            (3, &[5, 2, fixed(1.0)], 0),
            (5, &[4], 1),
            (6, &[5, 7], 0),
            (7, &[5, 2, fixed(15.0), 1], 0),
        ];
        for (request_id, words, code) in cases {
            let mut f = new_fixture();
            let _ = send(&mut f, 40, request_id, words);
            assert!(closed(&f.dispatcher, ClientId::from_raw(2)));
            assert_eq!(error_code(&f.dispatcher), Some(code));
        }
    }

    #[test]
    fn an_inert_pointer_changes_nothing() {
        let mut f = new_fixture();
        let _ = f.vp.insert_object(
            &mut f.state,
            ZwlrVirtualPointerManagerV1::new(ZwlrVirtualPointerManagerV1Id::from(9), 2, false),
        );
        send(&mut f, 9, 0, &[0, 44]).unwrap();
        send(&mut f, 44, 0, &[5, fixed(30.0), fixed(20.0)]).unwrap();
        send(&mut f, 44, 2, &[5, 0x110, 1]).unwrap();
        assert_eq!(f.state.seat.pointer_position(), (0.0, 0.0));
        assert!(!f.state.seat.pointer_button_pressed(0x110));
        assert!(f.state.seat.last_real_input().is_none());
        assert!(!closed(&f.dispatcher, ClientId::from_raw(2)));
    }

    #[test]
    fn input_is_dropped_while_the_session_is_paused() {
        let mut f = new_fixture();
        f.state.session_active = false;
        send(&mut f, 40, 0, &[5, fixed(30.0), fixed(20.0)]).unwrap();
        send(&mut f, 40, 2, &[5, 0x110, 1]).unwrap();
        assert_eq!(f.state.seat.pointer_position(), (0.0, 0.0));
        assert!(!f.state.seat.pointer_button_pressed(0x110));
        assert!(f.state.seat.last_real_input().is_none());
    }
}
